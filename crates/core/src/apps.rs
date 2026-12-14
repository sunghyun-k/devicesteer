//! Installed apps: which app a process is, and listing, installing, stopping and removing them.
//!
//! The accessibility tree names elements only by pid. CoreDevice's process list gives each pid's
//! executable path, and installation_proxy maps bundle paths to names and bundle ids.

use std::{collections::HashMap, path::Path, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use idevice::{
    IdeviceError, RsdService, core_device::AppServiceClient, installation_proxy::InstallationProxyClient, rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
};
use serde::Serialize;

use crate::{session::connect_service, step};

/// Bundles installation_proxy does not list, by their folder name.
const UNLISTED: &[(&str, &str, &str)] = &[("SpringBoard.app", "SpringBoard", SPRINGBOARD)];

/// The home screen, Control Center, the lock screen and notifications, the app switcher and
/// system alerts all belong to this process.
pub const SPRINGBOARD: &str = "com.apple.springboard";

/// Widgets on the home screen and the lock screen are drawn by these processes
/// (`com.apple.chrono.WidgetRenderer-Default`, `-StandBy`, ...), which the accessibility tree lists
/// as applications of their own beside SpringBoard (PITFALLS #60).
const WIDGET_RENDERER: &str = "com.apple.chrono.WidgetRenderer";

/// A process that draws only inside SpringBoard's screens, though the tree lists it as an
/// application.
pub fn draws_in_springboard(bundle_id: Option<&str>) -> bool {
    bundle_id.is_some_and(|id| id.starts_with(WIDGET_RENDERER))
}

/// SpringBoard, or a process that draws inside it: with only these on screen, a system screen
/// shows.
pub fn is_system_ui(bundle_id: Option<&str>) -> bool {
    bundle_id == Some(SPRINGBOARD) || draws_in_springboard(bundle_id)
}

/// A process as `ui` names it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProcName {
    pub name: Option<String>,
    pub bundle_id: Option<String>,
}

/// Installed apps by bundle path.
#[derive(Debug, Default)]
pub struct AppDirectory {
    by_path: HashMap<String, (String, String)>,
}

impl AppDirectory {
    /// From (bundle path, display name, bundle id) triples.
    pub fn new(apps: Vec<(String, String, String)>) -> Self {
        let by_path = apps.into_iter().map(|(path, name, id)| (normalize(&path), (name, id))).collect();
        Self { by_path }
    }

    pub fn is_empty(&self) -> bool {
        self.by_path.is_empty()
    }

    /// Whether the bundle `exe` belongs to is listed (or needs no listing).
    pub fn knows(&self, exe: &str) -> bool {
        match bundle_dir(&normalize(exe)) {
            Some(dir) => self.by_path.contains_key(dir) || dir.ends_with(".appex") || dir.ends_with(".xpc") || unlisted(dir).is_some(),
            None => true,
        }
    }

    /// The name and bundle id of the process running `exe`.
    pub fn describe(&self, exe: &str) -> ProcName {
        let exe = normalize(exe);
        let Some(dir) = bundle_dir(&exe) else {
            return ProcName { name: exe.rsplit('/').next().map(str::to_string), bundle_id: None };
        };
        if let Some((name, id)) = self.by_path.get(dir) {
            return ProcName { name: Some(name.clone()), bundle_id: Some(id.clone()) };
        }
        if let Some((name, id)) = unlisted(dir) {
            return ProcName { name: Some(name.into()), bundle_id: Some(id.into()) };
        }
        // Extensions and XPC services: the folder name, which for many is the bundle id.
        let folder = dir.rsplit('/').next().unwrap_or(dir);
        let stem = folder.rsplit_once('.').map_or(folder, |(s, _)| s);
        let looks_like_id = stem.starts_with("com.") && stem.matches('.').count() >= 2;
        ProcName { name: Some(stem.to_string()), bundle_id: looks_like_id.then(|| stem.to_string()) }
    }
}

fn unlisted(dir: &str) -> Option<(&'static str, &'static str)> {
    let folder = dir.rsplit('/').next()?;
    UNLISTED.iter().find(|(f, _, _)| *f == folder).map(|(_, n, id)| (*n, *id))
}

/// `file:///private/var/x/` and `/var/x` are the same place. A `file://` URL escapes spaces and
/// other bytes (`/Applications/Siri%20AI.app`), which `ui` showed as the app's name (PITFALLS #71).
fn normalize(path: &str) -> String {
    let decoded;
    let p = match path.strip_prefix("file://") {
        Some(url) => {
            decoded = percent_decode(url);
            decoded.as_str()
        }
        None => path,
    };
    let p = p.strip_prefix("/private").filter(|r| r.starts_with('/')).unwrap_or(p);
    p.trim_end_matches('/').to_string()
}

/// `%XX` escapes turned back into bytes; a malformed escape is kept as it is.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The innermost bundle folder (`.app`, `.appex`, `.xpc`) on an executable's path.
fn bundle_dir(exe: &str) -> Option<&str> {
    let mut end = None;
    for (i, _) in exe.match_indices('/') {
        let head = &exe[..i];
        if [".app", ".appex", ".xpc"].iter().any(|ext| head.ends_with(ext)) {
            end = Some(i);
        }
    }
    end.map(|i| &exe[..i])
}

/// How long an install may take: the package goes over the tunnel first (a large build on Wi-Fi
/// takes minutes), then the device verifies and installs it.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(600);
/// How long an uninstall may take.
const UNINSTALL_TIMEOUT: Duration = Duration::from_secs(120);
/// `SIGKILL`: what Xcode's stop button sends. An app has no say in it, as when the user swipes it
/// away in the app switcher.
const SIGKILL: u32 = 9;

/// An installed app, as `app list` prints it.
#[derive(Debug, Clone, Serialize)]
pub struct AppInfo {
    pub bundle_id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// `user` (App Store, TestFlight, a developer's build) or `system`.
    pub kind: String,
    /// The pid of its main process, while it runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<i64>,
    #[serde(skip)]
    pub path: String,
    /// The executable's file name, which names its crash reports.
    #[serde(skip)]
    pub executable: Option<String>,
}

impl AppInfo {
    fn is_user(&self) -> bool {
        self.kind == "user"
    }
}

/// Installs, lists, stops and removes apps over a tunnel.
pub struct Apps {
    adapter: AdapterHandle,
    rsd: RsdHandshake,
}

impl Apps {
    pub(crate) fn new(adapter: AdapterHandle, rsd: RsdHandshake) -> Self {
        Self { adapter, rsd }
    }

    pub(crate) async fn connect<T: RsdService>(&mut self) -> Result<T> {
        connect_service(&mut self.adapter, &mut self.rsd).await
    }

    /// Installed apps by name, user apps only unless `all`, with the pids of those running.
    pub async fn list(&mut self, all: bool) -> Result<Vec<AppInfo>> {
        let mut apps = self.browse(if all { "Any" } else { "User" }, None).await?;
        self.fill_pids(&mut apps).await?;
        apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.bundle_id.cmp(&b.bundle_id)));
        Ok(apps)
    }

    /// The installed app with this bundle id, with its pid while it runs.
    pub async fn find(&mut self, bundle_id: &str) -> Result<AppInfo> {
        let mut apps = self.browse("Any", Some(bundle_id)).await?;
        apps.retain(|a| a.bundle_id == bundle_id);
        let Some(mut app) = apps.pop() else {
            bail!("no app with bundle id {bundle_id} is installed; `app list --all` lists them");
        };
        self.fill_pids(std::slice::from_mut(&mut app)).await?;
        Ok(app)
    }

    /// Stops a running app. Returns the pids it ended; empty when it wasn't running.
    pub async fn terminate(&mut self, bundle_id: &str) -> Result<Vec<i64>> {
        if is_system_ui(Some(bundle_id)) {
            bail!("{bundle_id} draws the home screen, lock screen and system alerts; it can't be terminated");
        }
        let app = self.find(bundle_id).await?;
        let pids: Vec<i64> = self.processes().await?.into_iter().filter(|(_, dir)| *dir == app.path).map(|(pid, _)| pid).collect();
        let mut client: AppServiceClient<_> = self.connect().await?;
        for pid in &pids {
            let pid = u32::try_from(*pid).map_err(|_| anyhow!("no such process: {pid}"))?;
            step("process signal", client.send_signal(pid, SIGKILL)).await?;
        }
        Ok(pids)
    }

    /// Installs an `.ipa`, or a built `.app` folder, replacing the app if it is installed (its
    /// data stays). Returns the app as installed.
    pub async fn install(&mut self, path: &Path) -> Result<AppInfo> {
        let bundle_id = package_bundle_id(path).await?;
        // Boxed: idevice's installer is a large future, and inline it overflowed the daemon's stack.
        let install = Box::pin(idevice::utils::installation::install_package_rsd(&mut self.adapter, &mut self.rsd, path, None));
        match tokio::time::timeout(INSTALL_TIMEOUT, install).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(install_error("install", e)),
            Err(_) => bail!("install of {bundle_id} timed out after {}s; run `app list` to see whether it arrived", INSTALL_TIMEOUT.as_secs()),
        }
        self.find(&bundle_id).await
    }

    /// Removes a user app and its data.
    pub async fn uninstall(&mut self, bundle_id: &str) -> Result<AppInfo> {
        let app = self.find(bundle_id).await?;
        if !app.is_user() {
            bail!("{bundle_id} came with iOS; only apps the user or a developer installed are uninstalled here");
        }
        let mut client: InstallationProxyClient = self.connect().await?;
        match tokio::time::timeout(UNINSTALL_TIMEOUT, client.uninstall(bundle_id, None)).await {
            Ok(Ok(())) => Ok(app),
            Ok(Err(e)) => Err(install_error("uninstall", e)),
            Err(_) => bail!("uninstall of {bundle_id} timed out after {}s; run `app list` to see whether it is gone", UNINSTALL_TIMEOUT.as_secs()),
        }
    }

    /// installation_proxy's `Browse`: of one `ApplicationType` (`User`, `System`, `Any`), or one
    /// bundle id.
    async fn browse(&mut self, kind: &str, bundle_id: Option<&str>) -> Result<Vec<AppInfo>> {
        let mut client: InstallationProxyClient = self.connect().await?;
        let attrs = ["CFBundleIdentifier", "CFBundleDisplayName", "CFBundleName", "CFBundleShortVersionString", "CFBundleVersion", "ApplicationType", "Path", "CFBundleExecutable"];
        let mut options = plist::Dictionary::from_iter([
            ("ApplicationType".to_string(), plist::Value::String(kind.into())),
            ("ReturnAttributes".to_string(), plist::Value::Array(attrs.map(|a| plist::Value::String(a.into())).to_vec())),
        ]);
        if let Some(id) = bundle_id {
            options.insert("BundleIDs".into(), plist::Value::Array(vec![plist::Value::String(id.into())]));
        }
        let list = step("app list", client.browse(Some(plist::Value::Dictionary(options)))).await?;
        Ok(list.into_iter().filter_map(|v| app_info(v.as_dictionary()?)).collect())
    }

    /// Running processes as (pid, the bundle folder of their executable), normalized.
    async fn processes(&mut self) -> Result<Vec<(i64, String)>> {
        let mut client: AppServiceClient<_> = self.connect().await?;
        let list = step("process list", client.list_processes()).await?;
        Ok(list
            .into_iter()
            .filter_map(|p| {
                let exe = normalize(&p.executable_url?.relative);
                Some((i64::from(p.pid), bundle_dir(&exe)?.to_string()))
            })
            .collect())
    }

    async fn fill_pids(&mut self, apps: &mut [AppInfo]) -> Result<()> {
        let running = self.processes().await?;
        for app in apps {
            app.pid = running.iter().find(|(_, dir)| *dir == app.path).map(|(pid, _)| *pid);
        }
        Ok(())
    }
}

fn app_info(d: &plist::Dictionary) -> Option<AppInfo> {
    let get = |k: &str| d.get(k).and_then(|v| v.as_string()).filter(|s| !s.is_empty()).map(str::to_string);
    let bundle_id = get("CFBundleIdentifier")?;
    Some(AppInfo {
        name: get("CFBundleDisplayName").or_else(|| get("CFBundleName")).unwrap_or_else(|| bundle_id.clone()),
        version: get("CFBundleShortVersionString"),
        build: get("CFBundleVersion"),
        kind: get("ApplicationType").map_or_else(|| "system".into(), |t| t.to_lowercase()),
        path: normalize(&get("Path")?),
        executable: get("CFBundleExecutable"),
        pid: None,
        bundle_id,
    })
}

/// What went wrong installing or uninstalling, with the device's own words. Not worded as a
/// connection failure unless it is one: the daemon drops its tunnel on those words.
fn install_error(what: &str, e: IdeviceError) -> anyhow::Error {
    match e {
        IdeviceError::ApplicationVerificationFailed(msg) => anyhow!(
            "{what} failed: the device could not verify the app ({msg}). A development build installs only on \
             devices its provisioning profile lists, and needs Developer Mode on"
        ),
        e @ IdeviceError::Socket(_) => anyhow!("{what} failed (connection error: {e:?})"),
        e => anyhow!("{what} failed: {e}"),
    }
}

/// The bundle id of an `.ipa` or a built `.app` folder, which also checks it is one.
async fn package_bundle_id(path: &Path) -> Result<String> {
    let meta = tokio::fs::metadata(path).await.with_context(|| format!("could not read {}", path.display()))?;
    let info: plist::Value = if meta.is_dir() {
        if path.extension().is_none_or(|e| e != "app") {
            bail!("{} is a folder but not an .app bundle; give an .ipa or a built .app", path.display());
        }
        let info = path.join("Info.plist");
        plist::from_file(&info).with_context(|| format!("could not read {}; is it a built app?", info.display()))?
    } else {
        if path.extension().is_none_or(|e| !e.eq_ignore_ascii_case("ipa")) {
            bail!("{} is not an .ipa; give an .ipa or a built .app folder", path.display());
        }
        ipa_info_plist(path).await?
    };
    info.as_dictionary()
        .and_then(|d| d.get("CFBundleIdentifier"))
        .and_then(|v| v.as_string())
        .map(str::to_string)
        .with_context(|| format!("{} has no CFBundleIdentifier in its Info.plist", path.display()))
}

/// The app's own `Info.plist` in an `.ipa`: `Payload/<name>.app/Info.plist`, not those of the
/// extensions and frameworks deeper inside.
async fn ipa_info_plist(path: &Path) -> Result<plist::Value> {
    use futures::AsyncReadExt as _;
    let not_ipa = || format!("{} is not a readable .ipa (a zip with Payload/<name>.app inside)", path.display());
    let file = tokio::io::BufReader::new(tokio::fs::File::open(path).await.with_context(not_ipa)?);
    let mut zip = async_zip::base::read::seek::ZipFileReader::with_tokio(file).await.with_context(not_ipa)?;
    let index = zip.file().entries().iter().position(|e| e.filename().as_str().is_ok_and(is_app_info_plist)).with_context(not_ipa)?;
    let mut entry = zip.reader_with_entry(index).await.with_context(not_ipa)?;
    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes).await.with_context(not_ipa)?;
    plist::from_bytes(&bytes).with_context(not_ipa)
}

fn is_app_info_plist(name: &str) -> bool {
    let mut parts = name.split('/');
    matches!((parts.next(), parts.next(), parts.next(), parts.next()), (Some("Payload"), Some(app), Some("Info.plist"), None) if app.ends_with(".app"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_apps_own_info_plist() {
        assert!(is_app_info_plist("Payload/Demo.app/Info.plist"));
        assert!(!is_app_info_plist("Payload/Demo.app/PlugIns/W.appex/Info.plist"));
        assert!(!is_app_info_plist("Payload/Demo.app/Frameworks/F.framework/Info.plist"));
        assert!(!is_app_info_plist("Other/Demo.app/Info.plist"));
        assert!(!is_app_info_plist("Payload/Info.plist"));
    }

    #[test]
    fn reads_browse_entries() {
        let d = plist::Dictionary::from_iter([
            ("CFBundleIdentifier".to_string(), plist::Value::String("com.example.demo".into())),
            ("CFBundleName".to_string(), plist::Value::String("Demo".into())),
            ("CFBundleDisplayName".to_string(), plist::Value::String(String::new())),
            ("CFBundleShortVersionString".to_string(), plist::Value::String("1.2".into())),
            ("ApplicationType".to_string(), plist::Value::String("User".into())),
            ("Path".to_string(), plist::Value::String("/private/var/containers/Bundle/Application/X/Demo.app".into())),
        ]);
        let app = app_info(&d).unwrap();
        assert_eq!(app.name, "Demo");
        assert_eq!(app.kind, "user");
        assert!(app.is_user());
        assert_eq!(app.path, "/var/containers/Bundle/Application/X/Demo.app");
        assert_eq!(app.build, None);
    }

    fn dir() -> AppDirectory {
        AppDirectory::new(vec![
            ("/private/var/containers/Bundle/Application/X/Calculator.app".into(), "Calculator".into(), "com.apple.calculator".into()),
            ("/Applications/Preferences.app".into(), "Settings".into(), "com.apple.Preferences".into()),
        ])
    }

    #[test]
    fn widget_renderers_count_as_system_ui() {
        assert!(is_system_ui(Some(SPRINGBOARD)));
        assert!(is_system_ui(Some("com.apple.chrono.WidgetRenderer-Default")));
        assert!(draws_in_springboard(Some("com.apple.chrono.WidgetRenderer-StandBy")));
        assert!(!draws_in_springboard(Some(SPRINGBOARD)));
        assert!(!is_system_ui(Some("com.apple.Preferences")));
        assert!(!is_system_ui(None));
    }

    #[test]
    fn file_urls_are_unescaped() {
        let d = dir();
        let p = d.describe("file:///Applications/Siri%20AI.app/Siri%20AI");
        assert_eq!(p.name.as_deref(), Some("Siri AI"));
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("%ED%95%9C"), "한");
    }

    #[test]
    fn names_apps_from_their_executables() {
        let d = dir();
        let calc = d.describe("file:///private/var/containers/Bundle/Application/X/Calculator.app/Calculator");
        assert_eq!(calc, ProcName { name: Some("Calculator".into()), bundle_id: Some("com.apple.calculator".into()) });
        assert_eq!(d.describe("file:///Applications/Preferences.app/Preferences").bundle_id.as_deref(), Some("com.apple.Preferences"));
        let sb = d.describe("file:///System/Library/CoreServices/SpringBoard.app/SpringBoard");
        assert_eq!(sb.bundle_id.as_deref(), Some(SPRINGBOARD));
    }

    #[test]
    fn names_extensions_and_services_by_folder() {
        let d = dir();
        let web = d.describe("file:///System/Library/Frameworks/WebKit.framework/XPCServices/com.apple.WebKit.WebContent.xpc/com.apple.WebKit.WebContent");
        assert_eq!(web.bundle_id.as_deref(), Some("com.apple.WebKit.WebContent"));
        let ext = d.describe("file:///private/var/containers/Bundle/Application/X/Calculator.app/PlugIns/CalculatorWidget.appex/CalculatorWidget");
        assert_eq!(ext, ProcName { name: Some("CalculatorWidget".into()), bundle_id: None });
        assert!(d.knows("file:///Applications/Preferences.app/Preferences"));
        assert!(!d.knows("file:///Applications/Other.app/Other"));
        assert_eq!(d.describe("file:///usr/libexec/backboardd").name.as_deref(), Some("backboardd"));
    }
}

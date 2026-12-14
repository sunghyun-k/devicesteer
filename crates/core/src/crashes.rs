//! An app's crash reports, from the device's crash report folder.
//!
//! That folder holds every process's reports: other apps', the system's, and memory and power
//! reports that list what was running. Only reports named after the app's executable are opened,
//! and only those whose header names its bundle id are shown, so nothing about other apps is read
//! or returned.

use std::path::Path;

use anyhow::{Context, Result, bail};
use idevice::{
    Idevice, IdeviceError, ReadWrite, RsdService,
    afc::{AfcClient, opcode::AfcFopenMode},
    crashreportcopymobile::CrashReportCopyMobileClient,
};
use serde::Serialize;
use serde_json::Value;

use crate::apps::Apps;

/// The most reports `list` returns, newest first.
const MAX_REPORTS: usize = 50;

/// One crash (or other) report of an app.
#[derive(Debug, Clone, Serialize)]
pub struct CrashReport {
    /// The report's file name, which `pull` takes.
    pub name: String,
    /// When it happened, as the report says (`2026-12-14 12:34:56.00 +0900`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// `crash` for a crash; otherwise the report's own type number (a hang, a resource limit).
    pub kind: String,
    /// The exception type and signal, such as `EXC_CRASH (SIGABRT)`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exception: Option<String>,
    /// Why the system ended it, when it says (a watchdog, a memory limit).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub termination: Option<String>,
    pub size: usize,
}

/// `com.apple.crashreportmover`: on connecting it moves new reports into the folder the copy
/// service reads, and says `ping` when done. Without it the latest crash may not be listed yet.
struct CrashMover;

impl RsdService for CrashMover {
    fn rsd_service_name() -> std::borrow::Cow<'static, str> {
        "com.apple.crashreportmover.shim.remote".into()
    }

    async fn from_stream(stream: Box<dyn ReadWrite>) -> Result<Self, IdeviceError> {
        let mut idevice = Idevice::new(stream, "devicesteer");
        idevice.rsd_checkin().await?;
        let done = idevice.read_raw(4).await?;
        if done != b"ping" {
            return Err(IdeviceError::UnexpectedResponse(format!("crash report mover said {done:02x?}")));
        }
        Ok(Self)
    }
}

impl Apps {
    /// The app's reports, newest first.
    pub async fn crashes(&mut self, bundle_id: &str) -> Result<Vec<CrashReport>> {
        let exe = self.executable(bundle_id).await?;
        if let Err(e) = self.connect::<CrashMover>().await {
            // The reports already moved are still there to list.
            tracing::debug!("crash report mover: {e:#}");
        }
        let copy: CrashReportCopyMobileClient = self.connect().await?;
        let mut copy = copy.to_afc_client();
        let names = crate::step("crash report listing", copy.list_dir("/")).await?;
        let mut reports = Vec::new();
        for name in names.into_iter().filter(|n| named_for(n, &exe)) {
            let bytes = match read(&mut copy, &name).await {
                Ok(b) => b,
                Err(e) => {
                    tracing::debug!("crash report {name}: {e:#}");
                    continue;
                }
            };
            if let Some(r) = parse(&name, &bytes, bundle_id) {
                reports.push(r);
            }
        }
        // The time stamp in the name sorts as the time does.
        reports.sort_by(|a, b| b.name.cmp(&a.name));
        reports.truncate(MAX_REPORTS);
        Ok(reports)
    }

    /// Copies one of the app's reports to `local`.
    pub async fn pull_crash(&mut self, bundle_id: &str, name: &str, local: &Path) -> Result<CrashReport> {
        let exe = self.executable(bundle_id).await?;
        if name.contains('/') || !named_for(name, &exe) {
            bail!("{name} is not a report of {bundle_id}; take a name from `app crashes list {bundle_id}`");
        }
        let copy: CrashReportCopyMobileClient = self.connect().await?;
        let bytes = read(&mut copy.to_afc_client(), name).await?;
        let Some(report) = parse(name, &bytes, bundle_id) else {
            bail!("{name} is not a report of {bundle_id}; take a name from `app crashes list {bundle_id}`");
        };
        tokio::fs::write(local, &bytes).await.with_context(|| format!("could not write {}", local.display()))?;
        Ok(report)
    }

    async fn executable(&mut self, bundle_id: &str) -> Result<String> {
        let app = self.find(bundle_id).await?;
        app.executable.with_context(|| format!("{bundle_id} names no executable, so its reports can't be told apart"))
    }
}

/// One report, read with a timeout (the copy client's own `pull` takes none).
async fn read(afc: &mut AfcClient, name: &str) -> Result<Vec<u8>> {
    let path = format!("/{name}");
    let mut fd = crate::step("crash report open", afc.open(&path, AfcFopenMode::RdOnly)).await?;
    let bytes = crate::step("crash report read", fd.read_entire()).await;
    let _ = fd.close().await;
    bytes
}

/// Report files start with the process's executable name and a dash or dot
/// (`MyApp-2026-12-14-123456.ips`, `MyApp.cpu_resource-...ips`).
fn named_for(name: &str, exe: &str) -> bool {
    name.strip_prefix(exe).is_some_and(|rest| rest.starts_with('-') || rest.starts_with('.')) && name.ends_with(".ips")
}

/// An `.ips` report: a JSON header line, then the JSON body. `None` unless the header names
/// `bundle_id`: an executable name can be shared by another app.
fn parse(name: &str, bytes: &[u8], bundle_id: &str) -> Option<CrashReport> {
    let text = std::str::from_utf8(bytes).ok()?;
    let (head, body) = text.split_once('\n').unwrap_or((text, ""));
    let head: Value = serde_json::from_str(head).ok()?;
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    if s(&head, "bundleID").as_deref() != Some(bundle_id) {
        return None;
    }
    let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let bug = head.get("bug_type").map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string)).unwrap_or_default();
    let exception = body.get("exception").and_then(|e| {
        let t = s(e, "type")?;
        Some(match s(e, "signal") {
            Some(sig) => format!("{t} ({sig})"),
            None => t,
        })
    });
    let termination = body.get("termination").and_then(|t| s(t, "indicator").or_else(|| s(t, "namespace")));
    let version = match (s(&head, "app_version"), s(&head, "build_version")) {
        (Some(v), Some(b)) => Some(format!("{v} ({b})")),
        (v, b) => v.or(b),
    };
    Some(CrashReport {
        name: name.to_string(),
        time: s(&head, "timestamp"),
        version,
        kind: if bug == "309" { "crash".into() } else { bug },
        exception,
        termination,
        size: bytes.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_belong_to_the_executable() {
        assert!(named_for("Demo-2026-12-14-120000.ips", "Demo"));
        assert!(named_for("Demo.cpu_resource-2026-12-14-120000.ips", "Demo"));
        assert!(!named_for("DemoWidget-2026-12-14-120000.ips", "Demo"));
        assert!(!named_for("Demo-2026-12-14-120000.synced", "Demo"));
        assert!(!named_for("Other-2026.ips", "Demo"));
    }

    #[test]
    fn parses_a_crash_report() {
        let ips = concat!(
            r#"{"app_name":"Demo","timestamp":"2026-12-14 12:00:00.00 +0900","app_version":"1.0","build_version":"7","bug_type":"309","bundleID":"com.example.demo"}"#,
            "\n",
            r#"{"exception":{"type":"EXC_CRASH","signal":"SIGABRT"},"termination":{"indicator":"Abort trap: 6"}}"#
        );
        let r = parse("Demo-2026-12-14-120000.ips", ips.as_bytes(), "com.example.demo").unwrap();
        assert_eq!(r.kind, "crash");
        assert_eq!(r.exception.as_deref(), Some("EXC_CRASH (SIGABRT)"));
        assert_eq!(r.termination.as_deref(), Some("Abort trap: 6"));
        assert_eq!(r.version.as_deref(), Some("1.0 (7)"));
        assert!(parse("Demo-x.ips", ips.as_bytes(), "com.example.other").is_none());
        assert!(parse("Demo-x.ips", b"not json", "com.example.demo").is_none());
    }
}

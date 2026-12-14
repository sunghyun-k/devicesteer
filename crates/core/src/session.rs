//! One open tunnel to a device, and the RSD service list read over it.

use anyhow::{Context, Result, bail};
use idevice::{
    IdeviceService, RsdService,
    core_device::{AppServiceClient, DataInclusionPolicy, GENERAL_PASTEBOARD, PasteboardServiceClient, PasteboardSnapshot},
    core_device_proxy::CoreDeviceProxy,
    installation_proxy::InstallationProxyClient,
    heartbeat::HeartbeatClient,
    provider::IdeviceProvider,
    rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
    usbmuxd::UsbmuxdDevice,
};
use serde::Serialize;

use crate::{
    STEP_TIMEOUT,
    devices::{Transport, mux_addr, mux_devices, transport_of},
    display::{Display, DisplayPoller},
    step,
};

/// How long to wait for the first heartbeat "Marco", and the slack on later ones.
const HEARTBEAT_FIRST_SECS: u64 = 10;
const HEARTBEAT_GRACE_SECS: u64 = 5;

/// A service the device advertises over RSD.
#[derive(Debug, Clone, Serialize)]
pub struct ServiceInfo {
    pub name: String,
    pub port: u16,
    pub uses_remote_xpc: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_version: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
}

/// Opens an RSD service over a tunnel.
pub(crate) async fn connect_service<T: RsdService>(adapter: &mut AdapterHandle, rsd: &mut RsdHandshake) -> Result<T> {
    let name = T::rsd_service_name();
    if !rsd.services.contains_key(name.as_ref()) {
        bail!(
            "the device does not advertise {name}. If it is a developer service, the Developer \
             Disk Image is probably not mounted (a restart can unmount it): run \
             `devicesteer setup`, then retry"
        );
    }
    step(&format!("{name} connection"), T::connect_rsd(adapter, rsd)).await
}

/// An open userspace tunnel to one device.
///
/// Dropping it tears down the tunnel task and the heartbeat.
pub struct Session {
    pub udid: String,
    pub transport: Transport,
    adapter: AdapterHandle,
    rsd: RsdHandshake,
    _keep: Keep,
}

/// What keeps the tunnel open besides the adapter.
enum Keep {
    Nothing,
    /// usbmuxd's Wi-Fi: the device drops CoreDeviceProxy unless its heartbeat is answered.
    Heartbeat { _beat: Heartbeat },
    /// Our own Wi-Fi pairing: the pairing connection the tunnel was asked on (PITFALLS #55).
    Pairing { _tunnel: Box<crate::remote::RemoteTunnel> },
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("udid", &self.udid)
            .field("transport", &self.transport)
            .finish_non_exhaustive()
    }
}

impl Session {
    /// Opens a tunnel to `udid`, or to the only connected device when `udid` is `None`.
    ///
    /// USB is preferred when the device is reachable both ways; then usbmuxd's Wi-Fi; then our
    /// own Wi-Fi pairing for a device usbmuxd doesn't list (PITFALLS #50).
    pub async fn open(udid: Option<&str>) -> Result<Self> {
        match pick_target(udid).await? {
            Target::Mux(device) => {
                // Before the tunnel: an iOS 16 device fails somewhere inside it with an error
                // that reads like a dropped connection, which the daemon would keep retrying.
                let provider = device.to_provider(mux_addr(), "devicesteer");
                if let Some(r) = crate::devices::unsupported_in(&crate::setup::public_values(&provider).await) {
                    bail!("{r}, so it can't be used: tell the user");
                }
                let udid = device.udid.clone();
                match Self::open_tunnel(device).await {
                    Ok(s) => Ok(s),
                    // A device that isn't set up fails somewhere along the way with an error
                    // that doesn't say why; the setup state does. The original words stay,
                    // "connection" included.
                    Err(e) => match Box::pin(crate::setup::status(Some(&udid))).await {
                        Ok(s) if !s.ready => Err(e.context(format!("the device is not set up: {}", s.next))),
                        _ => Err(e),
                    },
                }
            }
            Target::Remote(udid) => Self::open_remote(&udid).await,
        }
    }

    async fn open_tunnel(device: UsbmuxdDevice) -> Result<Self> {
        let transport = transport_of(&device.connection_type).context("unknown usbmuxd connection type")?;
        let provider = device.to_provider(mux_addr(), "devicesteer");

        // Over Wi-Fi the device closes CoreDeviceProxy (and the tunnel with it) unless some client
        // answers its heartbeat. USB needs none.
        let keep = match transport {
            Transport::Wifi => Keep::Heartbeat { _beat: Heartbeat::start(&provider).await? },
            Transport::Usb => Keep::Nothing,
        };

        let proxy = step("CoreDeviceProxy connection", CoreDeviceProxy::connect(&provider)).await?;
        let rsd_port = proxy.tunnel_info().server_rsd_port;
        let adapter = proxy
            .create_software_tunnel()
            .map_err(|e| anyhow::anyhow!("tunnel setup failed: {e:?}"))?;
        let mut adapter = adapter.to_async_handle();
        let stream = step("RSD connection over the tunnel", adapter.connect(rsd_port)).await?;
        let rsd = step("RSD handshake", RsdHandshake::new(stream)).await?;

        Ok(Self { udid: device.udid, transport, adapter, rsd, _keep: keep })
    }

    /// Over the network with our own pairing, for a device usbmuxd doesn't list.
    async fn open_remote(udid: &str) -> Result<Self> {
        let tunnel = crate::remote::open(udid).await?;
        let mut adapter = tunnel.adapter.clone();
        let stream = step("RSD connection over the tunnel", adapter.connect(tunnel.rsd_port)).await?;
        let rsd = step("RSD handshake", RsdHandshake::new(stream)).await?;
        let prop = |k: &str| rsd.properties.get(k).and_then(|v| v.as_string()).map(str::to_owned);
        // The pairing was matched by its advert's tag; this is the device's own word for it.
        if let Some(seen) = prop("UniqueDeviceID")
            && seen != udid
        {
            bail!("the device on the network is not {udid} (it says it is {seen}); run `devices` and retry");
        }
        let version = prop("ProductVersion").or_else(|| prop("OSVersion"));
        if let Some(r) = version.as_deref().and_then(|v| crate::devices::unsupported_reason(v, prop("DeviceClass").as_deref())) {
            bail!("{r}, so it can't be used: tell the user");
        }
        crate::remote::remember(
            udid,
            crate::remote::About {
                name: None,
                product_type: prop("ProductType"),
                device_class: prop("DeviceClass"),
                os_version: version,
                build_version: prop("BuildVersion"),
            },
        );
        Ok(Self { udid: udid.to_string(), transport: Transport::Wifi, adapter, rsd, _keep: Keep::Pairing { _tunnel: Box::new(tunnel) } })
    }

    /// The services RSD lists, sorted by name.
    pub fn services(&self) -> Vec<ServiceInfo> {
        let mut list: Vec<ServiceInfo> = self
            .rsd
            .services
            .iter()
            .map(|(name, s)| ServiceInfo {
                name: name.clone(),
                port: s.port,
                uses_remote_xpc: s.uses_remote_xpc,
                service_version: s.service_version,
                features: s.features.clone().unwrap_or_default(),
            })
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    /// RSD properties of the device (OS version, model, ...), as the handshake reported them.
    pub fn properties(&self) -> &std::collections::HashMap<String, plist::Value> {
        &self.rsd.properties
    }

    /// Opens an RSD service over this tunnel.
    pub async fn connect<T: RsdService>(&mut self) -> Result<T> {
        connect_service(&mut self.adapter, &mut self.rsd).await
    }

    /// Installed apps, on this tunnel but apart from the session: an install can take minutes, and
    /// the daemon runs it without holding the device.
    pub fn apps(&self) -> crate::apps::Apps {
        crate::apps::Apps::new(self.adapter.clone(), self.rsd.clone())
    }

    /// The tunnel, for services that open their own connections over it.
    pub fn adapter(&self) -> &AdapterHandle {
        &self.adapter
    }

    /// The RSD service list, for services that open their own connections over it.
    pub fn rsd(&self) -> &RsdHandshake {
        &self.rsd
    }

    /// The display in use: size in points, rotation, and the id its video streams by.
    pub async fn display(&mut self) -> Result<Display> {
        DisplayPoller::new(self.adapter.clone(), self.rsd.clone()).ask().await
    }

    /// Launches an app by bundle id (bringing it to the front if it runs). Returns its pid.
    pub async fn launch(&mut self, bundle_id: &str, relaunch: bool) -> Result<u64> {
        let mut client: AppServiceClient<_> = self.connect().await?;
        let r = step(
            "app launch",
            client.launch_application(bundle_id, &[], relaunch, false, None, None, None),
        )
        .await?;
        Ok(u64::from(r.pid))
    }

    /// Sends `SIGKILL` to a device process. Only for system daemons that launchd starts again on
    /// demand (PITFALLS #25); never for apps the owner is using.
    pub async fn kill(&mut self, pid: i64) -> Result<()> {
        let mut client: AppServiceClient<_> = self.connect().await?;
        let pid = u32::try_from(pid).map_err(|_| anyhow::anyhow!("no such process: {pid}"))?;
        step("process signal", client.send_signal(pid, 9)).await?;
        Ok(())
    }

    /// Running processes as (pid, executable path on the device).
    pub async fn processes(&mut self) -> Result<Vec<(i64, String)>> {
        let mut client: AppServiceClient<_> = self.connect().await?;
        let list = step("process list", client.list_processes()).await?;
        Ok(list
            .into_iter()
            .filter_map(|p| Some((i64::from(p.pid), p.executable_url?.relative)))
            .collect())
    }

    /// Every installed app, system ones included: (bundle path, display name, bundle id).
    ///
    /// Through installation_proxy's `Browse` with only these attributes: CoreDevice's
    /// `listapps` did not answer within 12 s on the test iPhone, whatever the options.
    pub async fn installed_apps(&mut self) -> Result<Vec<(String, String, String)>> {
        let mut client: InstallationProxyClient = self.connect().await?;
        let options = plist::Value::Dictionary(plist::Dictionary::from_iter([
            ("ApplicationType".to_string(), plist::Value::String("Any".into())),
            (
                "ReturnAttributes".to_string(),
                plist::Value::Array(
                    ["CFBundleIdentifier", "CFBundleDisplayName", "CFBundleName", "Path"]
                        .map(|a| plist::Value::String(a.into()))
                        .to_vec(),
                ),
            ),
        ]));
        let list = step("app list", client.browse(Some(options))).await?;
        Ok(list
            .into_iter()
            .filter_map(|v| {
                let d = v.into_dictionary()?;
                let get = |k: &str| d.get(k).and_then(|v| v.as_string()).map(str::to_string);
                let id = get("CFBundleIdentifier")?;
                let path = get("Path")?;
                let name = get("CFBundleDisplayName").or_else(|| get("CFBundleName")).unwrap_or_else(|| id.clone());
                Some((path, name, id))
            })
            .collect())
    }

    /// Captures the active display. 8-bit unless `raw` (PITFALLS #63).
    ///
    /// `display` is a panel's `uniqueId`. Without one, the panel in use now is captured: a
    /// foldable has two panels, and the device on its own captures its first (the cover panel),
    /// which is black while unfolded (PITFALLS #5, #47). A phone with one panel has no id to pass.
    pub async fn screenshot(&mut self, display: Option<&str>, raw: bool) -> Result<crate::Screenshot> {
        let active = match display {
            Some(_) => None,
            None => self.display().await?.capture_id().map(str::to_owned),
        };
        let display = display.or(active.as_deref());
        let png = crate::screenshot::capture(&mut self.adapter, &mut self.rsd, display).await?;
        crate::screenshot::finish(png, raw)
    }

    /// What the device's clipboard holds, as far as it can be put back: text or one image.
    ///
    /// Read with `promiseSecondary`, which the device answers at once with each item's first
    /// type. Asking for every type (`allResolved`, idevice's `get`) makes the pasteboard daemon
    /// load them all, and a rich copy can hold it for about a minute while every other pasteboard
    /// request waits (PITFALLS #72). Text or an image that only comes in a later type is fetched
    /// on its own, and only when `read` asks for it.
    pub async fn clipboard(&mut self, read: ClipboardRead) -> Result<Clipboard> {
        let mut client: PasteboardServiceClient<_> = self.connect().await?;
        let pull = client.get_with_policy(GENERAL_PASTEBOARD, DataInclusionPolicy::PromiseSecondary);
        let snap = match tokio::time::timeout(STEP_TIMEOUT, pull).await {
            Ok(Ok(snap)) => snap,
            // Not seen: a device that refuses the policy. The full read is what worked before.
            Ok(Err(e)) => {
                tracing::debug!("promiseSecondary clipboard read failed, reading everything: {e:?}");
                let mut client: PasteboardServiceClient<_> = self.connect().await?;
                let full = client.get(GENERAL_PASTEBOARD);
                pasteboard_answer("clipboard read", STEP_TIMEOUT, full).await?
            }
            Err(_) => bail!(pasteboard_busy("clipboard read", STEP_TIMEOUT)),
        };
        if let Some(c) = Clipboard::inline(&snap) {
            return Ok(c);
        }
        if snap.items.is_empty() {
            return Ok(Clipboard::Empty);
        }
        let Some((item, uti)) = promised(&snap, read) else { return Ok(Clipboard::Other) };
        // A new connection: the service answers one request that wants a reply per connection
        // (old PITFALLS #14, PITFALLS #72).
        let mut client: PasteboardServiceClient<_> = self.connect().await?;
        let fetch = client.resolve(GENERAL_PASTEBOARD, item as i64, uti);
        let bytes = pasteboard_answer("clipboard read", RESOLVE_TIMEOUT, fetch).await?;
        Ok(match bytes {
            Some(bytes) if TEXT_UTIS.contains(&uti) => String::from_utf8(bytes).map_or(Clipboard::Other, Clipboard::Text),
            Some(bytes) => Clipboard::Image { uti: uti.to_string(), bytes },
            // The copy changed since the first read, or the app couldn't make that type.
            None => Clipboard::Other,
        })
    }

    /// Replaces the clipboard with `text`. A new connection per request: the service has
    /// answered one request per connection in the Swift implementation's use (old PITFALLS #14).
    pub async fn set_clipboard_text(&mut self, text: &str) -> Result<()> {
        let mut client: PasteboardServiceClient<_> = self.connect().await?;
        step("clipboard write", client.set_text(text, GENERAL_PASTEBOARD)).await
    }

    /// Puts back what [`Self::clipboard`] read. Empty and unknown contents become an empty text.
    pub async fn restore_clipboard(&mut self, saved: &Clipboard) -> Result<()> {
        match saved {
            Clipboard::Text(t) => self.set_clipboard_text(t).await,
            Clipboard::Image { uti, bytes } => {
                let mut client: PasteboardServiceClient<_> = self.connect().await?;
                step("clipboard write", client.set_image(bytes, uti, GENERAL_PASTEBOARD)).await
            }
            Clipboard::Empty | Clipboard::Other => self.set_clipboard_text("").await,
        }
    }
}

/// The text types a clipboard read takes, best first (idevice's `PasteboardSnapshot::text` order).
const TEXT_UTIS: [&str; 3] = ["public.utf8-plain-text", "public.plain-text", "public.text"];
/// The image types, best first (idevice's `PasteboardSnapshot::image` order).
const IMAGE_UTIS: [&str; 3] = ["public.png", "public.jpeg", "public.tiff"];
const TEXT_OR_IMAGE: [&str; 6] = [TEXT_UTIS[0], TEXT_UTIS[1], TEXT_UTIS[2], IMAGE_UTIS[0], IMAGE_UTIS[1], IMAGE_UTIS[2]];

/// How long a fetch of one promised type may take. The pasteboard daemon loads every type of the
/// copy before it answers, and an app's type it can't make fails only after about 64 s
/// (PITFALLS #72): a shorter limit would give up just before the answer.
const RESOLVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// What a clipboard read may wait for, beyond what the device sends at once (PITFALLS #72).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardRead {
    /// Only each item's first type: never holds up the pasteboard daemon. A copy whose text or
    /// image comes later reads as [`Clipboard::Other`]. For polling.
    Quick,
    /// Also text that only a later type carries. Can take about a minute on a rich copy.
    Text,
    /// Also an image that only a later type carries: what a paste saves to put back.
    TextOrImage,
}

/// The first `(item index, type)` among the text types (then, if `read` allows, the image types)
/// that an item declares but the read didn't carry.
fn promised(snap: &PasteboardSnapshot, read: ClipboardRead) -> Option<(usize, &'static str)> {
    let wanted: &[&'static str] = match read {
        ClipboardRead::Quick => return None,
        ClipboardRead::Text => &TEXT_UTIS,
        ClipboardRead::TextOrImage => &TEXT_OR_IMAGE,
    };
    wanted.iter().find_map(|uti| snap.items.iter().find(|i| i.types.iter().any(|t| t == uti)).map(|i| (i.index, *uti)))
}

/// Runs one pasteboard request. A timeout is the pasteboard daemon being busy, not the tunnel:
/// its message must not say "connection" or "tunnel", or the daemon would drop a working session
/// (lib.rs `step`).
async fn pasteboard_answer<T, E: std::fmt::Debug>(
    what: &str,
    limit: std::time::Duration,
    fut: impl std::future::Future<Output = std::result::Result<T, E>>,
) -> Result<T> {
    match tokio::time::timeout(limit, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => bail!("{what} failed (connection error: {e:?})"),
        Err(_) => bail!(pasteboard_busy(what, limit)),
    }
}

fn pasteboard_busy(what: &str, limit: std::time::Duration) -> String {
    format!(
        "{what}: the device's pasteboard did not answer within {}s. It can be busy for about a minute \
         with a rich copy (styled text from some apps); retry in a minute, or copy plain text on the device",
        limit.as_secs()
    )
}

/// A clipboard's contents, kept to put back after a paste. Never printed or logged: it is the
/// owner's.
#[derive(Clone)]
pub enum Clipboard {
    Text(String),
    Image { uti: String, bytes: Vec<u8> },
    Empty,
    /// Something that is neither text nor an image (it can't be put back).
    Other,
}

impl std::fmt::Debug for Clipboard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Clipboard::Text(_) => "Clipboard::Text(<redacted>)",
            Clipboard::Image { .. } => "Clipboard::Image(<redacted>)",
            Clipboard::Empty => "Clipboard::Empty",
            Clipboard::Other => "Clipboard::Other",
        })
    }
}

impl Clipboard {
    /// What kind of contents it is, for output.
    /// Text or an image the read carried, text first as before.
    fn inline(snap: &PasteboardSnapshot) -> Option<Clipboard> {
        if let Some(t) = snap.text() {
            Some(Clipboard::Text(t))
        } else {
            snap.image().map(|(uti, bytes)| Clipboard::Image { uti: uti.to_string(), bytes })
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Clipboard::Text(_) => "text",
            Clipboard::Image { .. } => "image",
            Clipboard::Empty => "empty",
            Clipboard::Other => "other",
        }
    }
}

/// Errors when the device `udid` names (or the only one) is too old for DeviceSteer, with a
/// message that doesn't read as a connection failure. Reads only what lockdown tells anyone, so it
/// works before trust; when even that can't be read it lets the caller go on and fail as it would.
/// A device on our own Wi-Fi pairing runs iOS 27 or later (it paired that way), so it passes.
pub async fn ensure_supported(udid: Option<&str>) -> Result<()> {
    let Target::Mux(device) = pick_target(udid).await? else { return Ok(()) };
    let provider = device.to_provider(mux_addr(), "devicesteer");
    match crate::devices::unsupported_in(&crate::setup::public_values(&provider).await) {
        Some(r) => bail!("{r}, so it can't be used: tell the user"),
        None => Ok(()),
    }
}

/// What to add when usbmuxd doesn't list a device that may well be plugged in: on Windows, Apple
/// Devices' usbmuxd can miss a device that was connected before it started (PITFALLS #53).
pub fn missing_device_hint() -> &'static str {
    if cfg!(windows) {
        ". If it is plugged in, unplug it and plug it back in: Apple Devices may not have seen it if it was connected before Apple Devices' service started"
    } else {
        ""
    }
}

/// Whether usbmuxd lists `udid` over USB. False when it can't be asked. The daemon moves a Wi-Fi
/// tunnel to USB when this turns true (PITFALLS #66).
pub async fn on_usb(udid: &str) -> bool {
    mux_devices()
        .await
        .is_ok_and(|l| l.iter().any(|d| d.udid == udid && transport_of(&d.connection_type) == Some(Transport::Usb)))
}

/// The UDID `udid` names, or the only connected device's when it is `None`.
pub async fn resolve_udid(udid: Option<&str>) -> Result<String> {
    Ok(match pick_target(udid).await? {
        Target::Mux(d) => d.udid,
        Target::Remote(u) => u,
    })
}

/// How a device is reached.
pub(crate) enum Target {
    /// Through usbmuxd (USB, or Wi-Fi when usbmuxd lists it).
    Mux(UsbmuxdDevice),
    /// Through our own Wi-Fi pairing.
    Remote(String),
}

/// The device `udid` names, or the only one: usbmuxd first, then our Wi-Fi pairings.
///
/// Without `udid`, the network is searched only when we hold pairings, so a USB-only setup pays
/// nothing for it.
pub(crate) async fn pick_target(udid: Option<&str>) -> Result<Target> {
    // No usbmuxd (Windows without Apple's device support) still leaves Wi-Fi pairings usable.
    let (mux, mux_err) = match mux_devices().await {
        Ok(l) => (l, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    if let Some(u) = udid {
        if let Ok(d) = pick_device(mux, Some(u)) {
            return Ok(Target::Mux(d));
        }
        if crate::remote::pairing(u).is_some() {
            return Ok(Target::Remote(u.to_string()));
        }
        if let Some(e) = mux_err {
            return Err(e);
        }
        bail!("device {u} is not connected (no usbmuxd connection and no Wi-Fi pairing). Run `devices` to see what is");
    }

    let stored = crate::remote::pairings();
    let mut remote: Vec<String> = Vec::new();
    if !stored.is_empty() {
        let adverts = crate::remote::browse(crate::remote::BROWSE_WAIT).await.unwrap_or_default();
        let (matched, _) = crate::remote::match_adverts(adverts, &stored);
        remote = matched.into_iter().map(|(_, p)| p.udid).collect();
    }
    let usable: Vec<&UsbmuxdDevice> = mux.iter().filter(|d| transport_of(&d.connection_type).is_some()).collect();
    remote.retain(|u| !usable.iter().any(|d| &d.udid == u));
    let mut all: Vec<String> = usable.iter().map(|d| d.udid.clone()).chain(remote.iter().cloned()).collect();
    all.sort();
    all.dedup();
    match all.len() {
        0 => match mux_err {
            Some(e) => Err(e),
            None => bail!(
                "no device is connected (usbmuxd lists none, and no Wi-Fi-paired device answers). Connect one over \
                 USB, or pair one over Wi-Fi with `devicesteer setup wifi`"
            ),
        },
        1 if !remote.is_empty() => Ok(Target::Remote(all.swap_remove(0))),
        1 => Ok(Target::Mux(pick_device(mux, None)?)),
        n => bail!("{n} devices are connected; pass --udid with one of: {}", all.join(", ")),
    }
}

fn pick_device(all: Vec<UsbmuxdDevice>, udid: Option<&str>) -> Result<UsbmuxdDevice> {
    let usable = |d: &UsbmuxdDevice| transport_of(&d.connection_type).is_some();
    let mut candidates: Vec<UsbmuxdDevice> = match udid {
        Some(u) => all.into_iter().filter(|d| d.udid == u && usable(d)).collect(),
        None => all.into_iter().filter(usable).collect(),
    };
    // USB first: lower latency, and no heartbeat to keep alive.
    candidates.sort_by_key(|d| transport_of(&d.connection_type) != Some(Transport::Usb));

    let mut udids: Vec<&str> = candidates.iter().map(|d| d.udid.as_str()).collect();
    udids.dedup();
    match (udid, udids.len()) {
        (_, 0) => match udid {
            Some(u) => bail!("device {u} is not connected (no usbmuxd connection). Run `devices` to see what is{}", missing_device_hint()),
            None => bail!("no device is connected (usbmuxd lists none). Connect one over USB{}", missing_device_hint()),
        },
        (None, n) if n > 1 => bail!(
            "{n} devices are connected; pass --udid with one of: {}",
            udids.join(", ")
        ),
        _ => Ok(candidates.swap_remove(0)),
    }
}

/// Answers the device's heartbeat in the background for as long as it lives.
struct Heartbeat(tokio::task::JoinHandle<()>);

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Heartbeat {
    /// Answers the first "Marco" before returning, so the device sees a live client before any
    /// service is asked for.
    async fn start(provider: &dyn IdeviceProvider) -> Result<Self> {
        let mut client = step("heartbeat connection", HeartbeatClient::connect(provider)).await?;
        let mut interval = step("heartbeat", client.get_marco(HEARTBEAT_FIRST_SECS)).await?;
        step("heartbeat reply", client.send_polo()).await?;
        Ok(Self(tokio::spawn(async move {
            loop {
                let next = client.get_marco(interval.saturating_add(HEARTBEAT_GRACE_SECS)).await;
                match next {
                    Ok(i) => interval = i,
                    Err(e) => {
                        tracing::debug!("heartbeat ended: {e:?}");
                        break;
                    }
                }
                if client.send_polo().await.is_err() {
                    break;
                }
            }
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idevice::core_device::{PasteboardEntry, PasteboardItem, PasteboardPayload};
    use idevice::usbmuxd::Connection;

    /// A styled copy as `promiseSecondary` answers it: the first type inline, the rest promised.
    fn rich_copy(types: &[&str]) -> PasteboardSnapshot {
        let data = types
            .iter()
            .enumerate()
            .map(|(i, t)| PasteboardEntry {
                uti: t.to_string(),
                payload: if i == 0 { PasteboardPayload::Inline(b"{}".to_vec()) } else { PasteboardPayload::Promised { size: Some(9) } },
            })
            .collect();
        let item = PasteboardItem { index: 0, types: types.iter().map(|t| t.to_string()).collect(), data };
        PasteboardSnapshot { pasteboard_name: None, change_count: Some(1), items: vec![item] }
    }

    #[test]
    fn a_promised_text_or_image_is_fetched_only_when_the_read_asks() {
        let snap = rich_copy(&["public.rtf", "public.png", "public.utf8-plain-text"]);
        assert!(Clipboard::inline(&snap).is_none());
        assert_eq!(promised(&snap, ClipboardRead::Quick), None);
        assert_eq!(promised(&snap, ClipboardRead::Text), Some((0, "public.utf8-plain-text")));
        assert_eq!(promised(&snap, ClipboardRead::TextOrImage), Some((0, "public.utf8-plain-text")));
        let picture = rich_copy(&["public.rtf", "public.jpeg"]);
        assert_eq!(promised(&picture, ClipboardRead::Text), None);
        assert_eq!(promised(&picture, ClipboardRead::TextOrImage), Some((0, "public.jpeg")));
    }

    fn dev(udid: &str, connection_type: Connection) -> UsbmuxdDevice {
        UsbmuxdDevice { connection_type, udid: udid.into(), device_id: 0 }
    }

    #[test]
    fn a_device_on_usb_and_wifi_is_reached_over_usb() {
        // usbmuxd lists the Wi-Fi entry first here; a tunnel reopened after Wi-Fi dropped must not
        // go back to it (PITFALLS #66).
        let wifi = || dev("A", Connection::Network("192.0.2.1".parse().unwrap()));
        let picked = pick_device(vec![wifi(), dev("A", Connection::Usb)], Some("A")).unwrap();
        assert_eq!(transport_of(&picked.connection_type), Some(Transport::Usb));
        let picked = pick_device(vec![wifi(), dev("A", Connection::Usb)], None).unwrap();
        assert_eq!(transport_of(&picked.connection_type), Some(Transport::Usb));
        // Wi-Fi only: Wi-Fi.
        let picked = pick_device(vec![wifi()], Some("A")).unwrap();
        assert_eq!(transport_of(&picked.connection_type), Some(Transport::Wifi));
    }
}

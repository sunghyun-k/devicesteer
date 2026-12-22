//! Device layer for DeviceSteer.
//!
//! Everything goes through [idevice](https://github.com/jkcoxson/idevice), with no dependency on
//! Xcode or CoreDevice on the host:
//!
//! ```text
//! usbmuxd (USB or Wi-Fi) -> lockdown -> CoreDeviceProxy -> CDTunnel
//!   -> userspace TCP stack -> RSD handshake -> RemoteXPC services
//! ```
//!
//! A device paired over Wi-Fi with DeviceSteer itself (`remote.rs`) skips usbmuxd and lockdown:
//! `_remotepairing._tcp` -> pair-verify -> TLS-PSK -> CDTunnel, then the same from the TCP stack on.
//!
//! The same path works on macOS and Windows (Apple's usbmuxd ships with iTunes / Apple Devices
//! there). Nothing needs root or a TUN interface.

mod apps;
mod container;
mod crashes;
pub mod ax;
mod control;
mod coredevice;
mod devices;
#[cfg(windows)]
mod dnssd;
mod display;
mod input;
pub mod keyboard;
mod lock;
mod media;
mod models;
mod mp4;
pub mod paths;
pub mod preferences;
mod record;
mod remote;
mod resample;
pub mod rotate;
pub mod screenshot;
mod video;
mod session;
mod settings;
pub mod syslog;
pub mod setup;
pub mod trace;
mod typing;

pub use apps::{AppInfo, Apps};
pub use crashes::CrashReport;
pub use container::{ContainerEntry, ContainerScope, Transfer};
pub use control::{Controller, Sent};
pub use devices::{
    APPLE_DEVICES_STORE_URL, DeviceInfo, DeviceList, MIN_OS_MAJOR, Transport, UsbmuxdMissing, list_devices, unsupported_reason,
};
pub use display::{Display, DisplayPoller, Rotation};
pub use typing::{KeyboardLanguage, Pasted, TypeMethod, Typed};
pub use input::{Button, Edge, Input, Interrupt, MAX_FINGERS, Motion, Pinch, TAP_HOLD, TouchPhase, Via};
pub use lock::{KeepAwake, LockProbe, LockState};
pub use media::{MediaMode, MediaPacket, MediaSession, MediaStatus, StreamKind, StreamStatus, server_status, stop_leftovers};
pub use record::{Frame, FrameStream, RecordSummary, Recorder};
pub use resample::Resampler;
pub use rotate::{Rotated, Turn};
pub use screenshot::Screenshot;
pub use session::{Clipboard, ClipboardRead, ServiceInfo, Session, ensure_supported, missing_device_hint, on_usb, resolve_udid};
pub use setup::{SetupStatus, SetupStep};
pub use settings::{DeviceSettings, Setting, TEXT_SIZES, Toggle};
pub use video::ParameterSets;

/// How long one connection step (usbmuxd, lockdown, proxy, RSD) may take before we give up.
pub(crate) const STEP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

/// Runs one connection step with [`STEP_TIMEOUT`] and names the step in the error.
///
/// Connection-failure messages must say "connection" or "tunnel": a resident process that caches
/// sessions (the future per-device daemon) drops its cached session when it sees those words.
pub(crate) async fn step<T, E, F>(what: &str, fut: F) -> anyhow::Result<T>
where
    F: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Debug,
{
    match tokio::time::timeout(STEP_TIMEOUT, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => anyhow::bail!("{what} failed (connection error: {e:?})"),
        Err(_) => anyhow::bail!(
            "{what} timed out after {}s (connection stalled)",
            STEP_TIMEOUT.as_secs()
        ),
    }
}

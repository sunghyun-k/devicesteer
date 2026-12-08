//! Whether the device is locked, from CoreDevice's `getlockstate`, and the keep-awake pulse that
//! stops it from locking itself while an agent works (PITFALLS #77, #78).

use std::time::Duration;

use anyhow::{Result, anyhow};
use idevice::{
    ReadWrite, RsdService,
    core_device::hid::{ButtonState, IndigoHidClient},
    rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
};
use serde::{Serialize, Serializer};

use crate::{coredevice::CoreDeviceError, display::DeviceInfoLink, step};

const FEATURE_LOCK_STATE: &str = "com.apple.coredevice.feature.getlockstate";
/// How long one `getlockstate` may take; it shares `getdisplayinfo`'s service, which answers in
/// tens of milliseconds but now and then not at all (PITFALLS #27).
const ASK_TIMEOUT: Duration = Duration::from_millis(1500);

/// Whether the device is locked. Serialized as `true`, `false` or `null` (unknown).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LockState {
    Locked,
    Unlocked,
    /// The device didn't say: an iOS build without `getlockstate`, an answer without the keys,
    /// or no connection. Never guessed from lockdown's `PasswordProtected`, which only says
    /// whether a passcode is set (PITFALLS #78).
    #[default]
    Unknown,
}

impl LockState {
    pub fn locked(self) -> Option<bool> {
        match self {
            Self::Locked => Some(true),
            Self::Unlocked => Some(false),
            Self::Unknown => None,
        }
    }
}

impl Serialize for LockState {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.locked().serialize(s)
    }
}

/// The lock state in a `getlockstate` output: `passcodeLocked`, or else `locked` (PITFALLS #78).
fn parse(output: &plist::Value) -> LockState {
    let Some(d) = output.as_dictionary() else { return LockState::Unknown };
    match ["passcodeLocked", "locked"].iter().find_map(|k| d.get(k).and_then(plist::Value::as_boolean)) {
        Some(true) => LockState::Locked,
        Some(false) => LockState::Unlocked,
        None => LockState::Unknown,
    }
}

/// Asks the device whether it is locked, on a connection of its own that it keeps between calls.
pub struct LockProbe {
    adapter: AdapterHandle,
    rsd: RsdHandshake,
    link: Option<DeviceInfoLink>,
    /// The device answered with an error (an iOS build that doesn't implement it, PITFALLS #78):
    /// asking again would only fill the log.
    unsupported: bool,
}

impl LockProbe {
    pub fn new(adapter: AdapterHandle, rsd: RsdHandshake) -> Self {
        Self { adapter, rsd, link: None, unsupported: false }
    }

    /// The lock state now; [`LockState::Unknown`] when the device doesn't say. Never fails: a
    /// lock state is extra information, and the caller goes on without it.
    pub async fn ask(&mut self) -> LockState {
        if self.unsupported {
            return LockState::Unknown;
        }
        let mut link = match self.link.take() {
            Some(l) => l,
            None => match step("lock state connection", DeviceInfoLink::connect_rsd(&mut self.adapter, &mut self.rsd)).await {
                Ok(l) => l,
                Err(e) => {
                    tracing::debug!("lock state: {e:#}");
                    return LockState::Unknown;
                }
            },
        };
        match tokio::time::timeout(ASK_TIMEOUT, link.invoke(FEATURE_LOCK_STATE, idevice::xpc::Dictionary::new(), None)).await {
            Ok(Ok(out)) => {
                self.link = Some(link);
                let state = parse(&out);
                if state == LockState::Unknown {
                    tracing::debug!("lock state: the answer has neither passcodeLocked nor locked");
                }
                state
            }
            Ok(Err(e)) if e.chain().any(|c| c.is::<CoreDeviceError>()) => {
                tracing::info!("lock state: the device refused getlockstate ({e:#}); not asking again on this tunnel");
                self.unsupported = true;
                LockState::Unknown
            }
            Ok(Err(e)) => {
                tracing::debug!("lock state: {e:#}");
                LockState::Unknown
            }
            Err(_) => {
                tracing::debug!("lock state: no answer within {ASK_TIMEOUT:?}");
                LockState::Unknown
            }
        }
    }
}

/// The consumer-page usage with no function that keep-awake presses: the device takes it as
/// activity and restarts its auto-lock timer (PITFALLS #77).
const KEEP_AWAKE_USAGE: (u64, u64) = (0x0C, 0x00);

/// Presses [`KEEP_AWAKE_USAGE`] on `hid.indigo`, which works without a media stream (PITFALLS #7),
/// so keeping the device awake doesn't start screen sharing or its indicator.
pub struct KeepAwake {
    adapter: AdapterHandle,
    rsd: RsdHandshake,
    indigo: Option<IndigoHidClient<Box<dyn ReadWrite>>>,
}

impl KeepAwake {
    pub fn new(adapter: AdapterHandle, rsd: RsdHandshake) -> Self {
        Self { adapter, rsd, indigo: None }
    }

    /// One press and release. A failed one drops the connection; the next opens another.
    pub async fn pulse(&mut self) -> Result<()> {
        if self.indigo.is_none() {
            let indigo = step("keep-awake HID connection", IndigoHidClient::connect_rsd(&mut self.adapter, &mut self.rsd)).await?;
            self.indigo = Some(indigo);
        }
        let indigo = self.indigo.as_mut().expect("connected above");
        let (page, usage) = KEEP_AWAKE_USAGE;
        let r = async {
            indigo
                .send_button(page, usage, ButtonState::Down)
                .await
                .map_err(|e| anyhow!("keep-awake press failed (connection error: {e:?})"))?;
            indigo
                .send_button(page, usage, ButtonState::Up)
                .await
                .map_err(|e| anyhow!("keep-awake release failed (connection error: {e:?})"))
        }
        .await;
        if r.is_err() {
            self.indigo = None;
        }
        r
    }

    /// Closes the HID connection, if one is open.
    pub fn stop(&mut self) {
        self.indigo = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict(pairs: &[(&str, plist::Value)]) -> plist::Value {
        plist::Value::Dictionary(pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect())
    }

    #[test]
    fn reads_passcode_locked_then_locked() {
        assert_eq!(parse(&dict(&[("passcodeLocked", true.into())])), LockState::Locked);
        assert_eq!(parse(&dict(&[("locked", false.into())])), LockState::Unlocked);
        // passcodeLocked wins when both are there.
        assert_eq!(parse(&dict(&[("passcodeLocked", false.into()), ("locked", true.into())])), LockState::Unlocked);
    }

    #[test]
    fn anything_else_is_unknown() {
        assert_eq!(parse(&dict(&[])), LockState::Unknown);
        assert_eq!(parse(&dict(&[("PasswordProtected", true.into())])), LockState::Unknown);
        assert_eq!(parse(&dict(&[("locked", "yes".into())])), LockState::Unknown);
        assert_eq!(parse(&plist::Value::Boolean(true)), LockState::Unknown);
    }

    #[test]
    fn serializes_as_a_nullable_bool() {
        assert_eq!(serde_json::to_string(&LockState::Locked).unwrap(), "true");
        assert_eq!(serde_json::to_string(&LockState::Unlocked).unwrap(), "false");
        assert_eq!(serde_json::to_string(&LockState::Unknown).unwrap(), "null");
    }
}

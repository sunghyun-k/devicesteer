//! Touch and hardware-button input over CoreDevice HID.
//!
//! Touches go to `hid.universalhidservice` as touchscreen reports, buttons to `hid.indigo`. The
//! device only acts on them while a screen-sharing media stream runs (PITFALLS #7), so callers
//! keep a [`crate::MediaSession`] open for as long as an [`Input`] is.
//!
//! Edge swipes ([`Input::edge_drag`]) go to `hid.indigo` as `IndigoDigitizerEvent`s instead, with
//! a fallback to the touchscreen path: that path is not yet checked on a device (PITFALLS #76).
//!
//! The waits (devices listed, warm-up, the "released" first report, tap hold, gap between
//! touches, settle before closing) are adapted from iphone-cli `src/device/input.rs`, MIT, see
//! THIRD_PARTY_NOTICES.md. PITFALLS #8 has what each one prevents.

use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail};
use idevice::{
    ReadWrite, RsdService,
    core_device::hid::{
        ButtonState, DIGITIZER_SURFACE_MAIN_TOUCHSCREEN, DigitizerEdge, DigitizerEventType, DigitizerTarget, HidSurface,
        IndigoHidClient, KeyboardUsage, MainKeyboardService, TOUCHSCREEN_CONTACT_COUNT_MAXIMUM, TOUCHSCREEN_STATE_CONTACT,
        TOUCHSCREEN_STATE_RELEASE, TouchscreenContact, UniversalHidServiceClient, build_multitouch_report,
        build_touchscreen_report,
    },
    rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
};
use serde::{Deserialize, Serialize};

use crate::{
    display::Display,
    keyboard::{self, Stroke},
    step,
};

/// Longest wait for the device to list a new connection's HID devices.
const DEVICES_READY: Duration = Duration::from_secs(5);
/// After the devices are listed, the system still has to open them; a touch before that is held
/// and replayed all at once (PITFALLS #8).
const WARMUP: Duration = Duration::from_millis(300);
/// Keep the touch connection quiet this long after a release before closing it.
const SETTLE: Duration = Duration::from_millis(300);
/// After a home-button release, before closing (PITFALLS #6, old #17).
const BUTTON_SETTLE: Duration = Duration::from_millis(800);
/// Shortest pause between a release and the next touch, so two taps aren't a double tap.
const TOUCH_GAP: Duration = Duration::from_millis(150);
/// How long a tap holds the finger down.
pub const TAP_HOLD: Duration = Duration::from_millis(50);
/// Time between touch samples while dragging.
const DRAG_STEP: Duration = Duration::from_millis(16);
/// A live touch with no report for this long before its `up` was resting (PITFALLS #17).
const RESTING: Duration = Duration::from_millis(50);
/// Reports at the resting point sent before such an `up`, `DRAG_STEP` apart.
const STILL_SAMPLES: u32 = 4;
/// How far those reports wobble, in report units: about one pixel on a phone. Reports at exactly
/// the same point don't count as samples (PITFALLS #17).
const STILL_WOBBLE: u16 = 51;
/// How far (screen points) a live touch may stray from where it went down and still be a tap:
/// within it the device starts no scroll, so there is no speed to cancel before the `up`
/// (PITFALLS #17) and the still reports, 65 ms, are left out (PITFALLS #34).
const TAP_SLOP: f64 = 4.0;
/// Pause between the release of one tap and the contact of the next in a double (or triple) tap:
/// well under [`TOUCH_GAP`], the gap that keeps separate taps apart (PITFALLS #8, #76).
pub const MULTI_TAP_GAP: Duration = Duration::from_millis(80);
/// Longest hold of a tap (a long press).
pub const MAX_HOLD: Duration = Duration::from_secs(10);
/// Most taps in one `tap`.
pub const MAX_TAPS: u32 = 3;
/// Most fingers in one touchscreen report.
pub const MAX_FINGERS: usize = TOUCHSCREEN_CONTACT_COUNT_MAXIMUM as usize;
/// Distance between the fingers of a multi-finger tap, in screen points: about a fingertip apart.
pub const FINGER_SPACING: f64 = 40.0;
/// Two fingers closer than this (screen points) may be taken for one.
pub const MIN_FINGER_DISTANCE: f64 = 20.0;
/// Both fingers of a pinch rest this long before they move, so the device sees two fingers down
/// before it sees motion (PITFALLS #76).
const PINCH_REST: Duration = Duration::from_millis(60);

/// A hardware button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Button {
    Home,
    Lock,
    VolumeUp,
    VolumeDown,
    /// The Eject key: with a hardware keyboard attached, shows or hides the on-screen keyboard
    /// (PITFALLS #39).
    Eject,
}

impl Button {
    pub const NAMES: &str = "home, lock, volume_up, volume_down, eject";

    pub fn parse(name: &str) -> Result<Self> {
        Ok(match name.trim().to_lowercase().replace('-', "_").as_str() {
            "home" => Self::Home,
            "lock" | "power" => Self::Lock,
            "volume_up" => Self::VolumeUp,
            "volume_down" => Self::VolumeDown,
            "eject" => Self::Eject,
            other => bail!("unknown button `{other}`; use one of: {}", Self::NAMES),
        })
    }

    /// HID consumer-page usage, and how long to hold it.
    fn usage(self) -> (u64, u64, Duration) {
        let ms = Duration::from_millis;
        match self {
            Self::Home => (0x0C, 0x40, ms(80)),
            // Well under SpringBoard's long press (reported at about 0.4 s elsewhere, which opens
            // Siri where the side button is set to): 200 ms has worked here, and a shorter one is
            // unconfirmed on a device.
            Self::Lock => (0x0C, 0x30, ms(200)),
            Self::VolumeUp => (0x0C, 0xE9, ms(80)),
            Self::VolumeDown => (0x0C, 0xEA, ms(80)),
            Self::Eject => (0x0C, 0xB8, ms(80)),
        }
    }
}

/// How a drag ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Motion {
    /// Constant speed, lifted while moving: lists keep coasting.
    Flick,
    /// Slows to a stop before lifting: content moves by the finger's distance and stays.
    Place,
}

/// The screen edge a system edge swipe starts from (home, Control Center, Notification Center,
/// back). Sent as an `IndigoDigitizerEvent`'s `edge` (PITFALLS #76).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Edge {
    Top,
    Left,
    Bottom,
    Right,
}

impl Edge {
    pub const NAMES: &str = "top, left, bottom, right";

    pub fn parse(name: &str) -> Result<Self> {
        Ok(match name.trim().to_lowercase().as_str() {
            "top" => Self::Top,
            "left" => Self::Left,
            "bottom" => Self::Bottom,
            "right" => Self::Right,
            other => bail!("unknown edge `{other}`; use one of: {}", Self::NAMES),
        })
    }

    fn digitizer(self) -> DigitizerEdge {
        match self {
            Self::Top => DigitizerEdge::Top,
            Self::Left => DigitizerEdge::Left,
            Self::Bottom => DigitizerEdge::Bottom,
            Self::Right => DigitizerEdge::Right,
        }
    }
}

/// Which way a gesture went to the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Via {
    /// Touchscreen reports on `hid.universalhidservice`, the way every other touch goes.
    Touchscreen,
    /// `IndigoDigitizerEvent`s on `hid.indigo` (PITFALLS #76).
    Indigo,
}

/// Where `n` fingers of a multi-finger tap go: in a row across `at`, [`FINGER_SPACING`] apart.
/// Fails when one would be off the screen (`screen` in points).
pub fn finger_points(at: (f64, f64), n: usize, screen: (f64, f64)) -> Result<Vec<(f64, f64)>> {
    if n == 0 || n > MAX_FINGERS {
        bail!("a tap takes 1 to {MAX_FINGERS} fingers");
    }
    let first = at.0 - FINGER_SPACING * (n - 1) as f64 / 2.0;
    let points: Vec<_> = (0..n).map(|i| (first + FINGER_SPACING * i as f64, at.1)).collect();
    if points.iter().any(|p| !on_screen(*p, screen)) {
        bail!(
            "{n} fingers {FINGER_SPACING} points apart around ({}, {}) don't fit on the {}x{} point screen; tap nearer the middle",
            at.0, at.1, screen.0, screen.1
        );
    }
    Ok(points)
}

fn on_screen((x, y): (f64, f64), (w, h): (f64, f64)) -> bool {
    (0.0..=w).contains(&x) && (0.0..=h).contains(&y)
}

/// A two-finger pinch and turn around `center` (screen points), as [`Input::pinch`] makes it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pinch {
    pub center: (f64, f64),
    /// Distance between the fingers as they go down, and as they lift (points).
    pub from: f64,
    pub to: f64,
    /// How far the line between them turns, in degrees: clockwise as the user sees the screen.
    pub turn: f64,
}

impl Pinch {
    /// Checks the fingers stay on `screen` and apart. With `to` > `from` it zooms in.
    pub fn new(center: (f64, f64), from: f64, to: f64, turn: f64, screen: (f64, f64)) -> Result<Self> {
        if !(from.is_finite() && to.is_finite() && turn.is_finite()) {
            bail!("pinch distances and angle are numbers");
        }
        if from.min(to) < MIN_FINGER_DISTANCE {
            bail!("the fingers would come closer than {MIN_FINGER_DISTANCE} points, where they may be taken for one; use a larger --distance or a scale nearer 1");
        }
        let p = Self { center, from, to, turn };
        // Sampled densely enough that a turned path can't leave the screen between two samples by
        // more than a fraction of a point.
        for i in 0..=64 {
            let [a, b] = p.at(f64::from(i) / 64.0);
            if !on_screen(a, screen) || !on_screen(b, screen) {
                bail!(
                    "the pinch around ({}, {}) goes off the {}x{} point screen; move the center in, or use a smaller --distance or --scale",
                    center.0, center.1, screen.0, screen.1
                );
            }
        }
        Ok(p)
    }

    /// Where the two fingers are at `t` (0 down, 1 lifted) along the eased path, in points.
    pub fn at(&self, t: f64) -> [(f64, f64); 2] {
        let e = ease_in_out(t.clamp(0.0, 1.0));
        let r = (self.from + (self.to - self.from) * e) / 2.0;
        let angle = (self.turn * e).to_radians();
        let (dx, dy) = (r * angle.cos(), r * angle.sin());
        [(self.center.0 - dx, self.center.1 - dy), (self.center.0 + dx, self.center.1 + dy)]
    }
}

/// Smoothstep: starts and ends at rest, so the fingers neither jump off nor fling on lifting.
fn ease_in_out(t: f64) -> f64 {
    t * t * (3.0 - 2.0 * t)
}

/// The fingers of one multi-finger report, contact identities in order.
fn contacts(points: &[(u16, u16)], touching: bool) -> Vec<TouchscreenContact> {
    points
        .iter()
        .enumerate()
        .map(|(i, &(x, y))| TouchscreenContact { identity: i as u8, touching, x, y })
        .collect()
}

/// One step of a touch that a client drives live (the viewer's mouse): finger down, moved to a
/// point, or lifted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TouchPhase {
    Down,
    Move,
    Up,
}

/// A finger that is down between live touch calls.
#[derive(Debug, Clone, Copy)]
struct Held {
    at: (u16, u16),
    since: Instant,
    /// When the last report went out.
    reported: Instant,
    /// Where it went down (screen points), and whether it has left [`TAP_SLOP`] around there.
    origin: (f64, f64),
    moved: bool,
}

/// Raised when nobody waits for the input any more: the client that asked for it went away
/// (an agent's CLI killed mid-command). [`Input`] then starts no new contact or key press, so a
/// `scroll --until` or a long `type` doesn't go on driving the device for nobody. A gesture
/// already down still finishes through its release: a finger or key left down is worse (PITFALLS
/// #85).
#[derive(Clone, Default, Debug)]
pub struct Interrupt(Arc<AtomicBool>);

impl Interrupt {
    pub fn raise(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn raised(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// The error a refused input returns. It says neither "connection" nor "tunnel": those words
    /// make the daemon drop the device's tunnel, which is fine.
    pub fn check(&self) -> Result<()> {
        if self.raised() {
            bail!("input stopped: the client that sent this command went away before it finished");
        }
        Ok(())
    }
}

/// An open HID connection, ready for touches.
pub struct Input {
    hid: UniversalHidServiceClient<Box<dyn ReadWrite>>,
    indigo: Option<IndigoHidClient<Box<dyn ReadWrite>>>,
    adapter: AdapterHandle,
    rsd: RsdHandshake,
    /// The touchscreen reports go to.
    touchscreen: u64,
    last_release: Option<Instant>,
    settle: Duration,
    /// The finger of a live touch, while it is down.
    held: Option<Held>,
    /// The keyboard surface key reports go to.
    keyboard: u64,
    /// Keys a client holds down between live key calls (the viewer's keyboard).
    keys_down: BTreeSet<u8>,
    /// The hardware keyboard we attached, while it is (see [`Input::connect_keyboard`]).
    hardware: Option<MainKeyboardService>,
    /// Checked before every new contact or key press of a gesture or keystroke this sends on its
    /// own (not the viewer's live touches and keys, whose client is there to lift them).
    pub(crate) interrupt: Interrupt,
}

/// The keyboard surface every universalhidservice connection gets (old PITFALLS #11).
const KEYBOARD_SURFACE: u64 = 512;
/// Time between attaching the hardware keyboard and its first key.
const KEYBOARD_ATTACH: Duration = Duration::from_millis(700);
/// Time between the reports of one key press. Dev measured 20 ms per step as reliable over Wi-Fi.
const KEY_STEP: Duration = Duration::from_millis(20);

/// The touchscreens among a connection's HID surfaces: `CoreDevice touchscreen(<display>)`.
fn touchscreens(surfaces: &[HidSurface]) -> Vec<(u64, String)> {
    surfaces
        .iter()
        .filter_map(|s| {
            let id = s.product.as_deref()?.strip_prefix("CoreDevice touchscreen(")?.strip_suffix(')')?;
            Some((s.service_id, id.to_string()))
        })
        .collect()
}

async fn devices_ready(hid: &mut UniversalHidServiceClient<Box<dyn ReadWrite>>) -> Option<Vec<HidSurface>> {
    match tokio::time::timeout(DEVICES_READY, hid.list_connected_services()).await {
        Ok(Ok(list)) => Some(list),
        other => {
            tracing::debug!("input: HID devices not listed: {other:?}");
            None
        }
    }
}

impl Input {
    /// Opens the touch connection and waits until the device can take touches on `display`.
    ///
    /// Takes the tunnel handles by value: a future holding references to them across awaits is
    /// not `Send` for every lifetime, and the daemon spawns these futures.
    pub async fn open(mut adapter: AdapterHandle, mut rsd: RsdHandshake, display: Display) -> Result<Self> {
        let mut hid = step(
            "HID service connection",
            UniversalHidServiceClient::connect_rsd(&mut adapter, &mut rsd),
        )
        .await?;
        let listed = devices_ready(&mut hid).await;
        let screens = listed.as_deref().map(touchscreens).unwrap_or_default();
        // One panel lists `touchscreen(nil)`; a foldable lists one per panel, named by display.
        let touchscreen = match screens.len() {
            0 | 1 => screens.first().map_or(DIGITIZER_SURFACE_MAIN_TOUCHSCREEN, |s| s.0),
            _ => screens
                .iter()
                .find(|(_, id)| *id == display.unique_id)
                .map(|s| s.0)
                .ok_or_else(|| anyhow!("no touchscreen belongs to the active display {}", display.unique_id))?,
        };
        let keyboard = listed
            .as_deref()
            .and_then(|l| l.iter().find(|s| s.product.as_deref() == Some("CoreDevice keyboard")))
            .map_or(KEYBOARD_SURFACE, |s| s.service_id);
        let mut input = Self {
            hid,
            indigo: None,
            adapter,
            rsd,
            touchscreen,
            last_release: None,
            settle: SETTLE,
            held: None,
            keyboard,
            keys_down: BTreeSet::new(),
            hardware: None,
            interrupt: Interrupt::default(),
        };
        // A "finger up" with no finger down does nothing, but the first report on a new
        // connection is sometimes lost and takes a gesture with it (PITFALLS #8).
        input.report(TOUCHSCREEN_STATE_RELEASE, 65535, 65535).await?;
        tokio::time::sleep(WARMUP).await;
        input.report(TOUCHSCREEN_STATE_RELEASE, 65535, 65535).await?;
        // The same for the keyboard: on a new connection the first `type` lost every key once
        // (PITFALLS #37). A report with no key down does nothing.
        input.key_report(&[]).await?;
        tokio::time::sleep(Duration::from_millis(60)).await;
        Ok(input)
    }

    async fn report(&mut self, state: u8, x: u16, y: u16) -> Result<()> {
        let bytes = build_touchscreen_report(state, x, y, None);
        let began = Instant::now();
        let r = self
            .hid
            .send_report(self.touchscreen, bytes)
            .await
            .map_err(|e| anyhow!("touch report failed (connection error: {e:?})"));
        crate::trace::line("hid", format_args!("{state} {x} {y} {}", began.elapsed().as_micros()));
        r
    }

    async fn gap(&self) {
        if let Some(t) = self.last_release {
            let since = t.elapsed();
            if since < TOUCH_GAP {
                tokio::time::sleep(TOUCH_GAP - since).await;
            }
        }
    }

    async fn release(&mut self, x: u16, y: u16) -> Result<()> {
        let r = self.report(TOUCHSCREEN_STATE_RELEASE, x, y).await;
        self.last_release = Some(Instant::now());
        r
    }

    /// Whether a live touch has a finger down.
    pub fn touching(&self) -> bool {
        self.held.is_some()
    }

    /// One step of a live touch, at `at` in screen points. `Up` may leave out the point: the finger
    /// lifts where it is.
    ///
    /// The reports go out as the calls come, so the path is the caller's. There is no gap before
    /// a contact (PITFALLS #8) because a person's two quick clicks are meant as a double tap. A
    /// `Move` with no finger down puts one down; an `Up` with none does nothing.
    pub async fn touch(&mut self, display: &Display, phase: TouchPhase, at: Option<(f64, f64)>) -> Result<()> {
        let point = at;
        let at = at.map(|p| display.report_point(p));
        match (phase, self.held) {
            (TouchPhase::Down | TouchPhase::Move, held) => {
                let (Some(at), Some(point)) = (at, point) else { bail!("a touch down or move needs a point") };
                // A finger that stays put sends nothing: the device keeps it down (a long press).
                if held.is_some_and(|h| h.at == at) {
                    return Ok(());
                }
                self.report(TOUCHSCREEN_STATE_CONTACT, at.0, at.1).await?;
                let (since, origin, moved) = held.map_or((Instant::now(), point, false), |h| (h.since, h.origin, h.moved));
                let moved = moved || (point.0 - origin.0).hypot(point.1 - origin.1) > TAP_SLOP;
                self.held = Some(Held { at, since, reported: Instant::now(), origin, moved });
                Ok(())
            }
            (TouchPhase::Up, None) => Ok(()),
            (TouchPhase::Up, Some(h)) => {
                let at = at.unwrap_or(h.at);
                if at != h.at {
                    self.report(TOUCHSCREEN_STATE_CONTACT, at.0, at.1).await?;
                } else if h.moved && h.reported.elapsed() >= RESTING {
                    // The device takes the speed of the last reports that moved, however long
                    // ago: a finger that rested and then lifted would fling the list. Show it
                    // still, with samples that move by a pixel (PITFALLS #17).
                    for i in 0..STILL_SAMPLES {
                        let x = if i % 2 == 0 { at.0.saturating_add(STILL_WOBBLE) } else { at.0 };
                        self.report(TOUCHSCREEN_STATE_CONTACT, x, at.1).await?;
                        tokio::time::sleep(DRAG_STEP).await;
                    }
                }
                // A trackpad tap-to-click sends down and up within a millisecond or two; hold
                // for as long as a tap does, or the device may miss the touch.
                if let Some(wait) = TAP_HOLD.checked_sub(h.since.elapsed()) {
                    tokio::time::sleep(wait).await;
                }
                self.held = None;
                self.release(at.0, at.1).await
            }
        }
    }

    /// Lifts a live touch's finger, if one is down, before a gesture of our own.
    async fn lift(&mut self) -> Result<()> {
        match self.held.take() {
            Some(h) => self.release(h.at.0, h.at.1).await,
            None => Ok(()),
        }
    }

    /// Finger down at `at` (screen points as the user sees them), held for `hold`, then lifted.
    /// `on_contact` runs as the finger goes down, after any wait before it.
    pub async fn tap(&mut self, display: &Display, at: (f64, f64), hold: Duration, on_contact: impl FnOnce()) -> Result<()> {
        let mut once = Some(on_contact);
        self.tap_fingers(display, &[at], hold, 1, || once.take().map_or((), |f| f())).await
    }

    /// One finger per point in `at` (screen points), all down at once, held for `hold`, lifted;
    /// `count` times, [`MULTI_TAP_GAP`] apart, so two make a double tap. `on_contact` runs each time
    /// the fingers go down.
    ///
    /// One finger goes as the single-contact report every other touch uses; more go in one
    /// multi-contact report, each with its own contact identity (PITFALLS #76).
    pub async fn tap_fingers(
        &mut self,
        display: &Display,
        at: &[(f64, f64)],
        hold: Duration,
        count: u32,
        mut on_contact: impl FnMut(),
    ) -> Result<()> {
        if at.is_empty() || at.len() > MAX_FINGERS {
            bail!("a tap takes 1 to {MAX_FINGERS} fingers");
        }
        self.lift().await?;
        let points: Vec<_> = at.iter().map(|p| display.report_point(*p)).collect();
        self.gap().await;
        for i in 0..count.max(1) {
            if i > 0 {
                tokio::time::sleep(MULTI_TAP_GAP).await;
            }
            self.interrupt.check()?;
            if let [(x, y)] = points[..] {
                self.report(TOUCHSCREEN_STATE_CONTACT, x, y).await?;
                on_contact();
                tokio::time::sleep(hold).await;
                self.release(x, y).await?;
            } else {
                self.contacts_report(&contacts(&points, true)).await?;
                on_contact();
                tokio::time::sleep(hold).await;
                let lifted = self.contacts_report(&contacts(&points, false)).await;
                self.last_release = Some(Instant::now());
                lifted?;
            }
        }
        Ok(())
    }

    /// Two fingers along `pinch` over `duration`, then lifted.
    ///
    /// Both go down in one report and rest for [`PINCH_REST`] before moving; the path eases in
    /// and out and ends with still reports, so the content neither jumps nor keeps zooming after
    /// the lift (the same reason as `Motion::Place`, PITFALLS #17). Both fingers lift even after a
    /// failed report. The technique (rest first, still frames at the end, always lift) follows
    /// iphone-cli's pinch, MIT; the code is ours (PITFALLS #76).
    pub async fn pinch(&mut self, display: &Display, pinch: &Pinch, duration: Duration) -> Result<()> {
        self.lift().await?;
        let report = |t: f64| pinch.at(t).map(|p| display.report_point(p));
        self.gap().await;
        self.interrupt.check()?;
        let mut last = report(0.0);
        self.contacts_report(&contacts(&last, true)).await?;
        let moved: Result<()> = async {
            tokio::time::sleep(PINCH_REST).await;
            let steps = (duration.as_millis() / DRAG_STEP.as_millis()).clamp(4, 240) as u32;
            let start = Instant::now();
            for i in 1..=steps {
                let t = f64::from(i) / f64::from(steps);
                last = report(t);
                self.contacts_report(&contacts(&last, true)).await?;
                if let Some(wait) = duration.mul_f64(t).checked_sub(start.elapsed()) {
                    tokio::time::sleep(wait).await;
                }
            }
            // Reports at exactly the same point don't count as samples (PITFALLS #17): wobble one
            // finger by a pixel so the device sees both at rest.
            for i in 0..STILL_SAMPLES {
                tokio::time::sleep(DRAG_STEP).await;
                let mut still = last;
                if i % 2 == 0 {
                    still[0].0 = still[0].0.saturating_add(STILL_WOBBLE);
                }
                self.contacts_report(&contacts(&still, true)).await?;
            }
            Ok(())
        }
        .await;
        let lifted = self.contacts_report(&contacts(&last, false)).await;
        self.last_release = Some(Instant::now());
        moved?;
        lifted
    }

    /// A system edge swipe from `from` to `to` (screen points) over `duration`, sent as
    /// `IndigoDigitizerEvent`s with `edge` set, so the device takes it for a swipe in from that
    /// edge (home, Control Center, Notification Center, back).
    ///
    /// Not yet checked on a device (PITFALLS #76): when the indigo connection or the first event
    /// fails, the same path goes as touchscreen reports instead, as `swipe` without an edge does,
    /// and the result says [`Via::Touchscreen`].
    pub async fn edge_drag(
        &mut self,
        display: &Display,
        from: (f64, f64),
        to: (f64, f64),
        duration: Duration,
        edge: Edge,
    ) -> Result<Via> {
        self.lift().await?;
        if let Err(e) = self.connect_indigo().await {
            tracing::warn!("edge swipe: no indigo connection ({e:#}); sending touchscreen reports");
            self.drag(display, from, to, duration, Motion::Flick).await?;
            return Ok(Via::Touchscreen);
        }
        // The panel's touchscreen space as 0..1 shares, the coordinates others used with this
        // event (PITFALLS #76). A foldable's panel is named by its display id.
        let share = |p: (f64, f64)| {
            let (x, y) = display.report_point(p);
            (f64::from(x) / 65535.0, f64::from(y) / 65535.0)
        };
        let target = match display.display_id {
            Some(id) if display.foldable && id >= 0 => DigitizerTarget::Display(id as u64),
            _ => DigitizerTarget::MainScreen,
        };
        let edge = edge.digitizer();
        self.gap().await;
        self.interrupt.check()?;
        let indigo = self.indigo.as_mut().expect("connected above");
        if let Err(e) = indigo.send_digitizer(share(from), None, DigitizerEventType::Start, edge, target).await {
            tracing::warn!("edge swipe: indigo digitizer event failed ({e:?}); sending touchscreen reports");
            self.indigo = None;
            self.drag(display, from, to, duration, Motion::Flick).await?;
            return Ok(Via::Touchscreen);
        }
        let steps = (duration.as_millis() / DRAG_STEP.as_millis()).clamp(4, 240) as u32;
        let start = Instant::now();
        let lerp = |t: f64| (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
        let mut last = from;
        let moved: Result<()> = async {
            for i in 1..=steps {
                let t = f64::from(i) / f64::from(steps);
                if let Some(wait) = duration.mul_f64(t).checked_sub(start.elapsed()) {
                    tokio::time::sleep(wait).await;
                }
                last = lerp(t);
                indigo
                    .send_digitizer(share(last), None, DigitizerEventType::Position, edge, target)
                    .await
                    .map_err(|e| anyhow!("edge swipe failed (connection error: {e:?})"))?;
            }
            Ok(())
        }
        .await;
        // Always end a gesture that began, also after a failed step.
        let ended = indigo
            .send_digitizer(share(last), None, DigitizerEventType::End, edge, target)
            .await
            .map_err(|e| anyhow!("edge swipe end failed (connection error: {e:?})"));
        self.last_release = Some(Instant::now());
        moved?;
        ended?;
        Ok(Via::Indigo)
    }

    async fn contacts_report(&mut self, contacts: &[TouchscreenContact]) -> Result<()> {
        let bytes = build_multitouch_report(contacts, None).map_err(|e| anyhow!("bad touch report: {e:?}"))?;
        let began = Instant::now();
        let r = self
            .hid
            .send_report(self.touchscreen, bytes)
            .await
            .map_err(|e| anyhow!("touch report failed (connection error: {e:?})"));
        let points: Vec<_> = contacts.iter().map(|c| (c.touching, c.x, c.y)).collect();
        crate::trace::line("hid", format_args!("multi {points:?} {}", began.elapsed().as_micros()));
        r
    }

    /// One finger from `from` to `to` over `duration`, then lifted.
    pub async fn drag(
        &mut self,
        display: &Display,
        from: (f64, f64),
        to: (f64, f64),
        duration: Duration,
        motion: Motion,
    ) -> Result<()> {
        self.lift().await?;
        let (from, to) = (display.report_point(from), display.report_point(to));
        self.gap().await;
        self.interrupt.check()?;
        let steps = (duration.as_millis() / DRAG_STEP.as_millis()).clamp(4, 240) as u32;
        let start = Instant::now();
        let mut last = from;
        let mut sent = false;
        let moved: Result<()> = async {
            for i in 0..=steps {
                let t = f64::from(i) / f64::from(steps);
                let eased = match motion {
                    Motion::Flick => t,
                    // Cubic ease-out: fast at first, almost still at the end.
                    Motion::Place => 1.0 - (1.0 - t).powi(3),
                };
                let lerp = |a: u16, b: u16| (f64::from(a) + (f64::from(b) - f64::from(a)) * eased).round() as u16;
                last = (lerp(from.0, to.0), lerp(from.1, to.1));
                self.report(TOUCHSCREEN_STATE_CONTACT, last.0, last.1).await?;
                sent = true;
                let due = duration.mul_f64(t);
                if let Some(wait) = due.checked_sub(start.elapsed()) {
                    tokio::time::sleep(wait).await;
                }
            }
            if motion == Motion::Place {
                // The last samples must say "not moving" or the list flings on release.
                for _ in 0..4 {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    self.report(TOUCHSCREEN_STATE_CONTACT, to.0, to.1).await?;
                }
            }
            Ok(())
        }
        .await;
        // Always lift a finger that went down, also after a failed sample.
        if sent {
            let lifted = self.release(last.0, last.1).await;
            moved?;
            lifted
        } else {
            moved
        }
    }

    /// Opens the `hid.indigo` connection (buttons, edge swipes) if it isn't open.
    async fn connect_indigo(&mut self) -> Result<()> {
        if self.indigo.is_some() {
            return Ok(());
        }
        let indigo = step(
            "HID button service connection",
            IndigoHidClient::connect_rsd(&mut self.adapter, &mut self.rsd),
        )
        .await?;
        self.indigo = Some(indigo);
        // Its devices come after those already asked for, so the touch connection's next
        // answer comes once they are made too.
        devices_ready(&mut self.hid).await;
        tokio::time::sleep(WARMUP).await;
        Ok(())
    }

    /// Presses and releases a hardware button.
    pub async fn button(&mut self, button: Button) -> Result<()> {
        self.interrupt.check()?;
        self.connect_indigo().await?;
        let indigo = self.indigo.as_mut().expect("connected above");
        let (page, usage, hold) = button.usage();
        indigo
            .send_button(page, usage, ButtonState::Down)
            .await
            .map_err(|e| anyhow!("button down failed (connection error: {e:?})"))?;
        tokio::time::sleep(hold).await;
        indigo
            .send_button(page, usage, ButtonState::Up)
            .await
            .map_err(|e| anyhow!("button up failed (connection error: {e:?})"))?;
        self.last_release = Some(Instant::now());
        self.settle = self.settle.max(BUTTON_SETTLE);
        Ok(())
    }

    async fn key_report(&mut self, down: &[u8]) -> Result<()> {
        let began = Instant::now();
        let r = match self.hardware.as_mut() {
            Some(k) => {
                let usages = down.iter().filter_map(|u| KeyboardUsage::new(u16::from(*u)).ok());
                self.hid
                    .set_main_keyboard_usages(k, usages)
                    .await
                    .map_err(|e| anyhow!("key report failed (connection error: {e})"))
            }
            None => self
                .hid
                .send_report(self.keyboard, keyboard::report(down.iter().copied()))
                .await
                .map_err(|e| anyhow!("key report failed (connection error: {e:?})")),
        };
        crate::trace::line("key", format_args!("{down:02x?} {}", began.elapsed().as_micros()));
        r
    }

    /// Presses and releases one key with its modifiers, the way a person types: modifiers down
    /// first, then the key, then the key up, then the modifiers. A modifier sent in the same
    /// report as its key was sometimes missed (old PITFALLS #18: cmd+v typed a Hangul letter).
    pub async fn press(&mut self, stroke: &Stroke) -> Result<()> {
        self.interrupt.check()?;
        self.release_keys().await?;
        let mods = stroke.modifiers.clone();
        if !mods.is_empty() {
            self.key_report(&mods).await?;
            tokio::time::sleep(KEY_STEP).await;
        }
        let mut all = mods.clone();
        all.push(stroke.usage);
        self.key_report(&all).await?;
        tokio::time::sleep(KEY_STEP).await;
        if !mods.is_empty() {
            self.key_report(&mods).await?;
            tokio::time::sleep(KEY_STEP).await;
        }
        self.key_report(&[]).await?;
        tokio::time::sleep(KEY_STEP).await;
        Ok(())
    }

    /// One step of a key a client holds (the viewer's keyboard): `down` adds it to the keys that
    /// are down, `!down` takes it away, and the report carries the whole set. A key that is
    /// already in that state sends nothing.
    pub async fn key(&mut self, usage: u8, down: bool) -> Result<()> {
        let changed = if down { self.keys_down.insert(usage) } else { self.keys_down.remove(&usage) };
        if !changed {
            return Ok(());
        }
        let set: Vec<u8> = self.keys_down.iter().copied().collect();
        self.key_report(&set).await
    }

    /// Keys a client holds down.
    pub fn keys_down(&self) -> Vec<u8> {
        self.keys_down.iter().copied().collect()
    }

    /// Releases every key a client holds, before keys of our own or when the client goes away.
    pub async fn release_keys(&mut self) -> Result<()> {
        if self.keys_down.is_empty() {
            return Ok(());
        }
        self.keys_down.clear();
        self.key_report(&[]).await
    }

    /// Attaches a keyboard the device takes for a hardware one, and sends keys to it from now on.
    ///
    /// The keyboard surface every connection has is a "software keyboard": the on-screen
    /// keyboard stays up and its layout is fixed, whatever the input source (PITFALLS #35). A
    /// keyboard made with `createService` (idevice's `mainKeyboard`) is a hardware one: the
    /// on-screen keyboard goes away, the keys follow the input source (Hangul composes with the
    /// Korean one, ctrl+space switches), and it lasts until it is removed or this connection
    /// closes (PITFALLS #36).
    pub async fn connect_keyboard(&mut self) -> Result<()> {
        if self.hardware.is_some() {
            return Ok(());
        }
        self.release_keys().await?;
        let k = self
            .hid
            .create_main_keyboard()
            .await
            .map_err(|e| anyhow!("could not attach the hardware keyboard ({e}); retry, or type without it"))?;
        self.hardware = Some(k);
        // Keys sent 250 ms after registering were lost, 800 ms worked (iphone-cli
        // `src/device/input.rs`, MIT, see THIRD_PARTY_NOTICES.md). A report with nothing down
        // first, as on a new connection: the first key after attaching on a fresh connection
        // lost its Shift once (PITFALLS #38).
        tokio::time::sleep(KEYBOARD_ATTACH / 2).await;
        self.key_report(&[]).await?;
        tokio::time::sleep(KEYBOARD_ATTACH / 2).await;
        Ok(())
    }

    /// Removes the hardware keyboard, if one is attached; the on-screen keyboard comes back.
    pub async fn disconnect_keyboard(&mut self) -> Result<()> {
        let Some(mut k) = self.hardware.take() else { return Ok(()) };
        self.keys_down.clear();
        if let Err(e) = self.hid.remove_main_keyboard(&mut k).await {
            if k.is_active() {
                self.hardware = Some(k);
            }
            bail!("could not remove the hardware keyboard ({e}); retry `keyboard disconnect`");
        }
        Ok(())
    }

    pub fn keyboard_connected(&self) -> bool {
        self.hardware.is_some()
    }

    /// Lifts a finger left down, lets the last release sink in, then closes the connections.
    pub async fn close(mut self) {
        if let Err(e) = self.lift().await {
            tracing::warn!("could not lift the finger before closing HID: {e:#}");
        }
        if let Err(e) = self.release_keys().await {
            tracing::warn!("could not release the keys before closing HID: {e:#}");
        }
        // The device removes it with the connection too; removing it first says so for sure.
        if let Err(e) = self.disconnect_keyboard().await {
            tracing::warn!("{e:#}");
        }
        if let Some(t) = self.last_release {
            let since = t.elapsed();
            if since < self.settle {
                tokio::time::sleep(self.settle - since).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surface(service_id: u64, product: &str) -> HidSurface {
        HidSurface { service_id, product: Some(product.into()), primary_usage: None, primary_usage_page: None }
    }

    #[test]
    fn touchscreens_are_named_by_their_display() {
        let list = [
            surface(257, "CoreDevice touchscreen(nil)"),
            surface(512, "CoreDevice keyboard"),
            surface(1281, "CoreDevice touchscreenGesture"),
        ];
        assert_eq!(touchscreens(&list), [(257, "nil".to_string())]);
    }

    #[test]
    fn fingers_sit_in_a_row_around_the_point() {
        let p = finger_points((200.0, 400.0), 3, (402.0, 874.0)).unwrap();
        assert_eq!(p, [(160.0, 400.0), (200.0, 400.0), (240.0, 400.0)]);
        assert_eq!(finger_points((200.0, 400.0), 1, (402.0, 874.0)).unwrap(), [(200.0, 400.0)]);
        assert!(finger_points((10.0, 400.0), 2, (402.0, 874.0)).is_err());
        assert!(finger_points((200.0, 400.0), 6, (402.0, 874.0)).is_err());
    }

    #[test]
    fn a_pinch_spreads_and_turns_around_its_center() {
        let p = Pinch::new((200.0, 400.0), 100.0, 200.0, 90.0, (402.0, 874.0)).unwrap();
        let [a, b] = p.at(0.0);
        assert_eq!((a, b), ((150.0, 400.0), (250.0, 400.0)));
        let [a, b] = p.at(1.0);
        // A quarter turn clockwise on screen (y down): the first finger ends above the center.
        assert!((a.0 - 200.0).abs() < 1e-9 && (a.1 - 300.0).abs() < 1e-9, "{a:?}");
        assert!((b.0 - 200.0).abs() < 1e-9 && (b.1 - 500.0).abs() < 1e-9, "{b:?}");
        // Halfway along the eased path is halfway in distance too.
        let [a, b] = p.at(0.5);
        assert!(((b.0 - a.0).hypot(b.1 - a.1) - 150.0).abs() < 1e-9);
    }

    #[test]
    fn a_pinch_that_leaves_the_screen_or_closes_up_is_refused() {
        let screen = (402.0, 874.0);
        assert!(Pinch::new((200.0, 400.0), 100.0, 500.0, 0.0, screen).is_err());
        // Turning a wide pinch upright leaves a short screen.
        assert!(Pinch::new((200.0, 100.0), 300.0, 300.0, 90.0, screen).is_err());
        assert!(Pinch::new((200.0, 400.0), 100.0, 10.0, 0.0, screen).is_err());
        assert!(Pinch::new((200.0, 400.0), 200.0, 50.0, 45.0, screen).is_ok());
    }

    #[test]
    fn edge_names() {
        assert_eq!(Edge::parse("Bottom").unwrap(), Edge::Bottom);
        assert!(Edge::parse("middle").is_err());
    }

    #[test]
    fn button_names() {
        assert_eq!(Button::parse("Home").unwrap(), Button::Home);
        assert_eq!(Button::parse("volume-up").unwrap(), Button::VolumeUp);
        assert_eq!(Button::parse("power").unwrap(), Button::Lock);
        assert!(Button::parse("menu").is_err());
    }
}

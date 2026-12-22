//! One device under control: the tunnel, the media session that keeps HID input alive (and
//! carries the live screen), and the HID connection. The CLI uses it for one command; the daemon
//! keeps it open.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use serde::Serialize;

use crate::{
    Session,
    apps::{AppDirectory, ProcName},
    ax::{AxClient, AxUnresponsive, BuildOptions, Dump, Geometry, Rect, Screen},
    display::Display,
    input::{self, Button, Edge, Input, Interrupt, MAX_HOLD, MAX_TAPS, Motion, Pinch, TAP_HOLD, TouchPhase, Via},
    keyboard::Stroke,
    media::{MediaMode, MediaSession, MediaStatus},
};

/// A media session that sent nothing for this long no longer keeps the HID gate open
/// (PITFALLS #7); it is restarted before the next input.
const MEDIA_STALE_MS: u64 = 2500;

/// What a gesture was sent with, for the caller's output.
#[derive(Debug, Clone, Serialize)]
pub struct Sent {
    /// The screen size the points were placed on.
    pub screen: (f64, f64),
    /// Milliseconds from the call until the last report was written.
    pub ms: u64,
}

pub struct Controller {
    pub session: Session,
    display: Option<Display>,
    media: Option<MediaSession>,
    input: Option<Input>,
    ax: Option<AxClient>,
    mode: MediaMode,
    /// The last reading, for `@eN` refs.
    pub last_screen: Option<Screen>,
    /// The display that reading was taken on: refs from it are refused once the screen turned or
    /// another panel is in use (PITFALLS #79).
    last_read_on: Option<Display>,
    /// Input went out since the last reading.
    input_since_read: bool,
    /// Executable path by pid, to name the processes `ui` shows.
    processes: HashMap<i64, String>,
    apps: AppDirectory,
    /// The app list was fetched again for a bundle it lacked; once per controller is enough.
    apps_refreshed: bool,
    /// A hardware keyboard should be attached: it is again whenever the HID connection is
    /// reopened, since the device removes it with the connection (PITFALLS #36).
    want_keyboard: bool,
    /// How `type` typed each script in an app (by pid), so later calls skip the probe.
    pub(crate) typing_ways: HashMap<(i64, crate::KeyboardLanguage), crate::typing::Way>,
    /// Where apps in compatibility mode were found drawn, so `ui` doesn't take a screenshot
    /// every time (PITFALLS #70).
    windows: HashMap<WindowKey, (Rect, Instant)>,
    /// Siri processes ended because they hid the screen (PITFALLS #71).
    siri_ended: crate::ax::Cooldown,
    /// Raised when the caller of the current command went away (see [`Interrupt`]).
    interrupt: Interrupt,
}

/// An app in compatibility mode on one screen: its pid, its own size and the screen's, in
/// hundredths of a point.
type WindowKey = (i64, (i64, i64), (i64, i64));

/// How long a found window is reused. It moves only when the person resizes it, but then taps
/// would miss until this runs out.
const WINDOW_REUSE: Duration = Duration::from_secs(30);

/// A pause after ending Siri before reading again, for the device to drop it (PITFALLS #71).
const SIRI_SETTLE: Duration = Duration::from_millis(300);

/// Longest wait for one accessibility reading.
const AX_TIMEOUT: Duration = Duration::from_secs(15);
/// The device's accessibility daemon, restarted when it stops answering (PITFALLS #25).
const AXAUDITD: &str = "/AccessibilityAudit.framework/Support/axauditd";
/// Restarted, it took a few seconds before a new connection was answered (PITFALLS #25).
const AXAUDITD_RESTART_TRIES: u32 = 4;

impl Controller {
    /// Wraps an open session. `mode` decides whether the media session also carries video.
    pub fn new(session: Session, mode: MediaMode) -> Self {
        Self {
            session,
            display: None,
            media: None,
            input: None,
            ax: None,
            mode,
            last_screen: None,
            last_read_on: None,
            input_since_read: true,
            interrupt: Interrupt::default(),
            processes: HashMap::new(),
            apps: AppDirectory::default(),
            apps_refreshed: false,
            want_keyboard: false,
            typing_ways: HashMap::new(),
            windows: HashMap::new(),
            siri_ended: Default::default(),
        }
    }

    /// The display in use, asked once and then reused (call [`Self::refresh_display`] or
    /// [`Self::set_display`] after a turn or a panel change).
    pub async fn display(&mut self) -> Result<Display> {
        if let Some(d) = &self.display {
            return Ok(d.clone());
        }
        let d = self.session.display().await?;
        self.display = Some(d.clone());
        Ok(d)
    }

    pub async fn refresh_display(&mut self) -> Result<Display> {
        let d = self.session.display().await?;
        self.set_display(d.clone()).await?;
        Ok(d)
    }

    /// Takes a display read elsewhere (the daemon polls it to follow the interface orientation,
    /// PITFALLS #27), so the next gesture is placed on the screen as it is turned now.
    ///
    /// A foldable that was folded or unfolded has another panel in use (PITFALLS #47): the HID
    /// connection is bound to the old panel's touchscreen and the video to its `displayId`, and
    /// neither follows by itself. The HID connection is closed (the next input opens one on the new
    /// panel) and a running media session is restarted on the new panel. Returns whether the
    /// panel changed; the daemon then attaches its frame stream to the new session.
    pub async fn set_display(&mut self, d: Display) -> Result<bool> {
        let changed = self.display.as_ref().is_some_and(|cur| !cur.same_panel(&d));
        self.display = Some(d);
        if changed {
            self.drop_input().await;
            if self.media.is_some() {
                self.restart_media().await?;
            }
        }
        Ok(changed)
    }

    /// Starts the media session if it isn't running or went quiet.
    pub async fn ensure_media(&mut self) -> Result<&mut MediaSession> {
        let stale = self
            .media
            .as_ref()
            .is_some_and(|m| m.idle_ms().is_none_or(|ms| ms > MEDIA_STALE_MS));
        if stale {
            tracing::debug!("media went quiet; restarting it and the HID connection");
            self.drop_input().await;
            if let Some(mut m) = self.media.take() {
                let _ = m.stop().await;
            }
        }
        if self.media.is_none() {
            let display = self.display().await?;
            let m = MediaSession::start(
                &self.session.udid,
                self.session.adapter(),
                self.session.rsd(),
                self.mode,
                display.display_id.unwrap_or(1),
            )
            .await?;
            self.media = Some(m);
        }
        Ok(self.media.as_mut().expect("started above"))
    }

    /// The [`Interrupt`] the following input checks: the daemon gives each command its client's.
    pub fn set_interrupt(&mut self, interrupt: Interrupt) {
        if let Some(i) = self.input.as_mut() {
            i.interrupt = interrupt.clone();
        }
        self.interrupt = interrupt;
    }

    async fn ensure_input(&mut self) -> Result<(&mut Input, Display)> {
        self.ensure_media().await?;
        let display = self.display().await?;
        if self.input.is_none() {
            let mut input = Input::open(self.session.adapter().clone(), self.session.rsd().clone(), display.clone()).await?;
            if self.want_keyboard {
                input.connect_keyboard().await?;
            }
            input.interrupt = self.interrupt.clone();
            self.input = Some(input);
        }
        Ok((self.input.as_mut().expect("opened above"), display))
    }

    async fn drop_input(&mut self) {
        if let Some(i) = self.input.take() {
            i.close().await;
        }
    }

    /// Taps `at`, held for [`TAP_HOLD`]. `on_contact` runs as the finger goes down: opening HID
    /// and the gap after the last touch can come first, together up to a second.
    pub async fn tap(&mut self, at: (f64, f64), on_contact: impl FnOnce()) -> Result<Sent> {
        let (_, display) = self.ensure_input().await?;
        let began = std::time::Instant::now();
        self.input_since_read = true;
        let input = self.input.as_mut().expect("opened above");
        input.tap(&display, at, TAP_HOLD, on_contact).await?;
        Ok(Sent { screen: display.size(), ms: began.elapsed().as_millis() as u64 })
    }

    /// Taps with `fingers` fingers in a row around `at` (see [`input::finger_points`]), held for
    /// `hold`, `count` times in quick succession (two is a double tap). `on_contact` gets the
    /// finger points each time they go down. Returns where the fingers went.
    pub async fn tap_with(
        &mut self,
        at: (f64, f64),
        fingers: usize,
        hold: Duration,
        count: u32,
        mut on_contact: impl FnMut(&[(f64, f64)]),
    ) -> Result<(Sent, Vec<(f64, f64)>)> {
        if hold > MAX_HOLD {
            bail!("a tap holds for at most {} ms", MAX_HOLD.as_millis());
        }
        if !(1..=MAX_TAPS).contains(&count) {
            bail!("a tap repeats 1 to {MAX_TAPS} times");
        }
        let screen = self.display().await?.size();
        let points = input::finger_points(at, fingers, screen)?;
        let (_, display) = self.ensure_input().await?;
        let began = std::time::Instant::now();
        self.input_since_read = true;
        let input = self.input.as_mut().expect("opened above");
        input.tap_fingers(&display, &points, hold, count, || on_contact(&points)).await?;
        Ok((Sent { screen: display.size(), ms: began.elapsed().as_millis() as u64 }, points))
    }

    /// Two fingers around `center`: `scale` times as far apart when they lift as when they went
    /// down (above 1 zooms in), the line between them turned by `turn` degrees clockwise, over
    /// `duration`. `distance` is how far apart they go down, in points; by default 100, or 200
    /// when pinching in. `on_start` gets the pinch before the fingers go down.
    pub async fn pinch(
        &mut self,
        center: (f64, f64),
        scale: f64,
        turn: f64,
        distance: Option<f64>,
        duration: Duration,
        on_start: impl FnOnce(&Pinch),
    ) -> Result<(Sent, Pinch)> {
        if !(0.1..=10.0).contains(&scale) {
            bail!("a pinch scales by 0.1 to 10");
        }
        if !(-360.0..=360.0).contains(&turn) {
            bail!("a pinch turns by -360 to 360 degrees");
        }
        if scale == 1.0 && turn == 0.0 {
            bail!("a pinch needs a scale other than 1 (--scale) or a turn (--rotate)");
        }
        if !(Duration::from_millis(100)..=Duration::from_secs(5)).contains(&duration) {
            bail!("a pinch takes 100 to 5000 ms");
        }
        let from = distance.unwrap_or(if scale < 1.0 { 200.0 } else { 100.0 });
        let screen = self.display().await?.size();
        let pinch = Pinch::new(center, from, from * scale, turn, screen)?;
        let (_, display) = self.ensure_input().await?;
        let began = std::time::Instant::now();
        self.input_since_read = true;
        on_start(&pinch);
        let input = self.input.as_mut().expect("opened above");
        input.pinch(&display, &pinch, duration).await?;
        Ok((Sent { screen: display.size(), ms: began.elapsed().as_millis() as u64 }, pinch))
    }

    /// A system edge swipe (see [`Input::edge_drag`]): says whether it went as an edge gesture or
    /// fell back to touchscreen reports.
    pub async fn edge_swipe(&mut self, from: (f64, f64), to: (f64, f64), duration: Duration, edge: Edge) -> Result<(Sent, Via)> {
        let (_, display) = self.ensure_input().await?;
        let began = std::time::Instant::now();
        self.input_since_read = true;
        let input = self.input.as_mut().expect("opened above");
        let via = input.edge_drag(&display, from, to, duration, edge).await?;
        Ok((Sent { screen: display.size(), ms: began.elapsed().as_millis() as u64 }, via))
    }

    pub async fn drag(&mut self, from: (f64, f64), to: (f64, f64), duration: Duration, motion: Motion) -> Result<Sent> {
        let (_, display) = self.ensure_input().await?;
        let began = std::time::Instant::now();
        self.input_since_read = true;
        let input = self.input.as_mut().expect("opened above");
        input.drag(&display, from, to, duration, motion).await?;
        Ok(Sent { screen: display.size(), ms: began.elapsed().as_millis() as u64 })
    }

    /// One step of a live touch (see [`Input::touch`]).
    pub async fn touch(&mut self, phase: TouchPhase, at: Option<(f64, f64)>) -> Result<Sent> {
        // Lifting a finger the HID connection no longer has (it was closed) needs no connection.
        if phase == TouchPhase::Up && !self.touching() {
            let screen = self.display().await?.size();
            return Ok(Sent { screen, ms: 0 });
        }
        let (_, display) = self.ensure_input().await?;
        let began = std::time::Instant::now();
        self.input_since_read = true;
        let input = self.input.as_mut().expect("opened above");
        input.touch(&display, phase, at).await?;
        Ok(Sent { screen: display.size(), ms: began.elapsed().as_millis() as u64 })
    }

    /// Whether a live touch has a finger down.
    pub fn touching(&self) -> bool {
        self.input.as_ref().is_some_and(Input::touching)
    }

    /// Presses `strokes` one after another (see [`Input::press`]).
    pub async fn press_keys(&mut self, strokes: &[Stroke]) -> Result<Sent> {
        let (_, display) = self.ensure_input().await?;
        let began = std::time::Instant::now();
        self.input_since_read = true;
        let input = self.input.as_mut().expect("opened above");
        for s in strokes {
            input.press(s).await?;
        }
        Ok(Sent { screen: display.size(), ms: began.elapsed().as_millis() as u64 })
    }

    /// One step of a key a client holds (see [`Input::key`]).
    pub async fn key(&mut self, usage: u8, down: bool) -> Result<()> {
        // Letting go of a key the HID connection no longer has needs no connection.
        if !down && !self.input.as_ref().is_some_and(|i| i.keys_down().contains(&usage)) {
            return Ok(());
        }
        self.ensure_input().await?;
        self.input_since_read = true;
        self.input.as_mut().expect("opened above").key(usage, down).await
    }

    /// Attaches (`true`) or removes the hardware keyboard (see [`Input::connect_keyboard`]).
    pub async fn set_keyboard(&mut self, connected: bool) -> Result<()> {
        self.want_keyboard = connected;
        // What the keyboard surface types follows the hardware keyboard's input source
        // (PITFALLS #35), which a hardware keyboard can change.
        self.typing_ways.clear();
        if !connected && self.input.is_none() {
            return Ok(());
        }
        self.ensure_input().await?;
        self.input_since_read = true;
        let input = self.input.as_mut().expect("opened above");
        if connected { input.connect_keyboard().await } else { input.disconnect_keyboard().await }
    }

    /// Attaches or removes the hardware keyboard for one command, leaving what the user asked
    /// for (`set_keyboard`) as it is.
    pub(crate) async fn attach_for_typing(&mut self, on: bool) -> Result<()> {
        if !on && self.input.is_none() {
            return Ok(());
        }
        self.ensure_input().await?;
        self.input_since_read = true;
        let input = self.input.as_mut().expect("opened above");
        if on { input.connect_keyboard().await } else { input.disconnect_keyboard().await }
    }

    /// Whether the hardware keyboard is meant to be attached, and whether it is now (the HID
    /// connection may be closed while idle; it is attached again with the next input).
    pub fn keyboard_state(&self) -> (bool, bool) {
        (self.want_keyboard, self.input.as_ref().is_some_and(Input::keyboard_connected))
    }

    /// Keys a client holds down.
    pub fn keys_down(&self) -> Vec<u8> {
        self.input.as_ref().map(Input::keys_down).unwrap_or_default()
    }

    /// Releases the keys a client holds, if any.
    pub async fn release_keys(&mut self) -> Result<()> {
        match self.input.as_mut() {
            Some(i) => i.release_keys().await,
            None => Ok(()),
        }
    }

    pub async fn button(&mut self, button: Button) -> Result<()> {
        self.ensure_input().await?;
        self.input_since_read = true;
        self.input.as_mut().expect("opened above").button(button).await
    }

    /// Reads the screen's accessibility tree. `full` waits for the second pass (identifiers).
    pub async fn ui(&mut self, opts: BuildOptions, full: bool) -> Result<Screen> {
        let changed = std::mem::take(&mut self.input_since_read);
        let mut dump = match self.read_ax(AX_TIMEOUT, full, changed).await {
            Err(e) if e.is::<AxUnresponsive>() => self.restart_axauditd(full).await?,
            r => r?,
        };
        let mut pids: Vec<i64> = dump.elements.keys().map(|k| k.pid).collect();
        self.learn_processes(&pids).await;
        // Folded, the device listed only Siri, empty, over the screen; ending it brought the
        // tree back with no visible change (PITFALLS #71). Once per call, and not the same pid
        // again within the cooldown.
        let mut ended_siri = None;
        if let Some(pid) = crate::ax::lone_empty_siri(&dump, |p| self.describe(p).bundle_id)
            && self.siri_ended.allows(pid, Instant::now())
        {
            self.siri_ended.record(pid, Instant::now());
            tracing::warn!("ui: only an empty Siri (pid {pid}) is listed over the screen; ending it and reading again");
            match self.session.kill(pid).await {
                Ok(()) => {
                    ended_siri = Some(pid);
                    tokio::time::sleep(SIRI_SETTLE).await;
                    dump = self.read_ax(AX_TIMEOUT, full, true).await?;
                    pids = dump.elements.keys().map(|k| k.pid).collect();
                    self.learn_processes(&pids).await;
                    tracing::warn!("ui: after ending Siri (pid {pid}), {} elements", dump.elements.len());
                }
                Err(e) => tracing::warn!("ui: could not end Siri (pid {pid}): {e:#}"),
            }
        }
        // Widget renderers come as applications of their own on the home and lock screens
        // (PITFALLS #60).
        let springboard_only = !dump.applications.is_empty()
            && dump.applications.iter().all(|k| crate::apps::is_system_ui(self.describe(k.pid).bundle_id.as_deref()));
        if !full && springboard_only {
            // SpringBoard's screens are told apart by identifiers, which only the second pass has
            // (PITFALLS #22).
            if let Some(d) = self.ax.as_mut().expect("opened above").complete().await {
                dump = d;
            }
        }
        let names: HashMap<i64, ProcName> = pids.iter().map(|&p| (p, self.describe(p))).collect();
        let display = self.display().await?;
        let system: HashSet<i64> = names
            .iter()
            .filter(|(_, n)| crate::apps::is_system_ui(n.bundle_id.as_deref()))
            .map(|(&pid, _)| pid)
            .collect();
        let windows = self.compat_windows(&dump, &display, &system).await;
        let geometry = Geometry {
            screen: display.size(),
            turn: display.touch_rotation,
            system_turn: display.system_frame_turn(),
            system,
            windows,
        };
        let screen = tokio::task::spawn_blocking(move || {
            let mut screen = Screen::build(&dump, opts, &geometry);
            screen.name_processes(|pid| names.get(&pid).cloned().unwrap_or_default());
            screen
        })
        .await?;
        let mut screen = screen;
        if let Some(pid) = ended_siri {
            let done = format!(
                "ended the empty Siri overlay (pid {pid}) that hid the screen from the accessibility service, and read again"
            );
            screen.note = Some(match screen.note.take() {
                Some(n) => format!("{done}; {n}"),
                None => done,
            });
        }
        self.last_screen = Some(screen.clone());
        self.last_read_on = Some(display);
        Ok(screen)
    }

    /// Why the refs of the last reading no longer fit the screen, if they don't: it turned, or a
    /// foldable switched panels, since that reading (PITFALLS #79). Compares with the display as
    /// last known; the daemon keeps that up to date.
    pub fn refs_outdated(&self) -> Option<&'static str> {
        let (read_on, now) = (self.last_read_on.as_ref()?, self.display.as_ref()?);
        now.moved_from(read_on)
    }

    /// Where each app in compatibility mode is drawn: on a foldable's inner panel, an app made for
    /// a smaller iPhone has an application frame of its own size, and the window it is scaled into
    /// is found in a screenshot (PITFALLS #70). An app whose window isn't found is left out, and its
    /// frames stay its own points.
    async fn compat_windows(&mut self, dump: &Dump, display: &Display, system: &HashSet<i64>) -> HashMap<i64, Rect> {
        let screen = display.size();
        let near = |a: f64, b: f64| (a - b).abs() < 1.0;
        // Only seen on a foldable; an iPad's windows in Split View or Stage Manager have frames of
        // their own size too, but in screen points as far as is known.
        let compat: Vec<(i64, (f64, f64))> = if display.foldable {
            Screen::app_frames(dump)
                .into_iter()
                .filter(|(pid, f)| !system.contains(pid) && !(near(f.w, screen.0) && near(f.h, screen.1)))
                .filter(|(_, f)| f.w > 0.0 && f.h > 0.0)
                .map(|(pid, f)| (pid, (f.w, f.h)))
                .collect()
        } else {
            Vec::new()
        };
        let hundredths = |(a, b): (f64, f64)| ((a * 100.0).round() as i64, (b * 100.0).round() as i64);
        let mut out = HashMap::new();
        let mut image: Option<(usize, usize, Vec<u8>)> = None;
        self.windows.retain(|_, (_, at)| at.elapsed() < WINDOW_REUSE);
        for (pid, app) in compat {
            let key = (pid, hundredths(app), hundredths(screen));
            if let Some((w, _)) = self.windows.get(&key) {
                out.insert(pid, *w);
                continue;
            }
            if image.is_none() {
                let shot = async {
                    let shot = self.session.screenshot(display.capture_id(), true).await?;
                    tokio::task::spawn_blocking(move || crate::screenshot::rgb8(&shot.png)).await?
                };
                match shot.await {
                    Ok(i) => image = Some(i),
                    Err(e) => {
                        tracing::warn!("ui: no screenshot to find an app's window: {e:#}");
                        break;
                    }
                }
            }
            let (w, h, rgb) = image.as_ref().expect("taken above");
            match crate::ax::find_window(&crate::ax::Image { width: *w, height: *h, rgb }, screen, app) {
                Some(found) => {
                    self.windows.insert(key, (found, Instant::now()));
                    out.insert(pid, found);
                }
                None => tracing::warn!("ui: the window of an app of {app:?} points was not found on the screenshot"),
            }
        }
        out
    }

    async fn read_ax(&mut self, timeout: Duration, full: bool, changed: bool) -> Result<std::sync::Arc<Dump>> {
        if self.ax.is_none() {
            self.ax = Some(AxClient::open(self.session.adapter(), self.session.rsd()).await?);
        }
        let read = self.ax.as_mut().expect("opened above").read(timeout, full, changed).await;
        if read.is_err() {
            // A closed or stuck subscription is reopened on the next call.
            self.ax = None;
        }
        read
    }

    /// The accessibility daemon took connections and answered none, also on a fresh tunnel, until
    /// it was killed; launchd starts it again on the next connection (PITFALLS #25).
    async fn restart_axauditd(&mut self, full: bool) -> Result<std::sync::Arc<Dump>> {
        let unresponsive = || anyhow::Error::new(AxUnresponsive);
        let pid = self
            .session
            .processes()
            .await?
            .into_iter()
            .find(|(_, exe)| exe.ends_with(AXAUDITD))
            .map(|(pid, _)| pid)
            .ok_or_else(unresponsive)?;
        tracing::warn!("accessibility: axauditd (pid {pid}) does not answer; restarting it");
        self.session.kill(pid).await?;
        let mut last = unresponsive();
        for _ in 0..AXAUDITD_RESTART_TRIES {
            match self.read_ax(AX_TIMEOUT, full, false).await {
                Err(e) if e.is::<AxUnresponsive>() => last = e,
                r => return r,
            }
        }
        Err(last.context("axauditd was restarted and still answers nothing; restart the device and retry"))
    }

    /// Drops the accessibility subscription: switching VoiceOver silences it for good while its
    /// connection stays open (PITFALLS #25).
    pub fn forget_accessibility(&mut self) {
        self.ax = None;
    }

    fn describe(&self, pid: i64) -> ProcName {
        self.processes.get(&pid).map(|exe| self.apps.describe(exe)).unwrap_or_default()
    }

    /// Fetches the process list when a pid is new, and the app list when a bundle is. Failures
    /// only leave names out.
    async fn learn_processes(&mut self, pids: &[i64]) {
        if pids.iter().all(|p| self.processes.contains_key(p)) {
            return;
        }
        match self.session.processes().await {
            Ok(list) => self.processes = list.into_iter().collect(),
            Err(e) => {
                tracing::debug!("process list: {e:#}");
                return;
            }
        }
        let unknown = pids
            .iter()
            .filter_map(|p| self.processes.get(p))
            .any(|exe| !self.apps.knows(exe));
        if self.apps.is_empty() || (unknown && !self.apps_refreshed) {
            self.apps_refreshed |= !self.apps.is_empty();
            match self.session.installed_apps().await {
                Ok(list) => self.apps = AppDirectory::new(list),
                Err(e) => tracing::debug!("app list: {e:#}"),
            }
        }
    }

    /// Launches an app by bundle id. Returns its pid.
    pub async fn launch(&mut self, bundle_id: &str, relaunch: bool) -> Result<u64> {
        self.input_since_read = true;
        self.session.launch(bundle_id, relaunch).await
    }

    pub fn media(&self) -> Option<&MediaSession> {
        self.media.as_ref()
    }

    pub fn media_mut(&mut self) -> Option<&mut MediaSession> {
        self.media.as_mut()
    }

    pub fn mode(&self) -> MediaMode {
        self.mode
    }

    /// Switches between input-only and video. A running media session (and the HID connection,
    /// which needs one) is stopped; the next input or `ensure_media` starts the new kind.
    pub async fn set_mode(&mut self, mode: MediaMode) -> Result<()> {
        if self.mode == mode {
            return Ok(());
        }
        self.mode = mode;
        self.drop_input().await;
        match self.media.take() {
            Some(mut m) => m.stop().await,
            None => Ok(()),
        }
    }

    /// Stops and restarts the media session (and HID). The device then sends a fresh keyframe.
    pub async fn restart_media(&mut self) -> Result<&mut MediaSession> {
        self.drop_input().await;
        if let Some(mut m) = self.media.take() {
            let _ = m.stop().await;
        }
        self.ensure_media().await
    }

    pub async fn media_status(&mut self) -> Result<Option<MediaStatus>> {
        match self.media.as_mut() {
            Some(m) => Ok(Some(m.status().await?)),
            None => Ok(None),
        }
    }

    /// Closes the HID connection and stops our streams (only ours).
    pub async fn close(&mut self) -> Result<()> {
        self.drop_input().await;
        match self.media.take() {
            Some(mut m) => m.stop().await,
            None => Ok(()),
        }
    }
}

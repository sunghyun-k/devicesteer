//! The per-device daemon: owns the tunnel, the media session, HID and the accessibility
//! subscription for one device, and serves the CLI and the viewer over a local socket.
//!
//! Requests are JSON `{"id", "cmd", "args", "source"}`; answers `{"id", "ok", "result"|"error"}`.
//! An agent's request may name its session (`"session": "<id>"`, see `control`). A client that
//! sends `subscribe` also gets events: `control` (the agent session and who drives), `input`
//! (every gesture with its points and label, so the viewer can draw it), `config` (decoder setup),
//! `orientation` (the screen turned), `recording` (a recording started or stopped, from any
//! client), `settings` and video frames.

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use devicesteer_core::{
    Button, Clipboard, Controller, Edge, Interrupt, Pinch, TypeMethod, Via, DeviceSettings, Display, DisplayPoller, Frame, FrameStream,
    KeepAwake, LockProbe, LockState, MediaMode, Motion, RecordSummary, Recorder, Resampler, Session, Setting, TAP_HOLD, Toggle,
    TouchPhase, Transport,
    ax::{AxTimedOut, BuildOptions, Screen, Signature},
    keyboard,
    rotate::{self, Turn},
    syslog::{AppBundle, Filter, Level, LogStream},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};

use crate::{
    control::{ControlAction, ControlState, Source},
    logs::{self, Capture},
    transport, viewer,
    wire::{self, Message},
};

/// Exit after this long with no client and no recording.
const IDLE_EXIT: Duration = Duration::from_secs(600);
/// Stop the media session (and the device's screen-sharing indicator) after this long without
/// input, viewer or recording.
const MEDIA_IDLE: Duration = Duration::from_secs(30);
/// A video that sent nothing for this long is restarted while someone watches.
const VIDEO_STALE_MS: u64 = 3000;
/// How long a late viewer waits for a keyframe it asked for before the stream is restarted.
const KEYFRAME_WAIT: Duration = Duration::from_millis(800);
/// A live touch whose client sent nothing for this long is lifted, so a client that hangs or
/// loses an `up` doesn't leave a finger on the screen. A client holding still (a long press)
/// repeats its last `move` to keep it down.
const TOUCH_TIMEOUT: Duration = Duration::from_secs(2);
/// A live touch's path is written to the device on this tick, from where the pointer was a
/// little earlier (PITFALLS #18). Twice the phone's 60 Hz display, so each display frame gets a
/// new point.
const TOUCH_TICK: Duration = Duration::from_micros(8333);
/// The least the reports play behind the client's pointer (ms), so a point to interpolate
/// towards has arrived: the viewer's moves come ~10 to 17 ms apart. The resampler raises it for
/// clients that send less often.
const TOUCH_MIN_DELAY_MS: f64 = 20.0;
/// How often the display is asked for while the device session is open: the interface orientation
/// is only known by asking (PITFALLS #27). A call on the kept connection takes ~10 ms.
const DISPLAY_POLL: Duration = Duration::from_millis(500);
/// Polled this often for a while after input: a home press or a launch turns the screen ~1.4 s
/// later, and at 0.5 s the viewer showed the turned picture sideways for up to 0.4 s (PITFALLS #27).
const DISPLAY_POLL_AFTER_INPUT: Duration = Duration::from_millis(100);
const FAST_POLL_FOR: Duration = Duration::from_secs(3);
/// How long agent requests wait for a human's touch to end before input is refused.
const AGENT_WAITS_FOR_TOUCH: Duration = Duration::from_secs(3);
/// How long `rotate` waits for the screen to follow the turn.
const ROTATE_SETTLE: Duration = Duration::from_millis(1500);
/// The longest `label` an input takes: it is shown next to the touch in the viewer, so it is a
/// few words, not a sentence.
const MAX_LABEL: usize = 60;

/// Held keys are released after this long without a key step from their client. A held key's
/// keydown repeats about every 30 to 80 ms in a browser, and the viewer sends those on; a key
/// left down on the device repeats its character.
const KEYS_TIMEOUT: Duration = Duration::from_secs(2);
/// The same with only modifiers down: those don't repeat, and a person may hold one a while.
const MODIFIERS_TIMEOUT: Duration = Duration::from_secs(30);
/// How often a Wi-Fi tunnel checks whether the device is on USB too, to move to it.
const USB_CHECK: Duration = Duration::from_secs(5);
/// While video is wanted and the tunnel couldn't be reopened, how long until it is tried again.
const REOPEN_EVERY: Duration = Duration::from_secs(5);
/// Commands that put input on the device.
const INPUT_COMMANDS: &[&str] = &["tap", "swipe", "pinch", "button", "launch", "touch", "settings_set", "key", "type", "paste", "clipboard_set", "keyboard", "keyboard_connect", "keyboard_disconnect", "rotate", "app_terminate", "app_install", "app_uninstall", "app_files_push"];
/// How long a reading of the VoiceOver switch is trusted before an input reads it again.
const VOICEOVER_CHECK: Duration = Duration::from_secs(5);
/// How often the lock state is asked for while the device session is open (PITFALLS #78).
const LOCK_POLL: Duration = Duration::from_secs(2);
/// A lock state older than this is not reported: the owner may have locked or unlocked since.
const LOCK_FRESH: Duration = Duration::from_secs(5);
/// While keep-awake runs, the device gets a pulse when nothing reached it for this long. The
/// shortest auto-lock iOS offers is 30 s (PITFALLS #77).
const KEEP_AWAKE_EVERY: Duration = Duration::from_secs(15);
/// After an input with `settle`, how long the screen may take to start changing: a picker another
/// part of an app put up came 1.5 s after the tap (iphone-cli `src/actions.rs`, `CHANGE_WAIT`,
/// MIT, see THIRD_PARTY_NOTICES.md; PITFALLS #80).
const SETTLE_CHANGE_WAIT: Duration = Duration::from_millis(2500);
/// And how long after the input a changed screen may take to hold still (the same source,
/// `SETTLE_WAIT`).
const SETTLE_WAIT: Duration = Duration::from_secs(5);
/// Inputs that take `settle`.
const SETTLE_COMMANDS: &[&str] = &["tap", "swipe", "pinch", "button", "key", "launch", "rotate"];
/// `wait`'s default and longest time.
const WAIT_DEFAULT: Duration = Duration::from_secs(10);
/// Input that only does something on a lit screen: an agent's is refused while it is off.
const SCREEN_INPUT: &[&str] = &["tap", "swipe", "pinch", "touch", "key", "type", "paste"];

/// Why, and what to do. Not "locked": a device without a passcode sleeps too, and `locked` is
/// often unknown (PITFALLS #78).
const SCREEN_OFF: &str = "the device's screen is off (it went to sleep, as it does on its own seconds after the lock screen shows): \
     input does nothing there, screenshots are black, and `ui` shows the app under the lock screen. Don't wake or unlock \
     it yourself: hand off with `devicesteer session handoff --reason \"wake and unlock the device\"`";

/// How many swipes `scroll --until` makes by default, and at most.
const SCROLL_PASSES: u32 = 8;
const SCROLL_PASSES_MAX: u32 = 30;
const WAIT_MAX: Duration = Duration::from_secs(120);
/// Added to the result of input sent while VoiceOver is on.
const VOICEOVER_WARNING: &str = "VoiceOver is on: a tap selects an element and a double tap activates it, so \
    taps and swipes don't do what they would. Turn it off with `settings set voiceover off`";

/// What the display poll also looks after: the lock state and keep-awake (see
/// [`Daemon::watch_display`]).
struct Watch {
    lock: LockProbe,
    awake: KeepAwake,
    lock_asked: Option<Instant>,
    /// When keep-awake last pulsed, or last tried to.
    pulsed: Option<Instant>,
}

struct Recording {
    path: PathBuf,
    stop: oneshot::Sender<()>,
    done: oneshot::Receiver<Result<RecordSummary>>,
    started: Instant,
}

/// A live touch with its finger down.
struct Touch {
    /// The client connection that drives it.
    conn: u64,
    source: Source,
    at: (f64, f64),
    /// When that client last sent a step.
    last: Instant,
    /// The pointer's path, played to the device on [`TOUCH_TICK`].
    path: Resampler,
}

/// What [`Daemon::settle`] saw.
struct Settled {
    /// The last reading, as `ui` prints it.
    reading: Value,
    /// Whether the screen changed from the reading before (`None`: there was none to compare).
    changed: Option<bool>,
    /// Two readings in a row agreed.
    settled: bool,
    readings: u32,
}

impl Settled {
    fn summary(&self, since: Instant) -> Value {
        json!({
            "changed": self.changed,
            "settled": self.settled,
            "readings": self.readings,
            "ms": since.elapsed().as_millis() as u64,
        })
    }
}

/// A task that ends when this is dropped.
struct TaskGuard(tokio::task::JoinHandle<()>);

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default)]
struct Device {
    controller: Option<Controller>,
    /// The client's [`Interrupt`] while one of its commands runs through `device_op`.
    interrupt: Interrupt,
    /// Polls the controller's display while it is open.
    display_watch: Option<TaskGuard>,
    /// Set by the display poll when the controller's tunnel closed (PITFALLS #66); housekeeping
    /// then drops it. One per controller, so a late poll can't drop the next one.
    tunnel_lost: Arc<AtomicBool>,
    /// Video is wanted but the tunnel couldn't be reopened: when to try again.
    reopen_at: Option<Instant>,
    /// The frame stream of the current media session, by that session's id.
    frames: Option<(String, FrameStream, tokio::task::JoinHandle<()>)>,
    recording: Option<Recording>,
    last_input: Option<Instant>,
    touch: Option<Touch>,
    /// The location this daemon simulated (the device has no way to read it back).
    location: Option<(f64, f64)>,
    /// The VoiceOver switch as last read, and when.
    voiceover: Option<(bool, Instant)>,
    /// Keys a client holds down (the viewer's keyboard).
    keys: Option<HeldKeys>,
    /// The client whose hardware keyboard is attached only while it stays connected
    /// (`keyboard_connect` with `while_connected`: the viewer's "Type from Mac Keyboard"), and
    /// whether it is the human or an agent.
    keyboard_holder: Option<(u64, Source)>,
    /// The clipboard's contents from before a paste the device asked to allow, until
    /// `paste --restore`. Never sent to a client.
    clipboard: Option<Clipboard>,
    /// Quarter turns clockwise `rotate` made since the daemon started (or the last `rotate
    /// restore`): what `rotate restore` undoes. The device has no way to say how it was before.
    turns: i32,
    /// The running (or ended, not yet stopped) `syslog` capture.
    log: Option<Capture>,
}

/// Keys a client holds down on the device.
struct HeldKeys {
    conn: u64,
    source: Source,
    /// When that client last sent a key step (a held key repeats its keydown).
    last: Instant,
    /// Only modifiers are down.
    modifiers_only: bool,
}

impl HeldKeys {
    fn stale(&self) -> bool {
        self.last.elapsed() > if self.modifiers_only { MODIFIERS_TIMEOUT } else { KEYS_TIMEOUT }
    }
}

pub struct Daemon {
    udid: String,
    device: Mutex<Device>,
    control: StdMutex<ControlState>,
    /// Events and frames for subscribed clients.
    events: broadcast::Sender<Arc<Message>>,
    /// Frames for the recorder, across media restarts.
    frames: broadcast::Sender<Frame>,
    /// The last `config` event, for clients that subscribe later.
    config: StdMutex<Option<Value>>,
    /// The display as last read: its rotation turns the video and the touch points.
    display: StdMutex<Option<Display>>,
    /// Until when the display is polled fast, after input.
    fast_poll_until: StdMutex<Instant>,
    /// The running recording's path and start, for clients that subscribe while it runs.
    recording: StdMutex<Option<(PathBuf, Instant)>>,
    frame_subscribers: AtomicUsize,
    clients: AtomicUsize,
    last_client: StdMutex<Instant>,
    next_conn: AtomicU64,
    /// The daemon's clock for touch paths (ms since this instant).
    epoch: Instant,
    /// A live touch may be down: the touch tick has work.
    touch_live: AtomicBool,
    /// The session (id and owner) the viewer was last told about (see `viewer`).
    announced: StdMutex<Option<(String, Value)>>,
    /// Session messages for the viewer, sent in order by one task.
    to_viewer: mpsc::UnboundedSender<ViewerNote>,
    /// The lock state as last read, and when (PITFALLS #78).
    lock: StdMutex<Option<(LockState, Instant)>>,
    /// Whether the screen was lit at the display poll's last reading, and when (PITFALLS #84).
    lit: StdMutex<Option<(bool, Instant)>>,
    /// When input last went to the device, from any client: keep-awake leaves the device alone
    /// for [`KEEP_AWAKE_EVERY`] after it.
    last_input: StdMutex<Instant>,
    /// What keep-awake is doing, for `session status`.
    keep_awake: StdMutex<Option<&'static str>>,
}

/// One message for the viewer: the session (null: none), and for a start, where to say what
/// became of the viewer.
type ViewerNote = (Option<Value>, Option<oneshot::Sender<viewer::Outcome>>);

#[derive(Deserialize, Clone)]
struct Request {
    #[serde(default)]
    id: Value,
    cmd: String,
    #[serde(default)]
    args: Value,
    #[serde(default)]
    source: Source,
    /// The agent session it belongs to (`session start`), if any.
    #[serde(default)]
    session: Option<String>,
    /// The client connection it came on (set by the daemon, not the client).
    #[serde(skip)]
    conn: u64,
    /// Raised when that connection closes, also while this request runs (set by the daemon).
    #[serde(skip)]
    left: Interrupt,
}

/// Errors that mean the tunnel is gone: the cached session is dropped and the next request
/// reconnects (lib.rs `step` puts these words in connection failures).
fn is_connection_error(e: &anyhow::Error) -> bool {
    let t = format!("{e:#}");
    t.contains("connection") || t.contains("tunnel")
}

/// Errors that say the tunnel itself closed (its userspace TCP stack stopped, PITFALLS #66):
/// nothing goes through it any more, so even a background poll drops it. Narrower than
/// [`is_connection_error`], which also covers a stall that a busy device recovers from.
fn is_closed_tunnel(e: &anyhow::Error) -> bool {
    let t = format!("{e:#}");
    t.contains("adapter closed") || t.contains("tunnel closed")
}

/// Commands run again, once, on a new tunnel when the cached one failed (PITFALLS #66): reads, and
/// changes that come out the same when made twice. Not gestures, keys or typing: part of one may
/// have reached the device before the failure, and doing it again would do that part twice.
fn retried_on_new_tunnel(cmd: &str, args: &Value) -> bool {
    match cmd {
        "ui" | "settings" | "settings_set" | "display" | "status" | "clipboard_get" | "clipboard_set" | "keyboard_status"
        | "keyboard_connect" | "keyboard_disconnect" => true,
        // Bringing an app to the front twice is harmless; relaunching it twice is not.
        "launch" => !args.get("relaunch").and_then(Value::as_bool).unwrap_or(false),
        _ => false,
    }
}

fn point(v: &Value) -> Result<(f64, f64)> {
    match v.as_array().map(Vec::as_slice) {
        Some([x, y]) => Ok((x.as_f64().context("x is not a number")?, y.as_f64().context("y is not a number")?)),
        _ => bail!("a point is [x, y] in screen points"),
    }
}

/// How the screen is turned, for events: `rotation` (from the panel's native orientation: the
/// video picture and the touch reports are in that), `orientation` and `screen`, the size in
/// points as the user sees it, which input points and `ui` frames use.
fn orientation_json(d: &Display) -> Value {
    let (w, h) = d.size();
    json!({ "rotation": d.rotation, "orientation": d.orientation(), "screen": [w, h] })
}

/// The `keyboard` event: whether our hardware keyboard is attached (the on-screen keyboard is
/// then hidden), and whether it is meant to be (it is attached again with the next input after
/// the HID connection closed while idle).
fn keyboard_event(c: &Controller) -> Value {
    let (wanted, attached) = c.keyboard_state();
    json!({ "event": "keyboard", "hardware": wanted, "attached": attached })
}

/// An input's optional `label`: a few words saying what it does, shown next to it in the viewer.
/// The swipe `scroll` makes to bring content in `direction` into view: the finger moves the other
/// way, through `at` (default: the middle of the screen), over 40% of the screen's height (60% of
/// its width sideways). Both ends stay 10% inside the screen, off the edges where a swipe starts
/// a system gesture (home, Control Center, back) instead of scrolling.
fn scroll_swipe(direction: &str, (w, h): (f64, f64), at: Option<(f64, f64)>) -> Result<((f64, f64), (f64, f64))> {
    let (cx, cy) = at.unwrap_or((w / 2.0, h / 2.0));
    let (dx, dy) = match direction {
        "down" => (0.0, -0.2 * h),
        "up" => (0.0, 0.2 * h),
        "right" => (-0.3 * w, 0.0),
        "left" => (0.3 * w, 0.0),
        _ => bail!("scroll's direction is up, down, left or right (where the content you want is)"),
    };
    let clamp = |v: f64, size: f64| v.clamp(0.1 * size, 0.9 * size);
    let from = (clamp(cx - dx, w), clamp(cy - dy, h));
    let to = (clamp(cx + dx, w), clamp(cy + dy, h));
    if (from.0 - to.0).abs() + (from.1 - to.1).abs() < 40.0 {
        bail!("the scroll point is too close to the screen's edge to swipe from; give --at a point nearer the middle");
    }
    Ok((from, to))
}

fn label(a: &Value) -> Result<Option<String>> {
    let Some(l) = a.get("label").filter(|v| !v.is_null()) else { return Ok(None) };
    let l = l.as_str().context("label is a string")?.split_whitespace().collect::<Vec<_>>().join(" ");
    if l.chars().count() > MAX_LABEL {
        bail!("the label is longer than {MAX_LABEL} characters; say what the input does in 3 to 6 words");
    }
    Ok(Some(l).filter(|l| !l.is_empty()))
}

impl Daemon {
    fn new(udid: String) -> Arc<Self> {
        let (events, _) = broadcast::channel(1024);
        let (frames, _) = broadcast::channel(512);
        let (to_viewer, mut notes) = mpsc::unbounded_channel::<ViewerNote>();
        let for_viewer = udid.clone();
        tokio::spawn(async move {
            while let Some((session, started)) = notes.recv().await {
                match (started, session) {
                    (Some(reply), Some(s)) => {
                        let _ = reply.send(viewer::session_started(&for_viewer, s).await);
                    }
                    (_, session) => viewer::tell(&for_viewer, session).await,
                }
            }
        });
        Arc::new(Self {
            udid,
            device: Mutex::new(Device::default()),
            control: StdMutex::new(ControlState::default()),
            events,
            frames,
            config: StdMutex::new(None),
            display: StdMutex::new(None),
            recording: StdMutex::new(None),
            fast_poll_until: StdMutex::new(Instant::now()),
            frame_subscribers: AtomicUsize::new(0),
            clients: AtomicUsize::new(0),
            last_client: StdMutex::new(Instant::now()),
            next_conn: AtomicU64::new(1),
            epoch: Instant::now(),
            touch_live: AtomicBool::new(false),
            announced: StdMutex::new(None),
            to_viewer,
            lock: StdMutex::new(None),
            lit: StdMutex::new(None),
            last_input: StdMutex::new(Instant::now()),
            keep_awake: StdMutex::new(None),
        })
    }

    fn emit(&self, v: Value) {
        let _ = self.events.send(Arc::new(Message::Json(v)));
    }

    /// The `recording` event for the recording running now, if any.
    fn recording_event(&self) -> Option<Value> {
        let r = self.recording.lock().unwrap();
        let (path, started) = r.as_ref()?;
        Some(json!({ "event": "recording", "recording": true, "path": path, "seconds": started.elapsed().as_secs_f64() }))
    }

    fn emit_control(&self) {
        let ev = self.control.lock().unwrap().event();
        self.tell_viewer(&ev);
        self.emit(ev);
    }

    /// Tells the viewer when the session started, changed owner or ended (not on every command:
    /// the event's idle times change all the time). Returns where the outcome of a start comes.
    fn tell_viewer(&self, ev: &Value) -> Option<oneshot::Receiver<viewer::Outcome>> {
        let session = ev.get("session").filter(|s| !s.is_null() && s["owner"] != "finished").cloned();
        let now = session.as_ref().map(|s| (s["id"].as_str().unwrap_or_default().to_string(), s["owner"].clone()));
        let mut announced = self.announced.lock().unwrap();
        if *announced == now {
            return None;
        }
        let started = now.as_ref().is_some_and(|(id, _)| announced.as_ref().is_none_or(|(was, _)| was != id));
        *announced = now;
        let (tx, rx) = oneshot::channel();
        let _ = self.to_viewer.send((session, started.then_some(tx)));
        started.then_some(rx)
    }

    fn want_video(&self, dev: &Device) -> bool {
        self.frame_subscribers.load(Ordering::Relaxed) > 0 || dev.recording.is_some()
    }

    async fn controller<'a>(self: &Arc<Self>, dev: &'a mut Device) -> Result<&'a mut Controller> {
        if dev.controller.is_none() {
            let session = Session::open(Some(&self.udid)).await?;
            let mode = if self.want_video(dev) { MediaMode::Video } else { MediaMode::InputOnly };
            let mut poller = DisplayPoller::new(session.adapter().clone(), session.rsd().clone());
            // Whether the screen is lit is known before the first command on the tunnel runs, not
            // half a second later from the poll: that command may be input on a dark screen.
            if let Ok((_, lit)) = poller.ask_lit().await {
                self.lit_seen(lit);
            }
            let watch = Watch {
                lock: LockProbe::new(session.adapter().clone(), session.rsd().clone()),
                awake: KeepAwake::new(session.adapter().clone(), session.rsd().clone()),
                lock_asked: None,
                pulsed: None,
            };
            dev.tunnel_lost = Arc::new(AtomicBool::new(false));
            let lost = dev.tunnel_lost.clone();
            dev.display_watch = Some(TaskGuard(tokio::task::spawn_local(self.clone().watch_display(poller, watch, lost))));
            dev.reopen_at = None;
            dev.controller = Some(Controller::new(session, mode));
        }
        let c = dev.controller.as_mut().expect("opened above");
        c.set_interrupt(dev.interrupt.clone());
        Ok(c)
    }

    /// Follows the interface orientation while the device session is open, also between the CLI's
    /// commands (each its own connection: a `tap` right after `button home` would otherwise be
    /// placed on the screen as it was before the home screen came up). The video and the touch
    /// reports are in the panel's orientation and the device doesn't announce a turn (PITFALLS
    /// #27), so the display is asked for again and again, on a connection of its own and without
    /// the device lock: a live touch or a reading isn't held up by it.
    ///
    /// It is also the first to see the tunnel close (Wi-Fi gone, the cable pulled): it says so in
    /// `lost` and stops, and housekeeping drops the tunnel, so the next command doesn't fail on it
    /// first. It can't drop the tunnel itself: dropping it aborts this task.
    ///
    /// On the same tunnel and without the device lock it follows the lock state and, while the
    /// session asks for it, keeps the device awake ([`Self::keep_awake_tick`]).
    async fn watch_display(self: Arc<Self>, mut poller: DisplayPoller, mut watch: Watch, lost: Arc<AtomicBool>) {
        loop {
            let fast = Instant::now() < *self.fast_poll_until.lock().unwrap();
            tokio::time::sleep(if fast { DISPLAY_POLL_AFTER_INPUT } else { DISPLAY_POLL }).await;
            if watch.lock_asked.is_none_or(|at| at.elapsed() >= LOCK_POLL) {
                watch.lock_asked = Some(Instant::now());
                let state = watch.lock.ask().await;
                self.lock_seen(state);
            }
            self.keep_awake_tick(&mut watch).await;
            match poller.ask_lit().await {
                Ok((display, lit)) => {
                    self.lit_seen(lit);
                    match display {
                        Ok(d) => self.display_seen(d).await,
                        Err(e) => tracing::debug!("display poll: {e:#}"),
                    }
                }
                Err(e) if is_closed_tunnel(&e) => {
                    tracing::warn!("display poll: the tunnel closed: {e:#}");
                    lost.store(true, Ordering::Relaxed);
                    return;
                }
                Err(e) => tracing::debug!("display poll: {e:#}"),
            }
        }
    }

    fn lit_seen(&self, lit: Option<bool>) {
        let mut cur = self.lit.lock().unwrap();
        match lit {
            Some(lit) => {
                if cur.is_none_or(|(was, _)| was != lit) {
                    tracing::info!("screen: {}", if lit { "lit" } else { "off" });
                }
                *cur = Some((lit, Instant::now()));
            }
            None => *cur = None,
        }
    }

    /// The screen is off: the device went to sleep (PITFALLS #84). Known only from a recent
    /// reading; a device that doesn't say counts as lit.
    fn screen_off(&self) -> bool {
        self.lit.lock().unwrap().is_some_and(|(lit, at)| !lit && at.elapsed() < LOCK_FRESH)
    }

    fn lock_seen(&self, state: LockState) {
        let mut cur = self.lock.lock().unwrap();
        if cur.is_none_or(|(was, _)| was != state) {
            tracing::info!("lock state: {:?}", state);
        }
        *cur = Some((state, Instant::now()));
    }

    /// The lock state as last read, if it is recent; [`LockState::Unknown`] otherwise.
    fn lock_state(&self) -> LockState {
        self.lock.lock().unwrap().filter(|(_, at)| at.elapsed() < LOCK_FRESH).map(|(s, _)| s).unwrap_or_default()
    }

    /// [`Self::lock_state`], asked of the device when no recent one is known and the tunnel is
    /// open (`session status` can come before any command opened it).
    async fn lock_state_now(&self) -> LockState {
        let known = self.lock_state();
        if known != LockState::Unknown {
            return known;
        }
        let handles = match self.device.try_lock() {
            Ok(dev) => dev.controller.as_ref().map(|c| (c.session.adapter().clone(), c.session.rsd().clone())),
            Err(_) => None,
        };
        let Some((adapter, rsd)) = handles else { return LockState::Unknown };
        let state = LockProbe::new(adapter, rsd).ask().await;
        self.lock_seen(state);
        state
    }

    /// Keeps the device from locking itself while the session asked for it and the agent drives
    /// (PITFALLS #77): a pulse when nothing reached the device for [`KEEP_AWAKE_EVERY`], and only
    /// when the device says it is unlocked, so a device the owner locked stays locked and dark.
    async fn keep_awake_tick(&self, watch: &mut Watch) {
        if !self.control.lock().unwrap().keep_awake() {
            if self.keep_awake.lock().unwrap().take().is_some() {
                tracing::info!("keep-awake stopped");
                watch.awake.stop();
                watch.pulsed = None;
            }
            return;
        }
        let quiet = self.last_input.lock().unwrap().elapsed().min(watch.pulsed.map_or(Duration::MAX, |p| p.elapsed()));
        if quiet < KEEP_AWAKE_EVERY {
            self.keep_awake.lock().unwrap().get_or_insert("running");
            return;
        }
        // Asked now, not up to LOCK_POLL ago: the owner may have just pressed the side button.
        let state = watch.lock.ask().await;
        watch.lock_asked = Some(Instant::now());
        self.lock_seen(state);
        let status = match state {
            LockState::Unlocked => match watch.awake.pulse().await {
                Ok(()) => {
                    tracing::debug!("keep-awake pulse");
                    "running"
                }
                Err(e) => {
                    tracing::warn!("keep-awake pulse: {e:#}");
                    "paused: the pulse failed; it is tried again"
                }
            },
            LockState::Locked => "paused: the device is locked",
            LockState::Unknown => "paused: the device doesn't say whether it is locked",
        };
        // Tried again in a while either way, not on every poll.
        watch.pulsed = Some(Instant::now());
        let was = self.keep_awake.lock().unwrap().replace(status);
        if was != Some(status) {
            tracing::info!("keep-awake: {status}");
        }
    }

    /// Takes a display reading: on a change, the controller places touches on the new screen, the
    /// cached `config` says how the video is turned, and subscribers get an `orientation` event.
    /// On another panel (a foldable folded or unfolded, PITFALLS #47) the controller moves its
    /// video and touches to it, and the frame stream follows.
    async fn display_seen(self: &Arc<Self>, d: Display) {
        if !self.note_display(&d) {
            return;
        }
        let mut dev = self.device.lock().await;
        let Some(c) = dev.controller.as_mut() else { return };
        match c.set_display(d).await {
            Ok(true) => self.follow_panel(&mut dev).await,
            Ok(false) => {}
            Err(e) => tracing::warn!("moving to the new panel: {e:#}"),
        }
    }

    /// After the controller moved to another panel: its HID connection closed with any live touch,
    /// and the frame stream goes on from the restarted media session (a new `config`).
    async fn follow_panel(self: &Arc<Self>, dev: &mut Device) {
        if dev.touch.is_some() && !dev.controller.as_ref().is_some_and(Controller::touching) {
            dev.touch = None;
            self.control.lock().unwrap().human_touching = false;
            self.emit_control();
        }
        if let Err(e) = self.sync_video(dev).await {
            tracing::warn!("video on the new panel: {e:#}");
        }
    }

    /// The part of [`Self::display_seen`] that needs no device lock. Returns whether it changed.
    fn note_display(&self, d: &Display) -> bool {
        let panel = {
            let mut cur = self.display.lock().unwrap();
            if cur.as_ref() == Some(d) {
                return false;
            }
            let panel = cur.as_ref().is_some_and(|c| !c.same_panel(d));
            *cur = Some(d.clone());
            panel
        };
        tracing::info!("display {}: {:?}, screen {:?}", d.unique_id, d.rotation, d.size());
        let mut ev = orientation_json(d);
        if panel {
            // The cached config is the old panel's stream: its picture size and decoder setup. The
            // stream restarted on the new panel sends its own; until then a viewer that joins
            // waits for it rather than sizing the old picture to the new screen.
            *self.config.lock().unwrap() = None;
            ev["event"] = json!("panel");
            ev["display_id"] = json!(d.display_id);
            ev["unique_id"] = json!(d.unique_id);
            self.emit(ev);
            return true;
        }
        if let Some(config) = self.config.lock().unwrap().as_mut()
            && let (Some(c), Some(o)) = (config.as_object_mut(), ev.as_object())
        {
            c.extend(o.clone());
            c.insert("event".into(), json!("config"));
        }
        ev["event"] = json!("orientation");
        self.emit(ev);
        true
    }

    /// Drops the cached session after a connection error. The next command, or the video when it
    /// is wanted, opens a new one (over USB when the device is on USB: `Session::open`).
    async fn forget(&self, dev: &mut Device, why: &anyhow::Error) {
        tracing::warn!("dropping the device session: {why:#}");
        // The finger went with the HID connection; its next `move` must say so.
        dev.touch = None;
        self.control.lock().unwrap().human_touching = false;
        dev.frames = None;
        dev.display_watch = None;
        if let Some(mut c) = dev.controller.take() {
            let had_keyboard = c.keyboard_state().0;
            let _ = tokio::time::timeout(Duration::from_secs(3), c.close()).await;
            // The next controller starts without one: say so, so the viewer asks again.
            dev.keyboard_holder = None;
            if had_keyboard {
                self.emit(json!({ "event": "keyboard", "hardware": false, "attached": false }));
            }
        }
    }

    /// Stops the media session (and the HID connection, which needs it) unless a viewer watches
    /// or a recording runs. While it runs, the device holds its camera and keeps its on-screen
    /// keyboard hidden (PITFALLS #83), so it goes as soon as the agent stops driving instead of
    /// after [`MEDIA_IDLE`]; the next input starts a new one.
    async fn release_media(self: &Arc<Self>, dev: &mut Device, why: &str) {
        if self.want_video(dev) {
            return;
        }
        let Some(c) = dev.controller.as_mut().filter(|c| c.media().is_some()) else { return };
        match c.close().await {
            Ok(()) => tracing::info!("media session stopped: {why}"),
            Err(e) => tracing::warn!("stopping the media session ({why}) failed: {e:#}"),
        }
    }

    /// Puts the media session in the mode the subscribers and recording need, and keeps a frame
    /// stream on it while video is wanted.
    async fn sync_video(self: &Arc<Self>, dev: &mut Device) -> Result<()> {
        let want = self.want_video(dev);
        if !want {
            dev.frames = None;
            if let Some(c) = dev.controller.as_mut() {
                c.set_mode(MediaMode::InputOnly).await?;
            }
            return Ok(());
        }
        let existing = dev.frames.as_ref().map(|(fid, _, _)| fid.clone());
        let c = self.controller(dev).await?;
        c.set_mode(MediaMode::Video).await?;
        let display = c.display().await?;
        self.display.lock().unwrap().get_or_insert_with(|| display.clone());
        let media = c.ensure_media().await?;
        let id = media.session_id();
        if existing.as_deref() == Some(id.as_str()) {
            return Ok(());
        }
        let stream = FrameStream::start(media);
        let mut rx = stream.subscribe();
        let me = self.clone();
        let forwarder = tokio::spawn(async move {
            let mut last_params = None;
            let mut seq = 0u64;
            loop {
                let f = match rx.recv().await {
                    Ok(f) => f,
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("frame forwarder fell {n} frames behind");
                        continue;
                    }
                    Err(_) => break,
                };
                if let Some(p) = &f.params
                    && last_params.as_ref() != Some(p)
                {
                    last_params = Some(p.clone());
                    let display_px = display.picture_px((p.width, p.height));
                    let mut ev = json!({
                        "event": "config",
                        "codec": p.codec(),
                        "description": base64::engine::general_purpose::STANDARD.encode(p.hvcc()),
                        "coded": [p.width, p.height],
                        // The screen is the top-left part of the coded picture (PITFALLS #11), in
                        // the panel's native orientation whichever way the interface is turned
                        // (#27), scaled down when the panel is larger than the picture (#48).
                        "display_px": [display_px.0, display_px.1],
                    });
                    // How to turn the picture, and the screen it then shows (`screen`, points).
                    let turned = orientation_json(&me.display.lock().unwrap().clone().unwrap_or_else(|| display.clone()));
                    if let (Some(e), Some(t)) = (ev.as_object_mut(), turned.as_object()) {
                        e.extend(t.clone());
                    }
                    *me.config.lock().unwrap() = Some(ev.clone());
                    me.emit(ev);
                }
                seq += 1;
                let header = json!({
                    "event": "frame",
                    "seq": seq,
                    "pts_us": f.pts_us,
                    "keyframe": f.keyframe,
                    "host_age_us": f.arrived.elapsed().as_micros() as u64,
                });
                let _ = me.events.send(Arc::new(Message::Frame { header, data: f.sample.to_vec() }));
                let _ = me.frames.send(f);
            }
        });
        dev.frames = Some((id, stream, forwarder));
        Ok(())
    }

    /// For a viewer that joins a running stream: ask for a keyframe, and restart the stream if
    /// none comes (PITFALLS #11).
    async fn fresh_keyframe(self: &Arc<Self>) -> Result<Value> {
        let mut rx = self.frames.subscribe();
        let asked = {
            let mut dev = self.device.lock().await;
            let ssrc = dev.frames.as_ref().and_then(|(_, s, _)| s.ssrc());
            match (ssrc, dev.controller.as_mut().and_then(|c| c.media_mut())) {
                (Some(ssrc), Some(m)) => m.request_keyframe(ssrc).await.is_ok(),
                _ => false,
            }
        };
        let began = Instant::now();
        if asked {
            while let Ok(Ok(f)) = tokio::time::timeout(KEYFRAME_WAIT.saturating_sub(began.elapsed()), rx.recv()).await {
                if f.keyframe {
                    return Ok(json!({ "keyframe": "requested", "ms": began.elapsed().as_millis() as u64 }));
                }
            }
        }
        let mut dev = self.device.lock().await;
        if let Some(c) = dev.controller.as_mut() {
            c.restart_media().await?;
        }
        self.sync_video(&mut dev).await?;
        Ok(json!({ "keyframe": "restarted", "ms": began.elapsed().as_millis() as u64 }))
    }

    /// Checks an agent's request against its session (see `control`); Ok carries a note for the
    /// result. Human requests always pass.
    fn check_agent(&self, req: &Request) -> Result<Option<&'static str>> {
        if req.source != Source::Agent {
            return Ok(None);
        }
        let input = INPUT_COMMANDS.contains(&req.cmd.as_str());
        let mut control = self.control.lock().unwrap();
        let expired = control.session().map(|s| s.id.clone());
        let r = control.check_agent(req.session.as_deref(), input);
        let ended = expired.is_some() && control.session().is_none();
        drop(control);
        if ended {
            self.emit_control();
        }
        r.map_err(|e| anyhow!(e))
    }

    /// Refuses a human's new touch while an agent's session holds the device. The viewer doesn't
    /// send one then; this keeps any other human client from pressing under the agent too.
    fn check_human(&self, req: &Request) -> Result<()> {
        if req.source != Source::Human {
            return Ok(());
        }
        let new_touch = match req.cmd.as_str() {
            "tap" | "swipe" | "pinch" => true,
            "touch" => req.args.get("phase").and_then(Value::as_str) == Some("down"),
            _ => false,
        };
        if !new_touch {
            return Ok(());
        }
        let mut control = self.control.lock().unwrap();
        let had = control.session().is_some();
        let r = control.check_human_touch();
        let ended = had && control.session().is_none();
        drop(control);
        if ended {
            self.emit_control();
        }
        r.map_err(|e| anyhow!(e))
    }

    fn input_event(&self, source: Source, kind: &str, points: &[(f64, f64)], screen: (f64, f64), extra: Value) {
        let mut ev = json!({
            "event": "input",
            "source": source,
            "kind": kind,
            "points": points.iter().map(|p| [p.0, p.1]).collect::<Vec<_>>(),
            "screen": [screen.0, screen.1],
        });
        if let (Some(o), Some(e)) = (ev.as_object_mut(), extra.as_object()) {
            o.extend(e.clone());
        }
        self.emit(ev);
    }

    /// Releases the keys a client holds, if `which` picks it: before other input, when its
    /// client goes away or stops sending (a key left down repeats on the device).
    async fn release_keys(&self, dev: &mut Device, which: impl Fn(&HeldKeys) -> bool, why: &str) {
        if !dev.keys.as_ref().is_some_and(&which) {
            return;
        }
        dev.keys = None;
        if let Some(c) = dev.controller.as_mut()
            && let Err(e) = c.release_keys().await
        {
            tracing::warn!("could not release the held keys ({why}): {e:#}");
        }
    }

    /// Removes the hardware keyboard a client attached `while_connected`, if `which` picks that
    /// client: when it goes away, or when the agent gets the device from the human.
    async fn drop_held_keyboard(&self, dev: &mut Device, which: impl Fn(u64, Source) -> bool, why: &str) {
        if !dev.keyboard_holder.is_some_and(|(conn, source)| which(conn, source)) {
            return;
        }
        dev.keyboard_holder = None;
        self.release_keys(dev, |_| true, why).await;
        let Some(c) = dev.controller.as_mut() else { return };
        tracing::info!("removing the hardware keyboard: {why}");
        if let Err(e) = c.set_keyboard(false).await {
            tracing::warn!("could not remove the hardware keyboard ({why}): {e:#}");
        }
        let ev = keyboard_event(c);
        self.emit(ev);
    }

    /// Lifts the live touch's finger, if one is down and `which` picks it. The `input` event
    /// says why, so the viewer clears its indicator.
    async fn lift_touch(&self, dev: &mut Device, which: impl Fn(&Touch) -> bool, why: &str) {
        if !dev.touch.as_ref().is_some_and(&which) {
            return;
        }
        let t = dev.touch.take().expect("checked above");
        self.control.lock().unwrap().human_touching = false;
        tracing::info!("lifting the {:?} touch: {why}", t.source);
        let mut screen = (0.0, 0.0);
        if let Some(c) = dev.controller.as_mut() {
            match c.touch(TouchPhase::Up, None).await {
                Ok(sent) => screen = sent.screen,
                Err(e) => tracing::warn!("could not lift the touch: {e:#}"),
            }
        }
        self.emit(json!({
            "event": "input",
            "source": t.source,
            "kind": "touch",
            "phase": "up",
            "points": [[t.at.0, t.at.1]],
            "screen": [screen.0, screen.1],
            "lifted": why,
        }));
    }

    /// One step of a live touch from client `req.conn`: args `phase` (down, move, up), `point`
    /// `[x, y]` in screen points, and optionally `t`, when the pointer was there (ms on the
    /// client's own clock), which spaces the replayed path as it was drawn (PITFALLS #18). A move's
    /// answer means it joined the path, not that it reached the device.
    async fn touch(self: &Arc<Self>, dev: &mut Device, req: &Request) -> Result<Value> {
        let a = &req.args;
        devicesteer_core::trace::line("req", format_args!("{} {}", req.conn, a.get("phase").and_then(Value::as_str).unwrap_or("?")));
        let phase: TouchPhase = serde_json::from_value(a.get("phase").cloned().unwrap_or_default())
            .map_err(|_| anyhow!("touch needs a phase: down, move or up"))?;
        let at = a.get("point").map(point).transpose()?;
        let touch_label = label(a)?;
        let mine = dev.touch.as_ref().map(|t| t.conn == req.conn);
        match (phase, mine) {
            // Another client's finger is down. A human's touch lifts it, as a second hand on the
            // glass would take over; an agent never gets here while a human touches (check_agent).
            (TouchPhase::Down, Some(false)) => {
                if req.source == Source::Agent {
                    bail!("another agent client is touching the screen; wait for it to lift and retry");
                }
                self.lift_touch(dev, |_| true, "a human touched the screen").await;
            }
            (TouchPhase::Move | TouchPhase::Up, Some(false)) => {
                bail!("another client is touching the screen; this client has no finger down")
            }
            (TouchPhase::Move, None) => {
                bail!("no finger is down (another touch, a control change or {} s without a step lifted it); send phase down to touch again", TOUCH_TIMEOUT.as_secs())
            }
            (TouchPhase::Up, None) => return Ok(json!({ "phase": "up", "lifted": false })),
            _ => {}
        }
        if phase != TouchPhase::Up && at.is_none() {
            bail!("a touch down or move needs a point [x, y] in screen points");
        }
        // The client's own time of the step (ms, any clock), to space the path as it was drawn.
        let client_t = a.get("t").and_then(Value::as_f64);
        let now = self.now_ms();
        // A move only extends the path; the touch tick writes it (PITFALLS #18).
        if phase == TouchPhase::Move
            && let (Some(t), Some(p)) = (dev.touch.as_mut(), at)
        {
            t.path.push(now, client_t, p);
            t.at = p;
            t.last = Instant::now();
            let screen = match dev.controller.as_mut() {
                Some(c) => c.display().await?.size(),
                None => (0.0, 0.0),
            };
            dev.last_input = Some(Instant::now());
            self.input_event(req.source, "touch", &[p], screen, json!({ "phase": phase, "label": touch_label }));
            return Ok(json!({ "phase": phase, "point": [p.0, p.1], "screen": screen }));
        }
        let sync = self.sync_video(dev).await;
        self.controller(dev).await?;
        sync?;
        let Device { controller, touch, .. } = &mut *dev;
        let c = controller.as_mut().expect("opened above");
        let sent = match (phase, touch.as_mut()) {
            (TouchPhase::Up, Some(t)) => {
                // Play the rest of the path before lifting, or the end of the gesture is cut off.
                if let Some(p) = at {
                    t.path.push(now, client_t, p);
                }
                let mut played = Ok(());
                loop {
                    let now = self.now_ms();
                    if let Err(e) = c.touch(TouchPhase::Move, Some(t.path.sample(now))).await {
                        played = Err(e);
                        break;
                    }
                    if now >= t.path.done_at() || t.path.settled() {
                        break;
                    }
                    tokio::time::sleep(TOUCH_TICK).await;
                }
                match played {
                    Ok(()) => c.touch(TouchPhase::Up, Some(t.path.last())).await,
                    Err(e) => Err(e),
                }
            }
            _ => c.touch(phase, at).await,
        };
        let p = at.or(dev.touch.as_ref().map(|t| t.at)).unwrap_or_default();
        let sent = match sent {
            Ok(s) => s,
            Err(e) => {
                // The finger's state on the device is unknown; don't keep refusing the agent.
                dev.touch = None;
                self.control.lock().unwrap().human_touching = false;
                return Err(e);
            }
        };
        dev.touch = match phase {
            TouchPhase::Up => None,
            _ => Some(Touch {
                conn: req.conn,
                source: req.source,
                at: p,
                last: Instant::now(),
                path: Resampler::new(now, client_t, p, TOUCH_MIN_DELAY_MS),
            }),
        };
        if dev.touch.is_some() {
            self.touch_live.store(true, Ordering::Relaxed);
        }
        if req.source == Source::Human {
            self.control.lock().unwrap().human_touching = dev.touch.is_some();
        }
        dev.last_input = Some(Instant::now());
        self.input_event(req.source, "touch", &[p], sent.screen, json!({ "phase": phase, "label": touch_label }));
        Ok(json!({ "phase": phase, "point": [p.0, p.1], "screen": sent.screen, "ms": sent.ms }))
    }

    fn now_ms(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64() * 1000.0
    }

    /// Writes live touches' paths to the device at a steady rate (PITFALLS #18).
    async fn touch_tick(self: Arc<Self>) {
        let mut tick = tokio::time::interval(TOUCH_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if !self.touch_live.load(Ordering::Relaxed) {
                continue;
            }
            let mut dev = self.device.lock().await;
            let now = self.now_ms();
            let Some(p) = dev.touch.as_mut().map(|t| t.path.sample(now)) else {
                self.touch_live.store(false, Ordering::Relaxed);
                continue;
            };
            let Some(c) = dev.controller.as_mut().filter(|c| c.touching()) else { continue };
            // An unchanged point sends nothing (a resting finger stays down, PITFALLS #17).
            if let Err(e) = c.touch(TouchPhase::Move, Some(p)).await {
                tracing::warn!("live touch report failed: {e:#}");
                dev.touch = None;
                self.control.lock().unwrap().human_touching = false;
                if is_connection_error(&e) {
                    self.forget(&mut dev, &e).await;
                }
            }
        }
    }

    /// An agent's request waits while a human touches, for up to [`AGENT_WAITS_FOR_TOUCH`]: the
    /// agent should not move the screen under a person's finger, nor read it mid-gesture.
    async fn wait_for_human_touch(&self) {
        let began = Instant::now();
        while self.control.lock().unwrap().human_touching && began.elapsed() < AGENT_WAITS_FOR_TOUCH {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Captures the screen into the file `path`. The device lock is held only to look up the panel
    /// and the tunnel: the capture takes seconds (PITFALLS #63), and touches and readings go on
    /// meanwhile on connections of their own.
    async fn screenshot(self: &Arc<Self>, req: &Request) -> Result<Value> {
        let a = &req.args;
        let path = PathBuf::from(a.get("path").and_then(Value::as_str).context("screenshot needs a path")?);
        if !path.is_absolute() {
            bail!("screenshot needs an absolute path (the daemon runs in another directory)");
        }
        let raw = a.get("raw").and_then(Value::as_bool).unwrap_or(false);
        if req.source == Source::Agent {
            self.wait_for_human_touch().await;
        }
        let began = Instant::now();
        // Twice at most: a cached tunnel that turns out closed is dropped and the capture runs on
        // a new one (PITFALLS #66). A capture changes nothing on the device.
        let mut tries = 0;
        let (png, transport, note) = loop {
            tries += 1;
            let looked_up = async {
                let mut dev = self.device.lock().await;
                let note = self.check_agent(req)?;
                let cached = dev.controller.is_some();
                let found = async {
                    let c = self.controller(&mut dev).await?;
                    let display = match a.get("display").and_then(Value::as_str) {
                        Some(id) => Some(id.to_owned()),
                        // Kept up to date by the display poll, a foldable's panel switch included.
                        None => c.display().await?.capture_id().map(str::to_owned),
                    };
                    anyhow::Ok((c.session.adapter().clone(), c.session.rsd().clone(), c.session.transport, display))
                }
                .await;
                anyhow::Ok((found, cached, note))
            };
            let (found, cached, note) = looked_up.await?;
            let captured = match found {
                Ok((mut adapter, mut rsd, transport, display)) => {
                    devicesteer_core::screenshot::capture(&mut adapter, &mut rsd, display.as_deref()).await.map(|png| (png, transport))
                }
                Err(e) => Err(e),
            };
            match captured {
                Ok((png, transport)) => break (png, transport, note),
                Err(e) if is_connection_error(&e) => {
                    let mut dev = self.device.lock().await;
                    if dev.controller.is_some() {
                        self.forget(&mut dev, &e).await;
                    }
                    if !cached || tries > 1 {
                        return Err(e);
                    }
                    tracing::info!("capturing again on a new tunnel");
                }
                Err(e) => return Err(e),
            }
        };
        let captured_ms = began.elapsed().as_millis() as u64;
        // Off the runtime thread: re-encoding takes ~0.1 s, more in a debug build.
        let shot = tokio::task::spawn_blocking(move || devicesteer_core::screenshot::finish(png, raw)).await??;
        std::fs::write(&path, &shot.png).with_context(|| format!("could not write {}", path.display()))?;
        let mut r = serde_json::to_value(&shot)?;
        r["udid"] = json!(self.udid);
        r["transport"] = json!(transport);
        r["path"] = json!(path);
        r["bytes"] = json!(shot.png.len());
        r["capture_ms"] = json!(captured_ms);
        r["ms"] = json!(began.elapsed().as_millis() as u64);
        if let Some(note) = note {
            r["note"] = json!(note);
        }
        if self.screen_off() {
            // A dark screen captures black: say why, rather than leave a black picture to puzzle over.
            r["screen_off"] = json!(true);
            r["note"] = json!(SCREEN_OFF);
        }
        Ok(r)
    }

    /// Runs one request against the device. Connection errors drop the cached session.
    async fn device_op(self: &Arc<Self>, req: &Request) -> Result<Value> {
        if req.source == Source::Agent {
            self.wait_for_human_touch().await;
        }
        if INPUT_COMMANDS.contains(&req.cmd.as_str()) {
            *self.fast_poll_until.lock().unwrap() = Instant::now() + FAST_POLL_FOR;
            *self.last_input.lock().unwrap() = Instant::now();
        }
        let mut dev = self.device.lock().await;
        // After the lock: the human may have touched or taken over while this waited for it.
        let note = self.check_agent(req)?;
        self.check_human(req)?;
        // A command that waited for the lock while its client went away (a killed CLI) has nobody
        // to answer: running it would drive the device for no one.
        req.left.check()?;
        // A cached tunnel can have closed since the last command (PITFALLS #66): drop it and, when
        // the command is safe to repeat, run it once more on a new one. A tunnel just opened for
        // this command gets no second try: opening another would fail the same way.
        let cached = dev.controller.is_some();
        if req.source == Source::Agent && SCREEN_INPUT.contains(&req.cmd.as_str()) {
            // Opening the tunnel reads whether the screen is lit.
            self.controller(&mut dev).await?;
            if self.screen_off() {
                bail!("{SCREEN_OFF}");
            }
        }
        dev.interrupt = req.left.clone();
        let mut r = self.device_op_locked(&mut dev, req).await;
        if let Err(e) = &r
            && cached
            && is_connection_error(e)
        {
            self.forget(&mut dev, e).await;
            if retried_on_new_tunnel(&req.cmd, &req.args) {
                tracing::info!("running `{}` again on a new tunnel", req.cmd);
                r = self.device_op_locked(&mut dev, req).await;
            } else {
                r = r.context("the tunnel to the device failed and is reopened with the next command; look at the screen, then retry if it didn't happen");
            }
        }
        if let (Ok(v), Some(note)) = (&mut r, note)
            && v.is_object()
        {
            v["note"] = json!(note);
        }
        // A tap or swipe lifts a live touch's finger first, and a media restart closes HID with
        // it; forget such a touch so its next `move` says the finger is gone.
        if dev.touch.is_some() && !dev.controller.as_ref().is_some_and(Controller::touching) {
            dev.touch = None;
            self.control.lock().unwrap().human_touching = false;
        }
        // Input the daemon sends on its own later (lifting a finger, a pulse) answers to no client.
        dev.interrupt = Interrupt::default();
        if let Some(c) = dev.controller.as_mut() {
            c.set_interrupt(Interrupt::default());
        }
        if let Err(e) = &r
            && is_connection_error(e)
            && dev.controller.is_some()
        {
            self.forget(&mut dev, e).await;
        }
        r
    }

    /// `app list`, `install`, `uninstall`, `terminate`, `files` and `crashes`. They run on the device session's tunnel
    /// but without holding the device: an install can take minutes, and the viewer's touches and
    /// the screen go on meanwhile.
    async fn app_cmd(self: &Arc<Self>, req: &Request) -> Result<Value> {
        let note = self.check_agent(req)?;
        let mut apps = {
            let mut dev = self.device.lock().await;
            self.controller(&mut dev).await?.session.apps()
        };
        let bundle_id = || req.args.get("bundle_id").and_then(Value::as_str).with_context(|| format!("{} needs bundle_id", req.cmd));
        let r = match req.cmd.as_str() {
            "app_list" => {
                let all = req.args.get("all").and_then(Value::as_bool).unwrap_or(false);
                apps.list(all).await.map(|list| json!({ "apps": list }))
            }
            "app_terminate" => {
                let id = bundle_id()?;
                *self.fast_poll_until.lock().unwrap() = Instant::now() + FAST_POLL_FOR;
                // `was_running` and not a note: an agent's note can take the `note` field.
                apps.terminate(id).await.map(|pids| json!({ "terminated": id, "was_running": !pids.is_empty(), "pids": pids }))
            }
            "app_install" => {
                let path = req.args.get("path").and_then(Value::as_str).context("app_install needs path")?;
                apps.install(std::path::Path::new(path)).await.map(|app| json!({ "installed": app }))
            }
            "app_uninstall" => apps.uninstall(bundle_id()?).await.map(|app| json!({ "uninstalled": app })),
            "app_files_list" => {
                let path = req.args.get("path").and_then(Value::as_str).unwrap_or("/");
                apps.list_files(bundle_id()?, path).await.map(|(scope, path, entries)| json!({ "scope": scope, "path": path, "entries": entries }))
            }
            "app_files_pull" | "app_files_push" => {
                let path = req.args.get("path").and_then(Value::as_str).with_context(|| format!("{} needs path", req.cmd))?;
                let local = req.args.get("local").and_then(Value::as_str).with_context(|| format!("{} needs local", req.cmd))?;
                let local = std::path::Path::new(local);
                let r = if req.cmd == "app_files_pull" {
                    apps.pull_files(bundle_id()?, path, local).await
                } else {
                    apps.push_files(bundle_id()?, local, path).await
                };
                r.map(|(scope, path, done)| json!({ "scope": scope, "path": path, "local": local, "files": done.files, "bytes": done.bytes }))
            }
            "app_crashes_list" => apps.crashes(bundle_id()?).await.map(|reports| json!({ "reports": reports })),
            "app_crashes_pull" => {
                let name = req.args.get("name").and_then(Value::as_str).context("app_crashes_pull needs name")?;
                let local = req.args.get("local").and_then(Value::as_str).context("app_crashes_pull needs local")?;
                apps.pull_crash(bundle_id()?, name, std::path::Path::new(local)).await.map(|r| json!({ "report": r, "local": local }))
            }
            other => Err(anyhow!("unknown app command {other}")),
        };
        if let Err(e) = &r
            && is_connection_error(e)
        {
            let mut dev = self.device.lock().await;
            self.forget(&mut dev, e).await;
        }
        let mut v = r?;
        if let Some(note) = note {
            v["note"] = json!(note);
        }
        Ok(v)
    }

    /// Where a `tap` or `pinch` goes: arg `point` `[x, y]`, or `target`, an `@eN` ref from the last
    /// reading or a label (read fresh). Returns the point and the element (null for a point).
    async fn target_point(self: &Arc<Self>, dev: &mut Device, a: &Value, cmd: &str) -> Result<((f64, f64), Value)> {
        if let Some(p) = a.get("point") {
            return Ok((point(p)?, Value::Null));
        }
        let Some(target) = a.get("target").and_then(|v| v.as_str()) else {
            bail!("{cmd} needs a point [x, y] or a target (@eN or a label)");
        };
        let c = self.controller(dev).await?;
        if target.starts_with('@')
            && c.last_screen.is_some()
            && let Some(why) = c.refs_outdated()
        {
            bail!(
                "{why} since the `ui` reading that printed {target}, so its refs point at the wrong \
                 places now. Run `ui` again and use a ref it prints"
            );
        }
        if !target.starts_with('@') || c.last_screen.is_none() {
            c.ui(BuildOptions::default(), false).await?;
        }
        let screen = c.last_screen.as_ref().expect("read above");
        let e = screen.find(target).map_err(|e| anyhow!(e))?;
        let point = screen.tap_point(e).context("that element has no frame in screen points (widgets have none); use the point a screenshot shows it at")?;
        Ok((point, serde_json::to_value(e)?))
    }

    async fn device_op_locked(self: &Arc<Self>, dev: &mut Device, req: &Request) -> Result<Value> {
        let a = &req.args;
        match req.cmd.as_str() {
            "tap" => {
                let (p, element) = self.target_point(dev, a, "tap").await?;
                let hold = match a.get("hold_ms").filter(|v| !v.is_null()) {
                    Some(v) => Duration::from_millis(v.as_u64().context("hold_ms is a whole number of milliseconds")?),
                    None => TAP_HOLD,
                };
                let count = a.get("count").and_then(Value::as_u64).unwrap_or(1).min(u64::from(u32::MAX)) as u32;
                let fingers = a.get("fingers").and_then(Value::as_u64).unwrap_or(1).min(64) as usize;
                let sync = self.sync_video(dev).await;
                let c = self.controller(dev).await?;
                sync?;
                let screen = c.display().await?.size();
                // Sent as the fingers go down, each tap, not before opening HID and the gap after
                // the last touch: the viewer ends its indicator `duration_ms` after it comes, as
                // the fingers lift.
                let extra = json!({ "label": label(a)?, "duration_ms": hold.as_millis() as u64 });
                let (sent, points) = c
                    .tap_with(p, fingers, hold, count, |points| self.input_event(req.source, "tap", points, screen, extra.clone()))
                    .await?;
                dev.last_input = Some(Instant::now());
                let mut r = json!({ "tapped": [p.0, p.1], "element": element, "screen": sent.screen, "ms": sent.ms });
                if hold != TAP_HOLD {
                    r["hold_ms"] = json!(hold.as_millis() as u64);
                }
                if count > 1 {
                    r["count"] = json!(count);
                }
                if points.len() > 1 {
                    r["fingers"] = json!(points.iter().map(|p| [p.0, p.1]).collect::<Vec<_>>());
                }
                Ok(self.warn_voiceover(dev, r).await)
            }
            "pinch" => {
                let (center, element) = self.target_point(dev, a, "pinch").await?;
                let scale = a.get("scale").and_then(Value::as_f64).unwrap_or(1.0);
                let turn = a.get("rotate").and_then(Value::as_f64).unwrap_or(0.0);
                let distance = a.get("distance").and_then(Value::as_f64);
                let ms = a.get("duration_ms").and_then(Value::as_u64).unwrap_or(500);
                let sync = self.sync_video(dev).await;
                let c = self.controller(dev).await?;
                sync?;
                let screen = c.display().await?.size();
                let extra = json!({ "duration_ms": ms, "label": label(a)? });
                let (sent, pinch) = c
                    .pinch(center, scale, turn, distance, Duration::from_millis(ms), |p: &Pinch| {
                        let [a0, b0] = p.at(0.0);
                        let [a1, b1] = p.at(1.0);
                        self.input_event(req.source, "pinch", &[a0, b0, a1, b1], screen, extra);
                    })
                    .await?;
                dev.last_input = Some(Instant::now());
                let pair = |t: f64| pinch.at(t).map(|p| [p.0, p.1]);
                let r = json!({
                    "pinched": [center.0, center.1],
                    "element": element,
                    "scale": scale,
                    "rotate": turn,
                    "from": pair(0.0),
                    "to": pair(1.0),
                    "screen": sent.screen,
                    "ms": sent.ms,
                });
                Ok(self.warn_voiceover(dev, r).await)
            }
            "swipe" => {
                let from = point(a.get("from").context("swipe needs from")?)?;
                let to = point(a.get("to").context("swipe needs to")?)?;
                let ms = a.get("duration_ms").and_then(|v| v.as_u64()).unwrap_or(300);
                let motion = if a.get("place").and_then(|v| v.as_bool()).unwrap_or(false) { Motion::Place } else { Motion::Flick };
                let sync = self.sync_video(dev).await;
                let c = self.controller(dev).await?;
                sync?;
                let edge = a.get("edge").filter(|v| !v.is_null()).map(|v| Edge::parse(v.as_str().unwrap_or("?"))).transpose()?;
                if edge.is_some() && motion == Motion::Place {
                    bail!("an edge swipe can't --place; leave one of them out");
                }
                let screen = c.display().await?.size();
                self.input_event(req.source, "swipe", &[from, to], screen, json!({ "duration_ms": ms, "label": label(a)?, "edge": edge }));
                let duration = Duration::from_millis(ms);
                let mut r = match edge {
                    None => {
                        let sent = c.drag(from, to, duration, motion).await?;
                        json!({ "from": [from.0, from.1], "to": [to.0, to.1], "screen": sent.screen, "ms": sent.ms })
                    }
                    Some(edge) => {
                        let (sent, via) = c.edge_swipe(from, to, duration, edge).await?;
                        let mut r = json!({ "from": [from.0, from.1], "to": [to.0, to.1], "edge": edge, "via": via, "screen": sent.screen, "ms": sent.ms });
                        if via == Via::Touchscreen {
                            r["note"] = json!("the device took no edge gesture event, so this went as a plain swipe; check the screen");
                        }
                        r
                    }
                };
                dev.last_input = Some(Instant::now());
                r = self.warn_voiceover(dev, r).await;
                Ok(r)
            }
            "button" => {
                let b = Button::parse(a.get("name").and_then(|v| v.as_str()).context("button needs a name")?)?;
                let sync = self.sync_video(dev).await;
                let c = self.controller(dev).await?;
                sync?;
                let screen = c.display().await?.size();
                self.input_event(req.source, "button", &[], screen, json!({ "button": b, "label": label(a)? }));
                c.button(b).await?;
                dev.last_input = Some(Instant::now());
                Ok(self.warn_voiceover(dev, json!({ "pressed": b })).await)
            }
            "touch" => {
                self.touch(dev, req).await
            }
            "key" => {
                let name = a.get("name").and_then(|v| v.as_str()).context("key needs a name")?;
                let stroke = keyboard::parse_key(name)?;
                let sync = self.sync_video(dev).await;
                self.release_keys(dev, |_| true, "a key press").await;
                let c = self.controller(dev).await?;
                sync?;
                let screen = c.display().await?.size();
                self.input_event(req.source, "key", &[], screen, json!({ "key": name, "label": label(a)? }));
                let sent = c.press_keys(std::slice::from_ref(&stroke)).await?;
                dev.last_input = Some(Instant::now());
                Ok(self.warn_voiceover(dev, json!({ "pressed": name, "ms": sent.ms })).await)
            }
            "type" => {
                let text = a.get("text").and_then(|v| v.as_str()).context("type needs text")?;
                let enter = a.get("enter").and_then(|v| v.as_bool()).unwrap_or(false);
                let force = a.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
                let method = match a.get("method").and_then(|v| v.as_str()) {
                    Some(m) => TypeMethod::parse(m)?,
                    None => TypeMethod::default(),
                };
                let sync = self.sync_video(dev).await;
                self.release_keys(dev, |_| true, "typing").await;
                let c = self.controller(dev).await?;
                sync?;
                let screen = c.display().await?.size();
                self.input_event(req.source, "type", &[], screen, json!({ "chars": text.chars().count(), "label": label(a)? }));
                let typed = Box::pin(c.type_text(text, enter, force, method)).await?;
                dev.last_input = Some(Instant::now());
                Ok(self.warn_voiceover(dev, serde_json::to_value(typed)?).await)
            }
            "paste" => {
                let restore = a.get("restore").and_then(|v| v.as_bool()).unwrap_or(false);
                let force = a.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
                let sync = self.sync_video(dev).await;
                self.release_keys(dev, |_| true, "pasting").await;
                let mut backup = dev.clipboard.take();
                let c = self.controller(dev).await?;
                sync?;
                let r = if restore {
                    c.restore_backup(&mut backup).await.map(|restored| {
                        json!({ "clipboard": if restored { "restored" } else { "nothing to restore" } })
                    })
                } else {
                    let text = a.get("text").and_then(|v| v.as_str()).context("paste needs text")?;
                    let screen = c.display().await?.size();
                    self.input_event(req.source, "paste", &[], screen, json!({ "chars": text.chars().count(), "label": label(a)? }));
                    let r = Box::pin(c.paste_text(text, force, &mut backup)).await;
                    r.and_then(|p| Ok(serde_json::to_value(p)?))
                };
                dev.clipboard = backup;
                dev.last_input = Some(Instant::now());
                Ok(self.warn_voiceover(dev, r?).await)
            }
            // The clipboard on its own, with no paste: the viewer's "Send Clipboard", "Get
            // Clipboard" and shared clipboard, and `devicesteer clipboard`. The contents go only to
            // the client that asked; nothing here logs them.
            "clipboard_set" => {
                let text = a.get("text").and_then(|v| v.as_str()).context("clipboard_set needs text")?;
                let c = self.controller(dev).await?;
                c.put_clipboard_text(text).await?;
                // The user's contents a paste kept for `paste --restore` would now replace what
                // was just set on purpose.
                let dropped = dev.clipboard.take().is_some();
                dev.last_input = Some(Instant::now());
                let mut r = json!({ "clipboard": "set", "chars": text.chars().count() });
                if dropped {
                    r["note"] = json!("the clipboard contents an earlier paste kept for `paste --restore` were dropped");
                }
                Ok(r)
            }
            "clipboard_get" => {
                let pending = dev.clipboard.is_some();
                // `resolve: false` (the shared clipboard's polling) never waits on a rich copy's
                // text, which can hold the device's pasteboard for a minute (PITFALLS #72).
                let read = match a.get("resolve").and_then(Value::as_bool) {
                    Some(false) => devicesteer_core::ClipboardRead::Quick,
                    _ => devicesteer_core::ClipboardRead::Text,
                };
                let c = self.controller(dev).await?;
                let mut r = match c.session.clipboard(read).await? {
                    Clipboard::Text(t) => json!({ "kind": "text", "chars": t.chars().count(), "text": t }),
                    other => json!({ "kind": other.kind() }),
                };
                // The clipboard holds a paste's text, not the owner's: the viewer's shared
                // clipboard leaves it alone.
                if pending {
                    r["paste_pending"] = json!(true);
                }
                Ok(r)
            }
            "keyboard_connect" | "keyboard_disconnect" | "keyboard_status" => {
                if req.cmd != "keyboard_status" {
                    let sync = self.sync_video(dev).await;
                    self.release_keys(dev, |_| true, "the hardware keyboard changed").await;
                    let c = self.controller(dev).await?;
                    sync?;
                    let connect = req.cmd == "keyboard_connect";
                    c.set_keyboard(connect).await?;
                    dev.last_input = Some(Instant::now());
                    // A keyboard left attached keeps the on-screen keyboard hidden for whoever
                    // uses the device next (PITFALLS #36): one asked for `while_connected` goes
                    // with its client. Any other connect or disconnect makes it nobody's.
                    let held = connect && a.get("while_connected").and_then(Value::as_bool).unwrap_or(false);
                    dev.keyboard_holder = held.then_some((req.conn, req.source));
                }
                let ev = keyboard_event(self.controller(dev).await?);
                self.emit(ev.clone());
                Ok(ev)
            }
            "keyboard" => {
                let down = a.get("down").and_then(|v| v.as_bool()).context("keyboard needs down: true or false")?;
                let usage = match (a.get("code").and_then(|v| v.as_str()), a.get("usage").and_then(|v| v.as_u64())) {
                    (Some(code), _) => match keyboard::dom_code_usage(code) {
                        Some(u) => u,
                        // A key the device has no usage for (Fn, media keys): nothing to send.
                        None => return Ok(json!({ "ignored": code })),
                    },
                    (None, Some(u)) if u >= 1 && u <= u64::from(keyboard::MAX_USAGE) => u as u8,
                    _ => bail!("keyboard needs a DOM `code` (KeyA) or a HID `usage` (1 to 231)"),
                };
                if !down && dev.keys.is_none() {
                    return Ok(json!({ "usage": usage, "down": false }));
                }
                let sync = self.sync_video(dev).await;
                let c = self.controller(dev).await?;
                sync?;
                c.key(usage, down).await?;
                let down_now = c.keys_down();
                let modifiers_only = down_now.iter().all(|u| keyboard::is_modifier(*u));
                dev.keys = (!down_now.is_empty())
                    .then(|| HeldKeys { conn: req.conn, source: req.source, last: Instant::now(), modifiers_only });
                dev.last_input = Some(Instant::now());
                Ok(json!({ "usage": usage, "down": down }))
            }
            "ui" => {
                let opts = BuildOptions { all: a.get("all").and_then(|v| v.as_bool()).unwrap_or(false) };
                let full = a.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
                let c = self.controller(dev).await?;
                let began = Instant::now();
                let screen: Screen = match c.ui(opts, full).await {
                    Ok(s) => s,
                    Err(e) if e.chain().any(|c| c.is::<AxTimedOut>()) => return Err(self.explain_ax_timeout(e)),
                    Err(e) => return Err(e),
                };
                let orientation = c.display().await?.orientation();
                let mut v = serde_json::to_value(&screen)?;
                v["orientation"] = json!(orientation);
                // Read on the display poll's tunnel while the reading ran (PITFALLS #78).
                v["locked"] = json!(self.lock_state());
                if self.screen_off() {
                    v["screen_off"] = json!(true);
                    v["note"] = json!(SCREEN_OFF);
                }
                v["ms"] = json!(began.elapsed().as_millis() as u64);
                Ok(v)
            }
            "launch" => {
                let bundle = a.get("bundle_id").and_then(|v| v.as_str()).context("launch needs bundle_id")?;
                let relaunch = a.get("relaunch").and_then(|v| v.as_bool()).unwrap_or(false);
                let c = self.controller(dev).await?;
                let pid = c.launch(bundle, relaunch).await?;
                Ok(json!({ "launched": bundle, "pid": pid }))
            }
            "settings" => {
                let c = self.controller(dev).await?;
                let s = c.session.settings().await?;
                Ok(self.settings_event(dev, &s))
            }
            "settings_set" => {
                let name = a.get("name").and_then(|v| v.as_str()).context("settings_set needs a name")?;
                let values: Vec<String> = a
                    .get("value")
                    .and_then(|v| v.as_array())
                    .context("settings_set needs a value list")?
                    .iter()
                    .map(|v| match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .collect();
                let setting = Setting::parse(name, &values)?;
                let c = self.controller(dev).await?;
                c.session.apply_setting(&setting).await?;
                if matches!(setting, Setting::Toggle(Toggle::VoiceOver, _)) {
                    c.forget_accessibility();
                }
                match setting {
                    Setting::Location(lat, lon) => dev.location = Some((lat, lon)),
                    Setting::ClearLocation => dev.location = None,
                    _ => {}
                }
                let c = self.controller(dev).await?;
                let s = c.session.settings().await?;
                let settings = self.settings_event(dev, &s);
                let mut r = json!({ "set": setting.name(), "settings": settings });
                if s.voiceover == Some(true) {
                    r["warning"] = json!(VOICEOVER_WARNING);
                }
                Ok(r)
            }
            "display" => {
                let c = self.controller(dev).await?;
                let before = c.display().await?;
                let d = c.refresh_display().await?;
                let r = json!({ "display": d, "screen": d.size(), "orientation": d.orientation() });
                // The controller has it already; this is called with the device lock held.
                self.note_display(&d);
                if !before.same_panel(&d) {
                    self.follow_panel(dev).await;
                }
                Ok(r)
            }
            "record_start" => {
                if dev.recording.is_some() {
                    bail!("a recording already runs; end it with `record stop` first");
                }
                let path = PathBuf::from(a.get("path").and_then(|v| v.as_str()).context("record_start needs a path")?);
                let mut recorder = Recorder::create(&path)?;
                // Asked now, not up to a poll old: the MP4 keeps this for the whole recording.
                let d = self.controller(dev).await?.refresh_display().await?;
                self.note_display(&d);
                recorder.set_rotation(d.rotation);
                let mut rx = self.frames.subscribe();
                let (stop_tx, mut stop_rx) = oneshot::channel();
                let (done_tx, done_rx) = oneshot::channel();
                // A stream that already runs (a viewer watches) sent its only keyframe long ago and
                // ignores requests for another (PITFALLS #11, #13, #28): restart it, or the recording
                // has nothing to start from. Viewers take the new stream's config and keyframe.
                let running = dev.frames.is_some();
                dev.recording = Some(Recording { path: path.clone(), stop: stop_tx, done: done_rx, started: Instant::now() });
                let started = async {
                    if running && let Some(c) = dev.controller.as_mut() {
                        c.restart_media().await?;
                    }
                    self.sync_video(dev).await
                };
                if let Err(e) = started.await {
                    dev.recording = None;
                    return Err(e);
                }
                tokio::spawn(async move {
                    let mut last = Instant::now();
                    let r = loop {
                        tokio::select! {
                            f = rx.recv() => match f {
                                Ok(f) => {
                                    if let Err(e) = recorder.push(&f) {
                                        break Err(e);
                                    }
                                    last = Instant::now();
                                }
                                Err(broadcast::error::RecvError::Lagged(n)) => tracing::warn!("recorder fell {n} frames behind"),
                                Err(_) => break Ok(()),
                            },
                            _ = &mut stop_rx => break Ok(()),
                        }
                    };
                    let _ = done_tx.send(r.and_then(|()| recorder.finish(last.elapsed())));
                });
                *self.recording.lock().unwrap() = Some((path.clone(), Instant::now()));
                // Every client shows it, whoever started it (the CLI, an agent or the viewer).
                if let Some(ev) = self.recording_event() {
                    self.emit(ev);
                }
                Ok(json!({ "recording": path }))
            }
            "record_stop" => {
                let rec = dev.recording.take().context("no recording runs; start one with `record start`")?;
                *self.recording.lock().unwrap() = None;
                let _ = rec.stop.send(());
                let summary = rec
                    .done
                    .await
                    .map_err(|_| anyhow!("the recorder task ended without a summary"))
                    .and_then(|r| r);
                let mut ev = json!({ "event": "recording", "recording": false, "path": rec.path });
                match &summary {
                    Ok(s) => ev["summary"] = serde_json::to_value(s)?,
                    Err(e) => ev["error"] = json!(format!("{e:#}")),
                }
                self.emit(ev);
                let summary = summary?;
                self.sync_video(dev).await?;
                Ok(serde_json::to_value(summary)?)
            }
            "rotate" => self.rotate(dev, a).await,
            "rotate_status" => {
                let quarters = dev.turns.rem_euclid(4);
                let d = self.controller(dev).await?.display().await?;
                Ok(json!({
                    "quarter_turns": quarters,
                    "restore": if quarters == 0 { "nothing to restore" } else { "`rotate restore` turns it back" },
                    "orientation": d.orientation(),
                    "screen": d.size(),
                }))
            }
            "syslog_start" => self.syslog_start(dev, req).await,
            "syslog_read" => {
                let capture = dev.log.as_ref().context("no log capture runs; start one with `syslog start`")?;
                let after = a.get("after").and_then(Value::as_u64).unwrap_or(0);
                let max = a.get("max").and_then(Value::as_u64).map_or(logs::DEFAULT_READ, |m| (m as usize).clamp(1, logs::MAX_READ));
                let contains = a.get("contains").and_then(Value::as_str).filter(|s| !s.is_empty());
                Ok(capture.read(after, contains, max))
            }
            "syslog_status" => Ok(match &dev.log {
                Some(c) => c.report(),
                None => json!({ "state": "none" }),
            }),
            "syslog_stop" => {
                let capture = dev.log.take().context("no log capture runs")?;
                capture.end("stopped");
                let mut r = capture.report();
                r["note"] = json!("the capture and the entries it kept are gone");
                Ok(r)
            }
            "media_release" => {
                self.release_media(dev, "asked to").await;
                let kept = if dev.recording.is_some() {
                    Some("a recording runs: `devicesteer record stop` ends it")
                } else if self.want_video(dev) {
                    Some("the viewer shows this device's screen: select another device or close the viewer")
                } else {
                    None
                };
                let c = self.controller(dev).await?;
                let leftovers = devicesteer_core::stop_leftovers(&self.udid, c.session.adapter(), c.session.rsd()).await?;
                let mut r = json!({ "released": kept.is_none(), "stopped_leftovers": leftovers });
                if let Some(why) = kept {
                    r["kept"] = json!(why);
                }
                Ok(r)
            }
            "status" => {
                let media = match dev.controller.as_mut() {
                    Some(c) => c.media_status().await.ok().flatten(),
                    None => None,
                };
                let control = self.control.lock().unwrap().event();
                Ok(json!({
                    "udid": self.udid,
                    "pid": std::process::id(),
                    "connected": dev.controller.is_some(),
                    "media": media,
                    "control": control,
                    "recording": dev.recording.as_ref().map(|r| json!({ "path": r.path, "seconds": r.started.elapsed().as_secs_f64() })),
                    "clients": self.clients.load(Ordering::Relaxed),
                    "viewers": self.frame_subscribers.load(Ordering::Relaxed),
                    "touch": dev.touch.as_ref().map(|t| json!({ "source": t.source, "point": [t.at.0, t.at.1], "idle_ms": t.last.elapsed().as_millis() as u64 })),
                    "display": self.display.lock().unwrap().as_ref().map(orientation_json),
                }))
            }
            other => bail!("unknown command `{other}`"),
        }
    }

    /// A reading that got no dump in time: a locked device can answer nothing, so say what the
    /// device says about its lock (PITFALLS #78).
    fn explain_ax_timeout(&self, e: anyhow::Error) -> anyhow::Error {
        match self.lock_state() {
            LockState::Locked => anyhow!(
                "{e:#}. The device says it is locked: hand it to the user to unlock it (`session handoff --reason \
                 \"unlock the device\"`), then read again"
            ),
            LockState::Unlocked => anyhow!("{e:#}. The device says it is unlocked, so the screen is probably still moving"),
            LockState::Unknown => e,
        }
    }

    /// One `ui` reading for `wait` and `settle`, run as `ui` is (session checks, a new tunnel when
    /// the cached one closed), with the device lock held only while it reads: a wait can take a
    /// while, and the viewer's touches go on between its readings.
    async fn read_screen(self: &Arc<Self>, req: &Request, full: bool) -> Result<(Value, Vec<Signature>)> {
        let ui = Request { cmd: "ui".into(), args: json!({ "full": full }), ..req.clone() };
        let v = self.device_op(&ui).await?;
        let screen: Screen = serde_json::from_value(v.clone()).context("reading the screen for a wait")?;
        Ok((v, screen.signature()))
    }

    /// The signature of the last reading, if any.
    async fn last_signature(&self) -> Option<Vec<Signature>> {
        let dev = self.device.lock().await;
        dev.controller.as_ref().and_then(|c| c.last_screen.as_ref()).map(Screen::signature)
    }

    /// Reads the screen until it differs from `before` (for up to `change_wait` after `since`), then
    /// until two readings in a row agree (up to `settle_wait` after `since`), as a browser waits for
    /// a page to load: the device says nothing when a screen comes up (PITFALLS #80). Without
    /// `before`, only the second part. Adapted from iphone-cli `src/actions.rs`
    /// (`observe_settled`), MIT, see THIRD_PARTY_NOTICES.md.
    async fn settle(
        self: &Arc<Self>,
        req: &Request,
        before: Option<&[Signature]>,
        since: Instant,
        change_wait: Duration,
        settle_wait: Duration,
    ) -> Result<Settled> {
        let full = req.args.get("full").and_then(Value::as_bool).unwrap_or(false);
        let (mut reading, mut sig) = self.read_screen(req, full).await?;
        let mut readings = 1;
        if let Some(before) = before {
            while sig == before && since.elapsed() < change_wait {
                (reading, sig) = self.read_screen(req, full).await?;
                readings += 1;
            }
            if sig == before {
                return Ok(Settled { reading, changed: Some(false), settled: false, readings });
            }
        }
        let mut settled = false;
        while since.elapsed() < settle_wait {
            let (next, next_sig) = self.read_screen(req, full).await?;
            readings += 1;
            settled = next_sig == sig;
            (reading, sig) = (next, next_sig);
            if settled {
                break;
            }
        }
        Ok(Settled { reading, changed: before.map(|_| true), settled, readings })
    }

    /// An input with `settle`: sends it, then waits for the screen to change and hold still, and
    /// adds that reading (`ui`) to the result. The input's result stands even when the reading
    /// fails: it was sent.
    async fn input_then_settle(self: &Arc<Self>, req: &Request) -> Result<Value> {
        let since = Instant::now();
        let mut r = self.device_op(req).await?;
        // Taken after the input, which reads nothing but a tap by label: that one reads the screen
        // right before tapping, a better "before" than the agent's last `ui`.
        let before = self.last_signature().await;
        match self.settle(req, before.as_deref(), since, SETTLE_CHANGE_WAIT, SETTLE_WAIT).await {
            Ok(s) => {
                r["settle"] = s.summary(since);
                r["ui"] = s.reading;
            }
            Err(e) => r["settle"] = json!({ "error": format!("{e:#}"), "next": "run `ui` to read the screen" }),
        }
        Ok(r)
    }

    /// `rotate` with `direction` left, right or restore (undo what `rotate` turned).
    async fn rotate(self: &Arc<Self>, dev: &mut Device, a: &Value) -> Result<Value> {
        let direction = a.get("direction").and_then(Value::as_str).context("rotate needs a direction: left, right or restore")?;
        let turns = match direction {
            "restore" => rotate::undo(dev.turns),
            d => vec![Turn::parse(d)?],
        };
        if turns.is_empty() {
            dev.turns = 0;
            return Ok(json!({ "restored": "nothing to restore: `rotate` hasn't turned the device" }));
        }
        let before = self.controller(dev).await?.display().await?;
        let mut last = None;
        for turn in turns {
            last = Some(self.controller(dev).await?.session.rotate(turn).await?);
            dev.turns += turn.quarters();
        }
        dev.last_input = Some(Instant::now());
        // The screen turns with an animation, and only when the app in front rotates: wait a
        // little for the display to say so, not for long (PITFALLS #82).
        let mut d = before.clone();
        let began = Instant::now();
        while began.elapsed() < ROTATE_SETTLE {
            tokio::time::sleep(Duration::from_millis(250)).await;
            d = self.controller(dev).await?.refresh_display().await?;
            if d.rotation != before.rotation || !d.same_panel(&before) {
                break;
            }
        }
        self.note_display(&d);
        if !before.same_panel(&d) {
            self.follow_panel(dev).await;
        }
        let mut r = serde_json::to_value(last.expect("one turn at least"))?;
        r["turned"] = json!(direction);
        r["quarter_turns"] = json!(dev.turns.rem_euclid(4));
        r["orientation"] = json!(d.orientation());
        r["screen"] = json!(d.size());
        // A turned screen makes every `@eN` from earlier readings point elsewhere; `tap @eN` refuses
        // them on its own (PITFALLS #79), so the note only says to read again (or `--settle` did).
        let settle = a.get("settle").and_then(Value::as_bool) == Some(true);
        r["note"] = json!(match (d.rotation == before.rotation, settle) {
            (true, _) => {
                "the screen didn't turn yet: the app in front may not rotate (the home screen of most iPhones \
                 stays portrait), or it is still turning. Read the screen (`ui`, or `wait`) before the next input"
            }
            (false, true) => "the screen turned: refs from before the turn are refused; use the refs of the `ui` reading below",
            (false, false) => "the screen turned: refs from before the turn are refused; run `ui` (or `wait`) before the next input",
        });
        if dev.turns.rem_euclid(4) == 0 {
            dev.turns = 0;
        }
        Ok(r)
    }

    /// `wait`: reads the screen until a condition holds or `timeout` (seconds) passes. `text`: an
    /// element whose label or value contains it is on screen; `gone`: none is; `changed`: the
    /// screen differs from the last reading, then holds still; otherwise (`settled`) two readings
    /// in a row agree. The result is the last reading, as `ui` prints it (its refs are the ones
    /// `tap` takes), with `wait` saying how it went.
    async fn wait_cmd(self: &Arc<Self>, req: &Request) -> Result<Value> {
        let a = &req.args;
        let timeout = match a.get("timeout").and_then(Value::as_f64) {
            Some(t) if t.is_finite() && t > 0.0 => Duration::from_secs_f64(t).min(WAIT_MAX),
            Some(_) => bail!("wait's timeout is a number of seconds above 0"),
            None => WAIT_DEFAULT,
        };
        let full = a.get("full").and_then(Value::as_bool).unwrap_or(false);
        let text = |k: &str| a.get(k).and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty());
        let began = Instant::now();
        let secs = timeout.as_secs_f64();
        if let Some((wanted, appear)) = text("text").map(|t| (t, true)).or_else(|| text("gone").map(|t| (t, false))) {
            let mut readings = 0;
            loop {
                let (mut v, _) = self.read_screen(req, full).await?;
                readings += 1;
                let screen: Screen = serde_json::from_value(v.clone())?;
                let hits: Vec<&str> = screen.with_text(wanted).iter().map(|e| e.reference.as_str()).collect();
                if hits.is_empty() != appear {
                    v["wait"] = json!({
                        "until": if appear { "text" } else { "gone" },
                        "met": true,
                        "matched": hits,
                        "readings": readings,
                        "ms": began.elapsed().as_millis() as u64,
                    });
                    return Ok(v);
                }
                if began.elapsed() >= timeout {
                    if appear {
                        bail!("no element with \"{wanted}\" in its label or value appeared within {secs} s ({readings} readings). Run `ui` to see what is on screen");
                    }
                    bail!("\"{wanted}\" was still on screen after {secs} s ({} elements, {readings} readings). Run `ui` to see what is on screen", hits.len());
                }
                // A reading takes over a second by itself; this only spaces out quick ones.
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
        let changed = a.get("changed").and_then(Value::as_bool).unwrap_or(false);
        let before = if changed {
            match self.last_signature().await {
                Some(s) => Some(s),
                // Nothing read yet: the screen as it is now is what it must change from.
                None => Some(self.read_screen(req, full).await?.1),
            }
        } else {
            None
        };
        let s = self.settle(req, before.as_deref(), began, timeout, timeout).await?;
        if s.changed == Some(false) {
            bail!("the screen did not change within {secs} s ({} readings) from the last `ui` reading. Run `ui` to see what is on screen", s.readings);
        }
        if !s.settled {
            bail!("the screen kept changing for {secs} s ({} readings). Run `ui` to see what is on screen, or wait longer with --timeout", s.readings);
        }
        let summary = s.summary(began);
        let mut v = s.reading;
        v["wait"] = summary;
        v["wait"]["until"] = json!(if changed { "changed" } else { "settled" });
        v["wait"]["met"] = json!(true);
        Ok(v)
    }

    /// `scroll`: swipes (`--place`) to bring content in a direction into view and reads the settled
    /// screen, once, or with `until` until an element with that text is on screen. Each swipe goes
    /// through `device_op` like any input, so a human taking over stops it between swipes. A swipe
    /// that leaves the screen as it was means the list is at its end (or isn't a list).
    async fn scroll_cmd(self: &Arc<Self>, req: &Request) -> Result<Value> {
        let a = &req.args;
        let direction = a.get("direction").and_then(Value::as_str).context("scroll needs a direction: up, down, left or right")?;
        let until = a.get("until").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty());
        let passes = match a.get("max").filter(|v| !v.is_null()) {
            Some(v) => match v.as_u64() {
                Some(n @ 1..) if n <= SCROLL_PASSES_MAX as u64 => n as u32,
                _ => bail!("scroll's --max is a number of swipes from 1 to {SCROLL_PASSES_MAX}"),
            },
            None if until.is_some() => SCROLL_PASSES,
            None => 1,
        };
        let at = a.get("at").filter(|v| !v.is_null()).map(point).transpose()?;
        let full = a.get("full").and_then(Value::as_bool).unwrap_or(false);
        let began = Instant::now();
        let (mut reading, mut sig) = self.read_screen(req, full).await?;
        let found = |v: &Value| -> Result<Vec<String>> {
            let Some(text) = until else { return Ok(Vec::new()) };
            let screen: Screen = serde_json::from_value(v.clone())?;
            Ok(screen.with_text(text).iter().map(|e| e.reference.clone()).collect())
        };
        let summary = |swipes: u32, movement: &str, found: &[String]| {
            let mut r = json!({ "direction": direction, "swipes": swipes, "movement": movement, "ms": began.elapsed().as_millis() as u64 });
            if let Some(text) = until {
                r["until"] = json!(text);
                r["found"] = json!(found);
            }
            r
        };
        let hits = found(&reading)?;
        if !hits.is_empty() {
            reading["scroll"] = summary(0, "none", &hits);
            return Ok(reading);
        }
        let size = (reading["width"].as_f64().unwrap_or(0.0), reading["height"].as_f64().unwrap_or(0.0));
        let (from, to) = scroll_swipe(direction, size, at)?;
        let label = label(a)?.unwrap_or_else(|| match until {
            Some(t) => format!("scroll {direction} to find {t}"),
            None => format!("scroll {direction}"),
        });
        for swipe in 1..=passes {
            let since = Instant::now();
            let args = json!({ "from": [from.0, from.1], "to": [to.0, to.1], "duration_ms": 300, "place": true, "label": label });
            self.device_op(&Request { cmd: "swipe".into(), args, ..req.clone() }).await?;
            let s = self.settle(req, Some(&sig), since, SETTLE_CHANGE_WAIT, SETTLE_WAIT).await?;
            reading = s.reading;
            let moved = s.changed != Some(false);
            if moved {
                sig = serde_json::from_value::<Screen>(reading.clone())?.signature();
            }
            let hits = found(&reading)?;
            if !hits.is_empty() {
                reading["scroll"] = summary(swipe, "moved", &hits);
                return Ok(reading);
            }
            if !moved {
                if let Some(text) = until {
                    bail!(
                        "no element with \"{text}\" came into view: swipe {swipe} {direction} left the screen as it was, so the list is at its end (or what is under the swipe doesn't scroll). Read the screen with `ui`; try the other direction, or `--at` a point inside the list"
                    );
                }
                reading["scroll"] = summary(swipe, "at_edge", &[]);
                return Ok(reading);
            }
        }
        if let Some(text) = until {
            bail!("no element with \"{text}\" came into view after {passes} swipes {direction}; the list goes on. Scroll on with a larger --max, or read the screen with `ui`");
        }
        reading["scroll"] = summary(passes, "moved", &[]);
        Ok(reading)
    }

    /// `syslog start`: a capture of the given processes' and apps' log entries.
    async fn syslog_start(self: &Arc<Self>, dev: &mut Device, req: &Request) -> Result<Value> {
        let a = &req.args;
        if let Some(c) = &dev.log {
            if c.is_running() {
                bail!("a log capture already runs; read it with `syslog read`, or end it with `syslog stop` first");
            }
            bail!("an ended log capture is still kept for `syslog read`; end it with `syslog stop` first");
        }
        let names = |k: &str| -> Vec<String> {
            a.get(k).and_then(Value::as_array).map(|l| l.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default()
        };
        let pid = match a.get("pid").and_then(Value::as_u64) {
            Some(p) => Some(u32::try_from(p).context("--pid is out of range")?),
            None => None,
        };
        let min_level = a.get("level").and_then(Value::as_str).map(Level::parse).transpose()?;
        let mut filter = Filter { processes: names("process"), apps: Vec::new(), pid, min_level };
        let app_ids = names("app");
        // Checked before anything is opened (the bundle ids stand in for the apps they name).
        Filter { apps: vec![], processes: [filter.processes.clone(), app_ids.clone()].concat(), ..filter.clone() }.check()?;
        let c = self.controller(dev).await?;
        if !app_ids.is_empty() {
            let installed = c.session.installed_apps().await?;
            for id in app_ids {
                let (path, _, _) = installed
                    .iter()
                    .find(|(_, _, bundle)| *bundle == id)
                    .with_context(|| format!("no installed app has the bundle id {id}; check it, or use --process with its executable's name"))?;
                filter.apps.push(AppBundle::new(&id, path).with_context(|| format!("the device gave no path for {id}; use --process"))?);
            }
        }
        let stream = LogStream::open(&mut c.session, pid).await?;
        let session = self.control.lock().unwrap().session().map(|s| s.id.clone()).filter(|id| req.session.as_deref() == Some(id.as_str()));
        let capture = Capture::start(stream, filter, session.clone());
        let mut r = capture.report();
        r["note"] = json!(match session {
            Some(_) => "kept in memory only, until `syslog stop` or the end of this session",
            None => "kept in memory only, until `syslog stop` or the daemon exits",
        });
        dev.log = Some(capture);
        Ok(r)
    }

    /// Settings as the clients see them (with the location this daemon set), sent to subscribers
    /// as a `settings` event too, so a viewer follows changes the agent makes.
    fn settings_event(&self, dev: &mut Device, s: &DeviceSettings) -> Value {
        if let Some(on) = s.voiceover {
            dev.voiceover = Some((on, Instant::now()));
        }
        let mut v = serde_json::to_value(s).unwrap_or_default();
        v["location"] = json!(dev.location.map(|(lat, lon)| [lat, lon]));
        let mut ev = v.clone();
        ev["event"] = json!("settings");
        self.emit(ev);
        v
    }

    /// Adds a warning to an input's result while VoiceOver is on: taps then select instead of
    /// activating, and an agent that doesn't know would read the screen as unchanged. The switch
    /// is read again when the last reading is older than [`VOICEOVER_CHECK`]; a failed read
    /// leaves the result alone.
    async fn warn_voiceover(&self, dev: &mut Device, mut result: Value) -> Value {
        let fresh = dev.voiceover.filter(|(_, at)| at.elapsed() < VOICEOVER_CHECK).map(|(on, _)| on);
        let on = match fresh {
            Some(on) => on,
            None => {
                let Some(c) = dev.controller.as_mut() else { return result };
                match c.session.setting_toggle(Toggle::VoiceOver).await {
                    Ok(Some(on)) => {
                        let changed = dev.voiceover.map(|(was, _)| was) != Some(on);
                        dev.voiceover = Some((on, Instant::now()));
                        if changed {
                            self.emit(json!({ "event": "settings", "voiceover": on }));
                        }
                        on
                    }
                    _ => return result,
                }
            }
        };
        if on {
            result["warning"] = json!(VOICEOVER_WARNING);
        }
        result
    }

    /// Drops a log capture whose agent session ended: what it kept may be private, and nobody
    /// reads it any more.
    fn end_log_with_session(&self, dev: &mut Device) {
        let Some(id) = dev.log.as_ref().and_then(|c| c.session.clone()) else { return };
        let live = self.control.lock().unwrap().session().is_some_and(|s| s.id == id);
        if !live {
            tracing::info!("the log capture's session {id} ended; dropping the capture");
            dev.log = None;
        }
    }

    /// Periodic work: session expiry, stale video, idle media and idle exit.
    async fn housekeeping(self: Arc<Self>, shutdown: mpsc::Sender<()>) {
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        let mut n = 0u64;
        loop {
            tick.tick().await;
            n += 1;
            if self.control.lock().unwrap().expire() {
                self.emit_control();
            }
            if let Ok(mut dev) = self.device.try_lock() {
                self.end_log_with_session(&mut dev);
                self.lift_touch(&mut dev, |t| t.last.elapsed() > TOUCH_TIMEOUT, "no step for 2 s").await;
                self.release_keys(&mut dev, HeldKeys::stale, "no key step").await;
            }
            if !n.is_multiple_of(4) {
                continue;
            }
            let Ok(mut dev) = self.device.try_lock() else { continue };
            let want = self.want_video(&dev);
            if dev.controller.is_some() && dev.tunnel_lost.load(Ordering::Relaxed) {
                self.forget(&mut dev, &anyhow!("the display poll found the tunnel closed")).await;
                if want {
                    self.reopen_video(&mut dev).await;
                }
            }
            if n.is_multiple_of(USB_CHECK.as_millis() as u64 / 250) {
                self.move_to_usb(&mut dev).await;
            }
            let want = self.want_video(&dev);
            if want && dev.controller.is_none() && dev.reopen_at.is_some_and(|at| Instant::now() >= at) {
                self.reopen_video(&mut dev).await;
            }
            let idle_ms = dev.controller.as_ref().and_then(|c| c.media()).and_then(|m| m.idle_ms());
            if want && idle_ms.is_some_and(|ms| ms > VIDEO_STALE_MS) {
                tracing::warn!("video went quiet for {idle_ms:?} ms; restarting it");
                let restarted = match dev.controller.as_mut() {
                    Some(c) => c.restart_media().await.map(drop),
                    None => Ok(()),
                };
                let synced = match restarted {
                    Ok(()) => self.sync_video(&mut dev).await,
                    Err(e) => Err(e),
                };
                // A closed tunnel restarts nothing: drop it and stream from a new one.
                if let Err(e) = synced {
                    tracing::warn!("restarting the video failed: {e:#}");
                    if is_connection_error(&e) && dev.controller.is_some() {
                        self.forget(&mut dev, &e).await;
                        self.reopen_video(&mut dev).await;
                    }
                }
            }
            let input_idle = dev.last_input.is_none_or(|t| t.elapsed() > MEDIA_IDLE);
            if !want
                && input_idle
                && let Some(c) = dev.controller.as_mut().filter(|c| c.media().is_some())
            {
                let _ = c.close().await;
            }
            let no_clients = self.clients.load(Ordering::Relaxed) == 0;
            if no_clients && dev.recording.is_none() && self.last_client.lock().unwrap().elapsed() > IDLE_EXIT {
                let _ = shutdown.send(()).await;
                return;
            }
        }
    }

    /// Opens a new tunnel for the video that is wanted, after the old one was dropped. When that
    /// fails too (the device is away), it is tried again every [`REOPEN_EVERY`] while wanted.
    async fn reopen_video(self: &Arc<Self>, dev: &mut Device) {
        match self.sync_video(dev).await {
            Ok(()) => {
                tracing::info!("video goes on over a new tunnel");
                dev.reopen_at = None;
            }
            Err(e) => {
                tracing::warn!("could not reopen the video: {e:#}");
                if dev.controller.is_some() && is_connection_error(&e) {
                    self.forget(dev, &e).await;
                }
                dev.reopen_at = Some(Instant::now() + REOPEN_EVERY);
            }
        }
    }

    /// Moves a Wi-Fi tunnel to USB once the device is on USB too: USB is faster and needs no
    /// heartbeat, and a Wi-Fi tunnel that closes later would be what the next command meets
    /// (PITFALLS #66). Not while a finger or keys are down or a recording runs: the move cuts them.
    async fn move_to_usb(self: &Arc<Self>, dev: &mut Device) {
        let Some(c) = dev.controller.as_ref() else { return };
        if c.session.transport != Transport::Wifi || dev.touch.is_some() || dev.keys.is_some() || dev.recording.is_some() {
            return;
        }
        if !devicesteer_core::on_usb(&self.udid).await {
            return;
        }
        self.forget(dev, &anyhow!("the device is on USB now; moving the tunnel off Wi-Fi")).await;
        if self.want_video(dev) {
            self.reopen_video(dev).await;
        }
    }

    /// `session` with `action`: start (`name`), finish (`force`), handoff (`reason`), resume,
    /// status. The session id comes in the request's `session`.
    async fn session_cmd(self: &Arc<Self>, req: &Request) -> Result<Value> {
        let a = &req.args;
        let action = a.get("action").and_then(Value::as_str).unwrap_or("status");
        let id = req.session.as_deref();
        let need_id = || id.context("say which session with --session (or DEVICESTEER_SESSION); `session start` prints its id");
        let text = |k: &str| a.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let r = {
            let mut c = self.control.lock().unwrap();
            match action {
                "start" => c.start(&text("name"), a.get("keep_awake").and_then(Value::as_bool).unwrap_or(false)),
                "finish" => c.finish(id, a.get("force").and_then(Value::as_bool).unwrap_or(false)),
                "handoff" => c.handoff(need_id()?, &text("reason")),
                "resume" => c.resume(need_id()?),
                "status" => c.status(id),
                other => Err(format!("unknown session action `{other}`: start, finish, handoff, resume or status")),
            }
        };
        let mut r = r.map_err(|e| anyhow!(e))?;
        if action == "start" && self.control.lock().unwrap().keep_awake() {
            // Keep-awake runs on the open tunnel; open it now rather than at the first command.
            let mut dev = self.device.lock().await;
            if let Err(e) = self.controller(&mut dev).await {
                tracing::warn!("keep-awake: could not open the tunnel yet: {e:#}");
            }
        }
        if matches!(action, "start" | "status") && let Some(o) = r.as_object_mut() {
            o.insert("locked".into(), json!(self.lock_state_now().await));
            if self.screen_off() {
                o.insert("screen_off".into(), json!(true));
            }
            // On `start` the result is the session itself, whose `keep_awake` says it was asked for.
            if action == "status"
                && let Some(k) = *self.keep_awake.lock().unwrap()
            {
                o.insert("keep_awake".into(), json!(k));
            }
        }
        if matches!(action, "finish") {
            let mut dev = self.device.lock().await;
            let mut notes = Vec::new();
            if dev.turns.rem_euclid(4) != 0 {
                notes.push("the device is still turned by `rotate`: run `devicesteer rotate restore`");
            }
            if dev.log.as_ref().is_some_and(|c| c.session.is_some()) {
                notes.push("the log capture ended with the session");
            }
            self.end_log_with_session(&mut dev);
            if !notes.is_empty() && let Some(o) = r.as_object_mut() {
                o.insert("note".into(), json!(notes.join("; ")));
            }
        }
        let mut opened = None;
        if action != "status" {
            if action == "handoff" {
                // The human may want to touch right away; an agent's finger left down would fight them.
                let mut dev = self.device.lock().await;
                self.lift_touch(&mut dev, |t| t.source == Source::Agent, "the agent handed off").await;
                self.release_keys(&mut dev, |k| k.source == Source::Agent, "the agent handed off").await;
            }
            if matches!(action, "handoff" | "finish") {
                // The person may need the camera, Face ID or the on-screen keyboard now (a
                // handoff is often for a passcode or a scan).
                let mut dev = self.device.lock().await;
                self.release_media(&mut dev, if action == "handoff" { "the agent handed off" } else { "the session finished" }).await;
            }
            let ev = self.control.lock().unwrap().event();
            opened = self.tell_viewer(&ev);
            self.emit(ev);
        }
        if matches!(action, "start" | "resume") {
            // The agent has the device now: the human's keyboard would hide the on-screen keys
            // it reads and taps, and its `type` attaches one of its own. After the control event,
            // so the viewer doesn't ask for it again.
            let mut dev = self.device.lock().await;
            self.drop_held_keyboard(&mut dev, |_, s| s == Source::Human, "an agent session took the device").await;
            // The human can't press while the agent holds the device (check_human), and a finger
            // they kept down would hold the agent off until it lifts.
            self.lift_touch(&mut dev, |t| t.source == Source::Human, "an agent session took the device").await;
        }
        // A new session: the viewer shows it, or is opened for it (`viewer`). Waits for the
        // message to go out (a few ms) or `open` to return, not for the viewer to come up.
        if let Some(rx) = opened
            && let Ok(outcome) = rx.await
            && let Some(o) = r.as_object_mut()
            && let Some(extra) = outcome.to_json().as_object()
        {
            o.extend(extra.clone());
        }
        Ok(r)
    }

    async fn serve_client<S>(self: Arc<Self>, stream: S, shutdown: mpsc::Sender<()>)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + 'static,
    {
        self.clients.fetch_add(1, Ordering::Relaxed);
        let conn = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let (mut rd, mut wr) = tokio::io::split(stream);
        let (out_tx, mut out_rx) = mpsc::channel::<Arc<Message>>(512);
        let writer = tokio::task::spawn_local(async move {
            while let Some(m) = out_rx.recv().await {
                if wire::write(&mut wr, &m).await.is_err() {
                    break;
                }
            }
        });
        let mut subscription: Option<(tokio::task::JoinHandle<()>, bool)> = None;
        // Read on a task of its own, so the connection closing is seen while a request runs: a
        // killed CLI's `scroll --until` or `type` then stops at its next swipe or key instead of
        // going on for nobody (`Interrupt`, PITFALLS #85). Requests still run one at a time, in order.
        let left = Interrupt::default();
        let (in_tx, mut in_rx) = mpsc::channel::<Message>(64);
        let reader = {
            let left = left.clone();
            tokio::task::spawn_local(async move {
                while let Ok(Some(msg)) = wire::read(&mut rd).await {
                    if in_tx.send(msg).await.is_err() {
                        break;
                    }
                }
                left.raise();
            })
        };
        while let Some(msg) = in_rx.recv().await {
            let Message::Json(v) = msg else { continue };
            let req: Request = match serde_json::from_value(v) {
                Ok(r) => Request { conn, left: left.clone(), ..r },
                Err(e) => {
                    let _ = out_tx.send(Arc::new(Message::Json(json!({ "ok": false, "error": format!("bad request: {e}") })))).await;
                    continue;
                }
            };
            if req.cmd == "touch" {
                devicesteer_core::trace::line("recv", format_args!("{conn}"));
            }
            let result = match req.cmd.as_str() {
                "ping" => Ok(json!({ "udid": self.udid, "pid": std::process::id() })),
                "subscribe" => {
                    let frames = req.args.get("frames").and_then(|v| v.as_bool()).unwrap_or(false);
                    if let Some((task, had_frames)) = subscription.take() {
                        task.abort();
                        // A viewer that stops watching the screen but stays attached (for settings
                        // and the session panel) was the last one: the stream stops, as it would on
                        // disconnect, instead of running for nobody.
                        if had_frames && self.frame_subscribers.fetch_sub(1, Ordering::Relaxed) == 1 && !frames {
                            let mut dev = self.device.lock().await;
                            let _ = self.sync_video(&mut dev).await;
                        }
                    }
                    let mut rx = self.events.subscribe();
                    let tx = out_tx.clone();
                    let task = tokio::spawn(async move {
                        loop {
                            match rx.recv().await {
                                Ok(m) => {
                                    if !frames && matches!(*m, Message::Frame { .. }) {
                                        continue;
                                    }
                                    // A slow client loses messages rather than holding up others.
                                    if tx.try_send(m).is_err() && tx.is_closed() {
                                        break;
                                    }
                                }
                                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(_) => break,
                            }
                        }
                    });
                    subscription = Some((task, frames));
                    let ev = self.control.lock().unwrap().event();
                    let _ = out_tx.send(Arc::new(Message::Json(ev))).await;
                    if let Some(ev) = self.recording_event() {
                        let _ = out_tx.send(Arc::new(Message::Json(ev))).await;
                    }
                    if frames {
                        let first = self.frame_subscribers.fetch_add(1, Ordering::Relaxed) == 0;
                        let mut dev = self.device.lock().await;
                        let had_stream = dev.frames.is_some();
                        let mut synced = self.sync_video(&mut dev).await;
                        // A tunnel that died while nobody watched (Wi-Fi, the device asleep) is
                        // still cached: drop it and open a new one, as device commands do, or
                        // every viewer that attaches gets the same error.
                        if let Err(e) = &synced
                            && is_connection_error(e)
                        {
                            let why = anyhow!("{e:#}");
                            self.forget(&mut dev, &why).await;
                            synced = self.sync_video(&mut dev).await;
                        }
                        drop(dev);
                        match synced {
                            Err(e) => Err(e),
                            Ok(()) if had_stream || !first => {
                                let config = self.config.lock().unwrap().clone();
                                if let Some(c) = config {
                                    let _ = out_tx.send(Arc::new(Message::Json(c))).await;
                                }
                                self.fresh_keyframe().await
                            }
                            Ok(()) => Ok(json!({ "keyframe": "stream start" })),
                        }
                    } else {
                        Ok(json!({ "subscribed": true }))
                    }
                }
                "control" => match serde_json::from_value::<ControlAction>(req.args.get("action").cloned().unwrap_or_default()) {
                    Ok(action) => {
                        let applied = self.control.lock().unwrap().apply(action);
                        match applied {
                            Ok(losing) => {
                                // Whoever lost the screen lifts their finger: the human on handing
                                // back, the agent when the human takes over or stops it.
                                if let Some(losing) = losing {
                                    let mut dev = self.device.lock().await;
                                    self.lift_touch(&mut dev, |t| t.source == losing, "control changed").await;
                                    self.release_keys(&mut dev, |k| k.source == losing, "control changed").await;
                                }
                                self.emit_control();
                                // After the control event: a viewer that saw its keyboard go
                                // while it still had the device would ask for it again.
                                if let Some(losing) = losing {
                                    let mut dev = self.device.lock().await;
                                    self.drop_held_keyboard(&mut dev, |_, s| s == losing, "control changed").await;
                                    // Taken over or stopped: the agent's input stream goes (a
                                    // viewer that watches keeps its own).
                                    if losing == Source::Agent {
                                        self.release_media(&mut dev, "the agent lost the device").await;
                                    }
                                }
                                Ok(self.control.lock().unwrap().event())
                            }
                            Err(e) => Err(anyhow!(e)),
                        }
                    }
                    Err(_) => Err(anyhow!("control action is one of take_over, hand_back, done, stop")),
                },
                "session" => self.session_cmd(&req).await,
                "screenshot" => self.screenshot(&req).await,
                "wait" => self.wait_cmd(&req).await,
                "scroll" => self.scroll_cmd(&req).await,
                // Boxed: installing holds a large future (it overflowed the stack inline).
                "app_list" | "app_terminate" | "app_install" | "app_uninstall" | "app_files_list" | "app_files_pull" | "app_files_push"
                | "app_crashes_list" | "app_crashes_pull" => {
                    Box::pin(self.app_cmd(&req)).await
                }
                cmd if SETTLE_COMMANDS.contains(&cmd) && req.args.get("settle").and_then(Value::as_bool) == Some(true) => {
                    self.input_then_settle(&req).await
                }
                "shutdown" => {
                    let _ = shutdown.send(()).await;
                    Ok(json!({ "stopping": true }))
                }
                _ => self.device_op(&req).await,
            };
            let reply = match result {
                Ok(r) => json!({ "id": req.id, "ok": true, "result": r }),
                Err(e) => json!({ "id": req.id, "ok": false, "error": format!("{e:#}") }),
            };
            if out_tx.send(Arc::new(Message::Json(reply))).await.is_err() {
                break;
            }
        }
        {
            let mut dev = self.device.lock().await;
            self.lift_touch(&mut dev, |t| t.conn == conn, "its client disconnected").await;
            self.release_keys(&mut dev, |k| k.conn == conn, "its client disconnected").await;
            self.drop_held_keyboard(&mut dev, |c, _| c == conn, "its client disconnected").await;
        }
        if let Some((task, frames)) = subscription.take() {
            task.abort();
            if frames && self.frame_subscribers.fetch_sub(1, Ordering::Relaxed) == 1 {
                let mut dev = self.device.lock().await;
                let _ = self.sync_video(&mut dev).await;
            }
        }
        reader.abort();
        drop(out_tx);
        let _ = writer.await;
        self.clients.fetch_sub(1, Ordering::Relaxed);
        *self.last_client.lock().unwrap() = Instant::now();
    }

    async fn close(&self) {
        let mut dev = self.device.lock().await;
        if let Some(rec) = dev.recording.take() {
            let _ = rec.stop.send(());
            let _ = rec.done.await;
        }
        dev.log = None;
        dev.frames = None;
        dev.display_watch = None;
        if let Some(mut c) = dev.controller.take() {
            let _ = tokio::time::timeout(Duration::from_secs(6), c.close()).await;
        }
    }
}

/// Runs the daemon for `udid` until it is idle for long enough, told to stop, or interrupted.
///
/// It runs on a runtime of its own with one thread: device work is serialized anyway, and the
/// futures over the tunnel hold references across awaits that rustc can't prove `Send` for every
/// lifetime, so client tasks are spawned locally.
pub fn run_blocking(udid: &str) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, run(udid))
}

async fn run(udid: &str) -> Result<()> {
    let listener = transport::Listener::bind(udid).await?;
    let daemon = Daemon::new(udid.to_string());
    let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(4);
    tokio::task::spawn_local(daemon.clone().housekeeping(shutdown_tx.clone()));
    tokio::task::spawn_local(daemon.clone().touch_tick());
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    tracing::info!("daemon for {udid} listening");
    loop {
        tokio::select! {
            conn = listener.accept() => match conn {
                Ok(stream) => {
                    tokio::task::spawn_local(daemon.clone().serve_client(stream, shutdown_tx.clone()));
                }
                Err(e) => tracing::warn!("accept failed: {e:#}"),
            },
            _ = shutdown_rx.recv() => break,
            _ = &mut ctrl_c => break,
        }
    }
    // The viewer's sidebar would keep showing a session of a daemon that is gone.
    if daemon.announced.lock().unwrap().take().is_some() {
        viewer::tell(udid, None).await;
    }
    daemon.close().await;
    listener.remove();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_swipes_against_the_direction_inside_the_screen() {
        let screen = (400.0, 1000.0);
        assert_eq!(scroll_swipe("down", screen, None).unwrap(), ((200.0, 700.0), (200.0, 300.0)));
        assert_eq!(scroll_swipe("up", screen, None).unwrap(), ((200.0, 300.0), (200.0, 700.0)));
        assert_eq!(scroll_swipe("right", screen, None).unwrap(), ((320.0, 500.0), (80.0, 500.0)));
        // Near the bottom edge: both ends stay 10% inside the screen.
        assert_eq!(scroll_swipe("down", screen, Some((200.0, 850.0))).unwrap(), ((200.0, 900.0), (200.0, 650.0)));
        assert!(scroll_swipe("down", screen, Some((200.0, 990.0))).is_ok());
        assert!(scroll_swipe("sideways", screen, None).is_err());
    }

    /// What the viewer showed after Wi-Fi dropped, and the forms the other calls take.
    const SEEN: &str = r#"com.apple.coredevice.configuration connection failed (connection error: Socket(Custom { kind: NetworkUnreachable, error: "adapter closed" }))"#;

    #[test]
    fn a_closed_adapter_is_a_connection_error_and_a_closed_tunnel() {
        let e = anyhow!(SEEN);
        assert!(is_connection_error(&e) && is_closed_tunnel(&e));
        let e = anyhow!("{}", r#"display info connection failed (connection error: Socket(Custom { kind: BrokenPipe, error: "adapter closed" }))"#);
        assert!(is_closed_tunnel(&e));
        let e = anyhow!("UDP bind on the tunnel failed (tunnel closed)").context("starting the media session");
        assert!(is_closed_tunnel(&e));
        // Context added on the way up keeps it recognisable.
        let e = anyhow!(SEEN).context("reading appearance");
        assert!(is_closed_tunnel(&e));
    }

    #[test]
    fn a_stall_is_a_connection_error_but_not_a_closed_tunnel() {
        let e = anyhow!("display info connection timed out after 10s (connection stalled)");
        assert!(is_connection_error(&e));
        assert!(!is_closed_tunnel(&e));
        assert!(!is_connection_error(&anyhow!("the device did not answer appearance (3 tries); run the command again")));
    }

    #[test]
    fn reads_and_repeatable_changes_run_again_on_a_new_tunnel() {
        let none = json!({});
        for cmd in ["settings", "settings_set", "ui", "display", "status", "clipboard_get", "keyboard_status", "launch"] {
            assert!(retried_on_new_tunnel(cmd, &none), "{cmd}");
        }
        assert!(!retried_on_new_tunnel("launch", &json!({ "relaunch": true })));
        for cmd in ["tap", "swipe", "pinch", "button", "touch", "key", "type", "paste", "keyboard", "record_start", "record_stop"] {
            assert!(!retried_on_new_tunnel(cmd, &none), "{cmd}");
        }
    }
}

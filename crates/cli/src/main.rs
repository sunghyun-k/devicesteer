//! `devicesteer`: command-line access to a connected iPhone or iPad.
//!
//! Output is JSON on stdout (except `skill`, which prints the agent guide as Markdown). Errors go
//! to stderr as `{"error": "..."}` with exit code 1.

use std::{path::PathBuf, time::Duration};

mod record;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use devicesteer_core::{
    Button, Controller, Edge, MediaMode, Motion, Session, Setting, TAP_HOLD, Via,
    ax::{BuildOptions, Screen},
    list_devices,
};
use devicesteer_daemon::{Client, Source};
use serde_json::json;

#[derive(Parser)]
#[command(name = "devicesteer", version, about = "Operate a real iPhone or iPad over USB or Wi-Fi")]
struct Cli {
    #[command(subcommand)]
    command: Command,
    /// Print each element of a screen reading (`ui`, `wait`, `--settle`) as a JSON object with
    /// every field, instead of one line per element.
    #[arg(long, global = true)]
    objects: bool,
}

#[derive(clap::Args)]
struct Target {
    /// Device to use. Required when more than one device is connected.
    #[arg(long, global = true)]
    udid: Option<String>,
    /// Talk to the device directly instead of through its daemon (slower: a new tunnel and
    /// media session per command, and the viewer doesn't see the input).
    #[arg(long, global = true)]
    no_daemon: bool,
    /// The agent session the command belongs to (printed by `session start`).
    #[arg(long, global = true, env = "DEVICESTEER_SESSION")]
    session: Option<String>,
}

impl Target {
    async fn client(&self) -> Result<Client> {
        Ok(Client::connect(self.udid.as_deref(), Source::Agent).await?.with_session(self.session.clone()))
    }
}

/// What an input does, in 3 to 6 words, shown next to it in the viewer.
#[derive(clap::Args)]
struct Label {
    /// What this input does, in 3 to 6 words ("open the Wi-Fi settings"). The viewer shows it next
    /// to the touch, so the person watching knows what the agent is doing.
    #[arg(long)]
    label: Option<String>,
}

/// Wait for the screen after the input.
#[derive(clap::Args)]
struct Settle {
    /// After the input, wait until the screen has changed and holds still (up to about 5 s), and
    /// add that reading to the result as `ui`, with `settle` saying whether it changed and settled.
    /// Its refs are the ones the next `tap` takes. Needs the daemon.
    #[arg(long)]
    settle: bool,
}

impl Settle {
    fn check_daemon(&self, no_daemon: bool) -> Result<()> {
        if self.settle && no_daemon {
            anyhow::bail!("--settle needs the daemon; leave out --no-daemon, or run `ui` after the input");
        }
        Ok(())
    }
}

#[derive(Subcommand)]
enum Command {
    /// List connected devices (usbmuxd, USB and Wi-Fi).
    Devices,
    /// Open a tunnel and list the services the device advertises over RSD.
    Services {
        #[command(flatten)]
        target: Target,
    },
    /// Capture the screen as an 8-bit PNG.
    Screenshot {
        #[command(flatten)]
        target: Target,
        /// Where to write the PNG.
        #[arg(short, long, default_value = "screenshot.png")]
        output: PathBuf,
        /// Panel to capture (a display `uniqueId`); defaults to the panel in use (a foldable's inner
        /// or cover panel, whichever is active).
        #[arg(long)]
        display: Option<String>,
        /// Keep the PNG as the device sent it: 16 bits per channel on wide-colour screens, about
        /// ten times larger.
        #[arg(long)]
        raw: bool,
    },
    /// Show the display in use: size in points, scale, rotation.
    Display {
        #[command(flatten)]
        target: Target,
    },
    /// Read the screen's accessibility tree: elements with role, label, value, frame and an
    /// `@eN` ref that `tap` takes until the next `ui`.
    Ui {
        #[command(flatten)]
        target: Target,
        /// Also list containers with nothing to read and elements outside the screen.
        #[arg(long)]
        all: bool,
        /// Wait for the second pass, which adds accessibility identifiers (slower).
        #[arg(long)]
        full: bool,
    },
    /// Read the screen until something happens, then print that reading as `ui` does (its refs
    /// are the ones `tap` takes): `--text` until an element with that text in its label or value
    /// is on screen, `--gone` until none is, `--changed` until the screen differs from the last
    /// `ui` and holds still; with none of these, until two readings in a row agree. Fails after
    /// --timeout.
    Wait {
        #[command(flatten)]
        target: Target,
        /// Until an element whose label or value contains this (ignoring case) is on screen.
        #[arg(long, conflicts_with_all = ["gone", "changed"])]
        text: Option<String>,
        /// Until no element's label or value contains this.
        #[arg(long, conflicts_with = "changed")]
        gone: Option<String>,
        /// Until the screen differs from the last `ui` reading, then holds still.
        #[arg(long)]
        changed: bool,
        /// Give up after this many seconds (at most 120).
        #[arg(long, default_value_t = 10.0)]
        timeout: f64,
        /// Read with accessibility identifiers (slower), as `ui --full`.
        #[arg(long)]
        full: bool,
    },
    /// Read the screen and check its controls for accessibility problems: touch targets under
    /// 44x44 points, controls with no label, and controls of one role sharing a label. Prints the
    /// reading as `ui` does, with `audit` (`findings`: check, ref, detail). Findings are prompts
    /// for the app's developer, not failures; it changes nothing on the device.
    Audit {
        #[command(flatten)]
        target: Target,
        /// Also list containers with nothing to read and elements outside the screen.
        #[arg(long)]
        all: bool,
    },
    /// Scroll to bring content in a direction into view: `down` shows what is further down (the
    /// finger moves up). Each step is a placed swipe through the middle of the screen (or `--at`),
    /// followed by a reading once the screen holds still; prints that reading as `ui` does, with
    /// `scroll` (`swipes`, `movement`: moved, at_edge or none). With `--until`, keeps scrolling
    /// until an element whose label or value contains the text is on screen, and fails when the
    /// list ends first.
    Scroll {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        label: Label,
        /// Where the content you want is: up, down, left or right.
        direction: String,
        /// Scroll until an element whose label or value contains this (ignoring case) is on screen.
        #[arg(long)]
        until: Option<String>,
        /// The most swipes to make (default 1, or 8 with --until; at most 30).
        #[arg(long)]
        max: Option<u32>,
        /// Swipe through this point (`x,y`, screen points) instead of the middle of the screen:
        /// inside the list to scroll, when it doesn't fill the screen.
        #[arg(long)]
        at: Option<String>,
        /// Read with accessibility identifiers (slower), as `ui --full`.
        #[arg(long)]
        full: bool,
    },
    /// Tap a point (`x,y` in screen points), an element by `@eN` ref from the last `ui`, or an
    /// element by its label (read fresh; exact match first, then a unique substring). A ref is
    /// refused once the screen turned or a foldable switched screens since that `ui`.
    Tap {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        label: Label,
        #[command(flatten)]
        settle: Settle,
        /// `x,y`, `@eN`, or a label.
        at: String,
        /// Hold the finger down this long, in milliseconds (a long press: 600 or more opens
        /// context menus). At most 10000. Default: a plain tap's 50.
        #[arg(long)]
        hold: Option<u64>,
        /// Tap this many times in quick succession: 2 is a double tap. At most 3.
        #[arg(long, default_value_t = 1)]
        count: u32,
        /// Tap with this many fingers at once (1 to 5), in a row 40 points apart centered on the
        /// point.
        #[arg(long, default_value_t = 1)]
        fingers: usize,
    },
    /// Drag one finger from `x,y` to `x,y` (points).
    Swipe {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        label: Label,
        #[command(flatten)]
        settle: Settle,
        from: String,
        to: String,
        /// How long the drag takes, in milliseconds.
        #[arg(long, default_value_t = 300)]
        duration: u64,
        /// Slow to a stop before lifting, so content moves by the finger's distance and stays
        /// (a scroll step). Without it the content keeps coasting.
        #[arg(long)]
        place: bool,
        /// Send it as a system swipe in from this screen edge (top, left, bottom, right): home,
        /// Control Center, Notification Center, back. Experimental: if the device takes no edge
        /// gesture, it goes as a plain swipe and the result says `"via": "touchscreen"`.
        #[arg(long, conflicts_with = "place")]
        edge: Option<String>,
    },
    /// Two fingers around a point (`x,y`, `@eN` or a label): pinch to zoom (`--scale`) and turn
    /// (`--rotate`). The fingers go down side by side and lift at rest, so the content stays.
    Pinch {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        label: Label,
        /// The center: `x,y`, `@eN`, or a label.
        at: String,
        /// How far apart the fingers end, as a multiple of where they start: above 1 zooms in,
        /// below 1 zooms out (0.1 to 10).
        #[arg(long, default_value_t = 1.0)]
        scale: f64,
        /// How far the fingers turn, in degrees, clockwise (negative: counter-clockwise).
        #[arg(long, default_value_t = 0.0, allow_negative_numbers = true)]
        rotate: f64,
        /// How far apart the fingers start, in points. Default: 100, or 200 when zooming out.
        #[arg(long)]
        distance: Option<f64>,
        /// How long the fingers move, in milliseconds (100 to 5000).
        #[arg(long, default_value_t = 500)]
        duration: u64,
        #[command(flatten)]
        settle: Settle,
    },
    /// Type text into the focused field: Latin, digits, symbols and Hangul, whatever language the
    /// on-screen keyboard shows. The keys go through a temporary hardware keyboard and the field
    /// is checked once at the end; if it doesn't match, the text is typed again on the on-screen
    /// keys (the result says so). Fails without typing when no field has the keyboard.
    Type {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        label: Label,
        text: String,
        /// Press Return after the text.
        #[arg(long)]
        enter: bool,
        /// Send the keys without looking at the screen first (no focus check, no check of the
        /// result).
        #[arg(long)]
        force: bool,
        /// `stream` (default): all keys at once through a temporary hardware keyboard, checked
        /// once at the end. `tap`: slower, checks each script and taps the on-screen keys where
        /// the HID keys type the other one.
        #[arg(long, value_parser = ["stream", "tap"], default_value = "stream")]
        method: String,
    },
    /// Paste text through the device clipboard (for emoji and other characters `type` can't
    /// send). The clipboard's contents are saved first and put back after the paste; they are
    /// never printed. The device may ask the user to allow the paste: never allow it for them.
    Paste {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        label: Label,
        /// The text to paste.
        #[arg(required_unless_present_any = ["file", "restore"])]
        text: Option<String>,
        /// Paste this UTF-8 file's contents instead (keeps the text out of the command line).
        #[arg(long, conflicts_with_all = ["text", "restore"])]
        file: Option<PathBuf>,
        /// Put back the clipboard contents a paste kept because the device asked to allow it.
        #[arg(long)]
        restore: bool,
        /// Paste even if no field seems to have the keyboard.
        #[arg(long)]
        force: bool,
    },
    /// The device clipboard on its own, with no paste. `set` replaces it with text (the user's
    /// next paste inserts it; iOS may ask them to allow that). `get --out FILE` writes the text it
    /// holds to FILE and prints only its kind and length. Only when the user asks: it is theirs.
    Clipboard {
        #[command(flatten)]
        target: Target,
        #[command(subcommand)]
        action: ClipboardAction,
    },
    /// The hardware keyboard: `connect` attaches one the device takes for a real keyboard (the
    /// on-screen keyboard hides; keys follow the device's input source, ctrl+space switches it),
    /// `disconnect` removes it (the on-screen keyboard comes back), `status` tells. `type` works
    /// either way.
    Keyboard {
        #[command(flatten)]
        target: Target,
        #[arg(value_parser = ["connect", "disconnect", "status"], default_value = "status")]
        action: String,
    },
    /// Press a key: return, backspace (also `delete`), forward_delete, tab, escape, up, down, left,
    /// right, home, end, pageup, pagedown, space, a single character, or a combination joined
    /// with + such as cmd+a, cmd+c, cmd+v, cmd+z, cmd+shift+z, shift+tab, ctrl+space (next
    /// input source).
    Key {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        label: Label,
        #[command(flatten)]
        settle: Settle,
        name: String,
    },
    /// Launch an app by bundle id, such as com.apple.calculator.
    Launch {
        #[command(flatten)]
        target: Target,
        bundle_id: String,
        /// Kill the running instance first.
        #[arg(long)]
        relaunch: bool,
        #[command(flatten)]
        settle: Settle,
    },
    /// Installed apps: `list` them, `install` a build, `uninstall` one, or `terminate` a running
    /// one. Install, uninstall and terminate change the user's device: only for an app the user
    /// named.
    App {
        #[command(flatten)]
        target: Target,
        #[command(subcommand)]
        action: AppAction,
    },
    /// Press a hardware button: home, lock, volume_up, volume_down, or eject (with a hardware
    /// keyboard connected, shows or hides the on-screen keyboard).
    Button {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        label: Label,
        #[command(flatten)]
        settle: Settle,
        name: String,
    },
    /// Record the screen to an MP4 (the device's HEVC stream, not re-encoded).
    Record {
        #[command(flatten)]
        target: Target,
        #[command(subcommand)]
        action: RecordAction,
    },
    /// The per-device daemon the other commands go through. Without an action it runs in the
    /// foreground (commands start it on demand, so this is rarely needed).
    Daemon {
        #[command(flatten)]
        target: Target,
        #[command(subcommand)]
        action: Option<DaemonAction>,
    },
    /// Print the daemon's events as JSON lines: control (who drives), input (gestures with their
    /// points), config and, with --frames, one line per video frame.
    Events {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        frames: bool,
        /// Stop after this many seconds.
        #[arg(long)]
        seconds: Option<f64>,
    },
    /// The device's settings: appearance, text size, Liquid Glass, accessibility switches,
    /// VoiceOver and the simulated location. Without an action, prints the current values; items
    /// the device can't read are null and listed in `unsupported`.
    Settings {
        #[command(flatten)]
        target: Target,
        #[command(subcommand)]
        action: Option<SettingsAction>,
    },
    /// Turn the device a quarter turn left (counter-clockwise) or right, as if the person turned
    /// it; `restore` undoes the turns `rotate` made. Without a direction, prints how far `rotate`
    /// has turned it and the screen's orientation.
    Rotate {
        #[command(flatten)]
        target: Target,
        /// left, right or restore.
        direction: Option<String>,
        #[command(flatten)]
        settle: Settle,
    },
    /// The device's log, for the developer of the app under test: a capture of the named
    /// processes' or apps' entries, kept in the daemon's memory (never on disk) and read with a
    /// cursor. It holds private data: name only the app you are working on.
    Syslog {
        #[command(flatten)]
        target: Target,
        #[command(subcommand)]
        action: SyslogAction,
    },
    /// An agent session: one per goal and device. The viewer shows it, and the person watching
    /// can take over or stop it. `start` prints the id the other commands take with --session.
    Session {
        #[command(flatten)]
        target: Target,
        #[command(subcommand)]
        action: SessionAction,
    },
    /// Make a device ready without Xcode: trust this computer, Developer Mode, the Developer Disk
    /// Image. Without an action, does every step that isn't done, waiting for the user where the
    /// device needs them. Prints the state afterwards with `next`; progress goes to stderr as JSON
    /// lines.
    Setup {
        #[command(flatten)]
        target: Target,
        #[command(subcommand)]
        action: Option<SetupAction>,
        /// How long to wait for the user at a step that needs them (tap Trust, turn on Developer
        /// Mode and restart), in seconds. 0 with `developer-mode`: show the switch and return.
        #[arg(long, global = true, default_value_t = 180)]
        wait: u64,
        /// A folder with a personalized Developer Disk Image (BuildManifest.plist and the files it
        /// names, such as Xcode's iOS_DDI/Restore) to use instead of Xcode's copy or the download.
        /// Also `DEVICESTEER_DDI`.
        #[arg(long, global = true)]
        ddi: Option<PathBuf>,
    },
    /// Print the guide for agents that matches this version of DeviceSteer (Markdown).
    Skill,
    /// Set up this computer for agents, as the app's Settings › Agents does: the `devicesteer`
    /// command in ~/.local/bin and the DeviceSteer skill in coding agents' skill folders, as links
    /// into the installed app (so they update with it). Run the CLI inside the installed app.
    /// Without an action, prints what is set up.
    Agents {
        #[command(subcommand)]
        action: Option<AgentsAction>,
    },
    /// Screen-sharing media streams on the device.
    Media {
        #[command(flatten)]
        target: Target,
        #[command(subcommand)]
        action: MediaAction,
    },
}

#[derive(Subcommand)]
enum AgentsAction {
    /// What is set up, and which agents were found. Reads only; changes nothing.
    Status,
    /// Link the command and the skill. Without ids, the command and the skill for every agent
    /// found on this computer. Something at a path that isn't DeviceSteer's is left alone and
    /// listed in `skipped`, unless --replace.
    Install {
        /// `cli`, `claude`, `agents` (Codex, Gemini CLI, OpenCode and others), `cursor`, `copilot`.
        ids: Vec<String>,
        /// Replace what isn't DeviceSteer's: a link elsewhere is removed, a file or folder is
        /// moved aside to `<name>.backup-<seconds>`.
        #[arg(long)]
        replace: bool,
    },
    /// Remove DeviceSteer's links. Without ids, all of them. Leaves anything that isn't ours.
    Uninstall { ids: Vec<String> },
}

#[derive(Subcommand)]
enum SetupAction {
    /// Which steps are done and what to do next. Reads only; changes nothing.
    Status,
    /// Pair over USB: the device asks "Trust This Computer?"; the user taps Trust and enters the
    /// passcode. Waits for them up to --wait.
    Trust,
    /// Show the Developer Mode switch in Settings > Privacy & Security, then wait (up to --wait)
    /// while the user turns it on, the device restarts and they confirm with the passcode.
    DeveloperMode,
    /// Mount the personalized Developer Disk Image (Apple signs it for this device). A device
    /// newer than the image gets its Cryptex1 variant, installed through cryptexd. A restart can
    /// unmount it. No action on the device.
    DiskImage,
    /// Pair a device over Wi-Fi, without a cable (iOS 27 and later). This computer offers itself
    /// as "DeviceSteer"; the user picks it on the device (Settings > Privacy & Security > Developer
    /// Mode > Pair with "DeviceSteer"), enters the device's passcode, then the 6-digit code this
    /// prints in a progress line (`code`). Waits up to --wait for each.
    Wifi,
    /// Forget this computer's Wi-Fi pairing with --udid. The device keeps its side until the user
    /// removes it there.
    Forget,
}

#[derive(Subcommand)]
enum DaemonAction {
    /// The daemon's state: connection, media streams, control, recording, clients.
    Status,
    /// Stop the daemon (it stops its media streams first).
    Stop,
}

#[derive(Subcommand)]
enum SessionAction {
    /// Start a session for one goal, named after it ("turn on dark mode"). Refused while another
    /// session uses the device.
    Start {
        name: String,
        /// Keep the device from locking itself while you drive it: a harmless HID press when
        /// nothing reached it for 15 s, only while the device says it is unlocked, and never while
        /// the user has it. For long goals with pauses between inputs.
        #[arg(long)]
        keep_awake: bool,
    },
    /// Hand the device to the user, saying what they should do ("enter the passcode"). Input is
    /// refused until they press Done in the viewer or you run `session resume`.
    Handoff {
        #[arg(long)]
        reason: String,
    },
    /// Take the device back after a handoff, or after the user handed it back.
    Resume,
    /// End the session. With --force, end whichever session uses the device (for the user, when
    /// its agent is gone).
    Finish {
        #[arg(long)]
        force: bool,
    },
    /// The session's state: owner (agent, delegated_to_user, user, finished), handoff reason,
    /// time left before it expires, whether the device is `locked` (null: it doesn't say). Without
    /// --session, the session using the device.
    Status,
}

#[derive(Subcommand)]
enum AppAction {
    /// The apps the user or a developer installed, by name, with each one's bundle id, version and,
    /// while it runs, its pid. `--all` adds the apps that came with iOS.
    List {
        #[arg(long)]
        all: bool,
    },
    /// Install an .ipa or a built .app folder (a development build installs only on devices its
    /// provisioning profile lists). An installed app with the same bundle id is replaced and keeps
    /// its data. Can take minutes over Wi-Fi.
    Install { path: PathBuf },
    /// Remove an app the user or a developer installed, with its data. Only when the user asked.
    Uninstall { bundle_id: String },
    /// Stop a running app at once, as swiping it away in the app switcher does.
    Terminate { bundle_id: String },
    /// An app's files: its container (Documents, Library, tmp) for a development build, or the
    /// Documents folder an app shares. For the app the user is developing.
    Files {
        #[command(subcommand)]
        action: FilesAction,
    },
    /// An app's crash reports (and its hang and resource reports). Only the named app's reports
    /// are read.
    Crashes {
        #[command(subcommand)]
        action: CrashesAction,
    },
}

#[derive(Subcommand)]
enum CrashesAction {
    /// The app's reports, newest first (at most 50): time, version, kind, exception, file name.
    List { bundle_id: String },
    /// Copy one report (an .ips file, JSON) to this computer.
    Pull {
        bundle_id: String,
        /// The report's name, from `list`.
        name: String,
        #[arg(long, short)]
        out: PathBuf,
    },
}

#[derive(Subcommand)]
enum FilesAction {
    /// The entries of a folder in the container (default: its top), with kind, size and change time.
    List { bundle_id: String, path: Option<String> },
    /// Copy a file or folder from the container to this computer.
    Pull {
        bundle_id: String,
        /// In the container, such as /Documents/data.json or /Library/Preferences.
        path: String,
        /// Where it goes here; a folder is copied with its contents into this folder.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Copy a file or folder from this computer into the container, replacing files of the same
    /// name. Changes the app's data: only when the user asked.
    Push {
        bundle_id: String,
        local: PathBuf,
        /// Where it goes in the container, such as /Documents/data.json.
        path: String,
    },
}

#[derive(Subcommand)]
enum ClipboardAction {
    /// Replace the clipboard with text, without pasting it.
    Set {
        #[arg(required_unless_present = "file")]
        text: Option<String>,
        /// Use this UTF-8 file's contents instead (keeps the text out of the command line).
        #[arg(long, conflicts_with = "text")]
        file: Option<PathBuf>,
    },
    /// Write the clipboard's text to a file; prints its kind (text, image, empty, other) and length.
    Get {
        /// Where the text goes. It is never printed.
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Subcommand)]
enum RecordAction {
    /// Start recording in the background; `record stop` ends it.
    Start {
        #[arg(short, long, default_value = "recording.mp4")]
        output: PathBuf,
    },
    /// Stop the background recording and print its summary.
    Stop,
    /// Record in the foreground until `seconds` pass, Ctrl-C, or `record stop`.
    Run {
        #[arg(short, long, default_value = "recording.mp4")]
        output: PathBuf,
        #[arg(long)]
        seconds: Option<f64>,
    },
}

#[derive(Subcommand)]
enum SyslogAction {
    /// Start a capture. Name whose entries to keep: --process, --app or --pid (one is required).
    Start {
        /// An executable's file name, such as `Example` (not the display name or a path).
        /// Repeat for more.
        #[arg(long)]
        process: Vec<String>,
        /// An installed app's bundle id: its executable and its extensions. Repeat for more.
        #[arg(long)]
        app: Vec<String>,
        /// Only this process id; the device then sends nothing else.
        #[arg(long)]
        pid: Option<u32>,
        /// The lowest level kept: debug, info, notice, error or fault (default: every level).
        #[arg(long)]
        level: Option<String>,
    },
    /// Print kept entries newer than --after (a `seq` or the last `cursor`), oldest first.
    Read {
        /// Return entries after this seq; pass the previous result's `cursor`.
        #[arg(long, default_value_t = 0)]
        after: u64,
        /// Only entries whose message contains this text (case ignored).
        #[arg(long)]
        contains: Option<String>,
        /// At most this many entries (1 to 1000).
        #[arg(long, default_value_t = 100)]
        max: u64,
    },
    /// What the capture received and keeps.
    Status,
    /// End the capture and drop what it kept.
    Stop,
}

#[derive(Subcommand)]
enum SettingsAction {
    /// Change one item and print the values after it: `appearance dark|light`,
    /// `text-size xs|s|m|l|xl|xxl|xxxl|ax1..ax5`, `liquid-glass <0..1>`,
    /// `reduce-motion|increase-contrast|show-borders|reduce-transparency|voiceover on|off`,
    /// `location set <latitude> <longitude>`, `location clear`. A simulated location stays until
    /// cleared.
    Set {
        name: String,
        #[arg(required = true, num_args = 1.., allow_hyphen_values = true)]
        value: Vec<String>,
    },
}

#[derive(Subcommand)]
enum MediaAction {
    /// The device's media server status (all clients' streams).
    Status,
    /// Start an input-only media session, report its numbers after `seconds`, and stop it.
    Probe {
        #[arg(long, default_value_t = 3)]
        seconds: u64,
        /// Also start the video stream.
        #[arg(long)]
        video: bool,
    },
    /// Give the device its camera and on-screen keyboard back: stop the daemon's media session
    /// unless the viewer shows the screen or a recording runs, and the streams killed DeviceSteer
    /// processes left running.
    Release,
}

/// The stack for the thread that runs commands, and for the runtime's workers.
///
/// The async state machines for the tunnel and its services are large, much larger in debug
/// builds, and `block_on` polls them on the calling thread. That fits in the 8 MiB main thread of
/// macOS and Linux but overflows Windows' 1 MiB one (0xC00000FD on every device command). A
/// thread of our own gets the same room everywhere, without a linker flag that only covers the
/// main thread and only for builds that pass it.
///
/// Debug builds get more: the daemon polls every task on this one thread (a `LocalSet` on a
/// current-thread runtime), and an unoptimized `ui` request overflowed 8 MiB there. The size is
/// only reserved address space; pages are committed as the stack grows.
const STACK_SIZE: usize = if cfg!(debug_assertions) { 64 } else { 8 } * 1024 * 1024;

fn main() {
    let cli = Cli::parse();
    if let Command::Skill = cli.command {
        print!("{}", skill_guide());
        return;
    }
    let commands = std::thread::Builder::new()
        .name("devicesteer".into())
        .stack_size(STACK_SIZE)
        .spawn(move || run_command(cli))
        .expect("a thread for the command");
    if commands.join().is_err() {
        // The panic message is already on stderr.
        std::process::exit(101);
    }
}

fn run_command(cli: Cli) {
    // The daemon runs on a runtime of its own (see `devicesteer_daemon::run_blocking`).
    if let Command::Daemon { target, action: None } = &cli.command {
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_env("DEVICESTEER_LOG")
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
            )
            .with_writer(std::io::stderr)
            .init();
        let r = tokio::runtime::Runtime::new()
            .map_err(anyhow::Error::from)
            .and_then(|rt| rt.block_on(devicesteer_core::resolve_udid(target.udid.as_deref())))
            .and_then(|udid| devicesteer_daemon::run_blocking(&udid));
        if let Err(e) = r {
            eprintln!("{}", json!({ "error": format!("{e:#}") }));
            std::process::exit(1);
        }
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(STACK_SIZE)
        .build()
        .expect("a tokio runtime");
    let objects = cli.objects;
    match rt.block_on(run(cli.command)) {
        Ok(mut value) => {
            if !objects {
                compact_readings(&mut value);
            }
            println!("{}", serde_json::to_string_pretty(&value).unwrap())
        }
        Err(e) => {
            eprintln!("{}", json!({ "error": format!("{e:#}") }));
            std::process::exit(1);
        }
    }
}

/// Turns every screen reading in a result (`ui`, `wait`, the `ui` an input's `--settle` adds, the
/// `element` a tap hit) into one line per element (`Element::line`). Readings are what an agent
/// reads most, and as objects they cost several times as much.
fn compact_readings(v: &mut serde_json::Value) {
    use devicesteer_core::ax::Element;
    let Some(obj) = v.as_object_mut() else { return };
    let with_pid = obj.get("apps").and_then(|a| a.as_array()).is_some_and(|a| a.len() > 1);
    if let Some(serde_json::Value::Array(items)) = obj.get_mut("elements") {
        for item in items.iter_mut() {
            if let Ok(e) = serde_json::from_value::<Element>(item.clone()) {
                *item = json!(e.line(with_pid));
            }
        }
    }
    if let Some(item) = obj.get_mut("element")
        && let Ok(e) = serde_json::from_value::<Element>(item.clone())
    {
        *item = json!(e.line(false));
    }
    for child in obj.values_mut() {
        if child.is_object() {
            compact_readings(child);
        }
    }
}

async fn run(command: Command) -> Result<serde_json::Value> {
    Ok(match command {
        Command::Skill => unreachable!("handled in main"),
        Command::Agents { action } => agents(action)?,
        Command::Session { target, action } => {
            let client = target.client().await?;
            let args = match action {
                SessionAction::Start { name, keep_awake } => json!({ "action": "start", "name": name, "keep_awake": keep_awake }),
                SessionAction::Handoff { reason } => json!({ "action": "handoff", "reason": reason }),
                SessionAction::Resume => json!({ "action": "resume" }),
                SessionAction::Finish { force } => json!({ "action": "finish", "force": force }),
                SessionAction::Status => json!({ "action": "status" }),
            };
            let started = args["action"] == "start";
            let mut v = client.request("session", args).await?;
            if started && let Some(id) = v["id"].as_str().map(str::to_string) {
                // What the daemon did about the viewer (notified it, opened it, or why not).
                let viewer = v.as_object_mut().and_then(|o| o.remove("viewer"));
                let note = v.as_object_mut().and_then(|o| o.remove("note"));
                let locked = v.as_object_mut().and_then(|o| o.remove("locked"));
                v = json!({
                    "session": v.clone(),
                    "next": format!("pass --session {id} with every command of this goal (or export DEVICESTEER_SESSION={id}), and run `devicesteer session finish --session {id}` when the goal is done"),
                });
                if let Some(viewer) = viewer {
                    v["viewer"] = viewer;
                }
                if let Some(note) = note {
                    v["note"] = note;
                }
                if let Some(locked) = locked {
                    v["locked"] = locked;
                }
            }
            v
        }
        Command::Devices => {
            let list = list_devices().await?;
            let hint = devicesteer_core::missing_device_hint();
            if let Some(note) = list.usbmuxd_missing {
                // Wi-Fi-paired devices still work; USB ones wait for Apple Devices.
                json!({ "devices": list.devices, "note": note })
            } else if list.devices.is_empty() && !hint.is_empty() {
                json!({ "devices": list.devices, "hint": format!("usbmuxd lists no device{hint}") })
            } else {
                json!({ "devices": list.devices })
            }
        }
        Command::Setup { target, action, wait, ddi } => {
            use devicesteer_core::setup;
            let udid = target.udid.as_deref();
            let wait_for = Duration::from_secs(wait);
            // Progress goes to stderr, one JSON object per line, so stdout stays one result.
            let progress: setup::ProgressFn = std::sync::Arc::new(|p: setup::Progress| {
                eprintln!("{}", json!({ "progress": p }));
            });
            let status = match action {
                Some(SetupAction::Status) => setup::status(udid).await?,
                Some(SetupAction::Trust) => setup::trust(udid, wait_for, progress).await?,
                Some(SetupAction::DeveloperMode) => {
                    setup::developer_mode(udid, (wait > 0).then_some(wait_for), progress).await?
                }
                Some(SetupAction::DiskImage) => setup::disk_image(udid, ddi.as_deref(), progress).await?,
                Some(SetupAction::Wifi) => setup::pair_wifi(wait_for, progress).await?,
                Some(SetupAction::Forget) => {
                    let u = udid.context("pass --udid with the device whose Wi-Fi pairing to forget")?;
                    return Ok(json!({ "udid": u, "forgot": setup::forget_wifi(u)? }));
                }
                None => setup::run(udid, wait_for, ddi.as_deref(), progress).await?,
            };
            serde_json::to_value(status)?
        }
        Command::Services { target } => {
            let session = Session::open(target.udid.as_deref()).await?;
            json!({
                "udid": session.udid,
                "transport": session.transport,
                "services": session.services(),
            })
        }
        Command::Screenshot { target, output, display, raw } if !target.no_daemon => {
            // The daemon writes the file: the PNG doesn't cross the socket, and its tunnel is
            // already open (a new one over Wi-Fi took 0.3 s, plus discovery; PITFALLS #63).
            let path = std::path::absolute(&output)
                .with_context(|| format!("could not resolve {}", output.display()))?;
            let args = json!({ "path": path, "display": display, "raw": raw });
            match target.client().await?.request("screenshot", args).await {
                // A daemon started by an older version (the viewer's) doesn't take it yet.
                Err(e) if format!("{e:#}").contains("unknown command `screenshot`") => {
                    screenshot_direct(target.udid.as_deref(), &output, display.as_deref(), raw).await?
                }
                r => r?,
            }
        }
        Command::Screenshot { target, output, display, raw } => {
            screenshot_direct(target.udid.as_deref(), &output, display.as_deref(), raw).await?
        }
        Command::Display { target } => {
            let mut session = Session::open(target.udid.as_deref()).await?;
            let d = session.display().await?;
            json!({ "udid": session.udid, "display": d, "screen": d.size(), "orientation": d.orientation() })
        }
        Command::Daemon { target, action } => match action {
            Some(DaemonAction::Status) => target.client().await?.request("status", json!({})).await?,
            Some(DaemonAction::Stop) => target.client().await?.request("shutdown", json!({})).await?,
            None => unreachable!("handled in main"),
        },
        Command::Events { target, frames, seconds } => {
            let mut client = target.client().await?;
            let mut events = client.take_events().context("events already taken")?;
            let began = std::time::Instant::now();
            let sub = client.request("subscribe", json!({ "frames": frames })).await?;
            println!("{}", json!({ "subscribed": sub, "ms": began.elapsed().as_millis() as u64 }));
            let deadline = seconds.map(|s| began + Duration::from_secs_f64(s));
            let (mut n, mut bytes) = (0u64, 0u64);
            loop {
                let left = deadline.map(|d| d.saturating_duration_since(std::time::Instant::now()));
                let next = match left {
                    Some(l) => match tokio::time::timeout(l, events.recv()).await {
                        Ok(m) => m,
                        Err(_) => break,
                    },
                    None => events.recv().await,
                };
                let Some(m) = next else { break };
                let at = began.elapsed().as_millis() as u64;
                match m {
                    devicesteer_daemon::wire::Message::Json(mut v) => {
                        v["t_ms"] = json!(at);
                        if let Some(d) = v.get_mut("description") {
                            *d = json!("<hvcC>");
                        }
                        println!("{v}");
                    }
                    devicesteer_daemon::wire::Message::Frame { mut header, data } => {
                        n += 1;
                        bytes += data.len() as u64;
                        header["bytes"] = json!(data.len());
                        header["t_ms"] = json!(at);
                        println!("{header}");
                    }
                }
            }
            json!({ "frames": n, "bytes": bytes, "seconds": began.elapsed().as_secs_f64() })
        }
        Command::Ui { target, all, full } if !target.no_daemon => {
            target.client().await?.request("ui", json!({ "all": all, "full": full })).await?
        }
        Command::Wait { target, text, gone, changed, timeout, full } => {
            if target.no_daemon {
                anyhow::bail!("wait needs the daemon; leave out --no-daemon");
            }
            let args = json!({ "text": text, "gone": gone, "changed": changed, "timeout": timeout, "full": full });
            target.client().await?.request("wait", args).await?
        }
        Command::Audit { target, all } => {
            // Identifiers don't change what the checks find, so the quicker reading will do.
            let mut v = Box::pin(run(Command::Ui { target, all, full: false })).await?;
            let screen: devicesteer_core::ax::Screen = serde_json::from_value(v.clone())?;
            let findings = screen.audit();
            v["audit"] = json!({
                "findings": findings,
                "note": "advisory: look at each finding in the app (a small target may sit in a larger hit area); nothing on the device was changed",
            });
            v
        }
        Command::Scroll { target, label, direction, until, max, at, full } => {
            if target.no_daemon {
                anyhow::bail!("scroll needs the daemon; leave out --no-daemon");
            }
            let at = at.as_deref().map(parse_point).transpose()?.map(|(x, y)| [x, y]);
            let args = json!({ "direction": direction, "until": until, "max": max, "at": at, "full": full, "label": label.label });
            target.client().await?.request("scroll", args).await?
        }
        Command::Tap { target, at, label, hold, count, fingers, settle } if !target.no_daemon => {
            let mut args = target_args(&at);
            args["label"] = json!(label.label);
            args["hold_ms"] = json!(hold);
            args["count"] = json!(count);
            args["fingers"] = json!(fingers);
            args["settle"] = json!(settle.settle);
            target.client().await?.request("tap", args).await?
        }
        Command::Swipe { target, from, to, duration, place, edge, label, settle } if !target.no_daemon => {
            let (from, to) = (parse_point(&from)?, parse_point(&to)?);
            let edge = edge.as_deref().map(Edge::parse).transpose()?;
            let args = json!({ "from": [from.0, from.1], "to": [to.0, to.1], "duration_ms": duration, "place": place, "edge": edge, "label": label.label, "settle": settle.settle });
            target.client().await?.request("swipe", args).await?
        }
        Command::Pinch { target, at, label, scale, rotate, distance, duration, settle } if !target.no_daemon => {
            let mut args = target_args(&at);
            args["label"] = json!(label.label);
            args["scale"] = json!(scale);
            args["rotate"] = json!(rotate);
            args["distance"] = json!(distance);
            args["duration_ms"] = json!(duration);
            args["settle"] = json!(settle.settle);
            target.client().await?.request("pinch", args).await?
        }
        Command::Button { target, name, label, settle } if !target.no_daemon => {
            target.client().await?.request("button", json!({ "name": name, "label": label.label, "settle": settle.settle })).await?
        }
        Command::Type { target, text, label, enter, force, method } => {
            let args = json!({ "text": text, "enter": enter, "force": force, "method": method, "label": label.label });
            target.client().await?.request("type", args).await?
        }
        Command::Paste { target, text, file, restore, force, label } => {
            let args = if restore {
                json!({ "restore": true })
            } else {
                let text = match file {
                    Some(f) => std::fs::read_to_string(&f).with_context(|| format!("could not read {}", f.display()))?,
                    None => text.unwrap_or_default(),
                };
                json!({ "text": text, "force": force, "label": label.label })
            };
            target.client().await?.request("paste", args).await?
        }
        Command::Clipboard { target, action: ClipboardAction::Set { text, file } } => {
            let text = match file {
                Some(f) => std::fs::read_to_string(&f).with_context(|| format!("could not read {}", f.display()))?,
                None => text.unwrap_or_default(),
            };
            target.client().await?.request("clipboard_set", json!({ "text": text })).await?
        }
        Command::Clipboard { target, action: ClipboardAction::Get { out } } => {
            let mut r = target.client().await?.request("clipboard_get", json!({})).await?;
            // The contents go to the file, never to stdout.
            if let Some(text) = r.as_object_mut().and_then(|o| o.remove("text")) {
                let text = text.as_str().unwrap_or_default();
                std::fs::write(&out, text).with_context(|| format!("could not write {}", out.display()))?;
                r["out"] = json!(out);
            }
            r
        }
        Command::Keyboard { target, action } => {
            target.client().await?.request(&format!("keyboard_{action}"), json!({})).await?
        }
        Command::Key { target, name, label, settle } => {
            target.client().await?.request("key", json!({ "name": name, "label": label.label, "settle": settle.settle })).await?
        }
        Command::Launch { target, bundle_id, relaunch, settle } if !target.no_daemon => {
            let args = json!({ "bundle_id": bundle_id, "relaunch": relaunch, "settle": settle.settle });
            target.client().await?.request("launch", args).await?
        }
        Command::App { target, action } if !target.no_daemon => {
            let (cmd, args) = match action {
                AppAction::List { all } => ("app_list", json!({ "all": all })),
                // The daemon may run from another folder.
                AppAction::Install { path } => ("app_install", json!({ "path": std::path::absolute(&path)? })),
                AppAction::Uninstall { bundle_id } => ("app_uninstall", json!({ "bundle_id": bundle_id })),
                AppAction::Terminate { bundle_id } => ("app_terminate", json!({ "bundle_id": bundle_id })),
                AppAction::Crashes { action: CrashesAction::List { bundle_id } } => ("app_crashes_list", json!({ "bundle_id": bundle_id })),
                AppAction::Crashes { action: CrashesAction::Pull { bundle_id, name, out } } => {
                    ("app_crashes_pull", json!({ "bundle_id": bundle_id, "name": name, "local": std::path::absolute(&out)? }))
                }
                AppAction::Files { action: FilesAction::List { bundle_id, path } } => {
                    ("app_files_list", json!({ "bundle_id": bundle_id, "path": path }))
                }
                AppAction::Files { action: FilesAction::Pull { bundle_id, path, out } } => {
                    ("app_files_pull", json!({ "bundle_id": bundle_id, "path": path, "local": std::path::absolute(&out)? }))
                }
                AppAction::Files { action: FilesAction::Push { bundle_id, local, path } } => {
                    ("app_files_push", json!({ "bundle_id": bundle_id, "path": path, "local": std::path::absolute(&local)? }))
                }
            };
            target.client().await?.request(cmd, args).await?
        }
        Command::App { target, action } => {
            let session = Session::open(target.udid.as_deref()).await?;
            let mut apps = session.apps();
            match action {
                AppAction::List { all } => json!({ "apps": apps.list(all).await? }),
                AppAction::Install { path } => json!({ "installed": apps.install(&path).await? }),
                AppAction::Uninstall { bundle_id } => json!({ "uninstalled": apps.uninstall(&bundle_id).await? }),
                AppAction::Terminate { bundle_id } => {
                    let pids = apps.terminate(&bundle_id).await?;
                    json!({ "terminated": bundle_id, "was_running": !pids.is_empty(), "pids": pids })
                }
                AppAction::Crashes { action: CrashesAction::List { bundle_id } } => json!({ "reports": apps.crashes(&bundle_id).await? }),
                AppAction::Crashes { action: CrashesAction::Pull { bundle_id, name, out } } => {
                    json!({ "report": apps.pull_crash(&bundle_id, &name, &out).await?, "local": out })
                }
                AppAction::Files { action: FilesAction::List { bundle_id, path } } => {
                    let (scope, path, entries) = apps.list_files(&bundle_id, path.as_deref().unwrap_or("/")).await?;
                    json!({ "scope": scope, "path": path, "entries": entries })
                }
                AppAction::Files { action: FilesAction::Pull { bundle_id, path, out } } => {
                    let (scope, path, done) = apps.pull_files(&bundle_id, &path, &out).await?;
                    json!({ "scope": scope, "path": path, "local": out, "files": done.files, "bytes": done.bytes })
                }
                AppAction::Files { action: FilesAction::Push { bundle_id, local, path } } => {
                    let (scope, path, done) = apps.push_files(&bundle_id, &local, &path).await?;
                    json!({ "scope": scope, "path": path, "local": local, "files": done.files, "bytes": done.bytes })
                }
            }
        }
        Command::Record { target, action: RecordAction::Start { output } } if !target.no_daemon => {
            let path = std::path::absolute(&output)?;
            target.client().await?.request("record_start", json!({ "path": path })).await?
        }
        Command::Record { target, action: RecordAction::Stop } if !target.no_daemon => {
            target.client().await?.request("record_stop", json!({})).await?
        }
        Command::Rotate { target, direction, settle } => match direction {
            Some(d) => target.client().await?.request("rotate", json!({ "direction": d, "settle": settle.settle })).await?,
            None if settle.settle => anyhow::bail!("--settle goes with a direction: rotate left, right or restore"),
            None => target.client().await?.request("rotate_status", json!({})).await?,
        },
        Command::Syslog { target, action } => {
            let (cmd, args) = match action {
                SyslogAction::Start { process, app, pid, level } => {
                    ("syslog_start", json!({ "process": process, "app": app, "pid": pid, "level": level }))
                }
                SyslogAction::Read { after, contains, max } => ("syslog_read", json!({ "after": after, "contains": contains, "max": max })),
                SyslogAction::Status => ("syslog_status", json!({})),
                SyslogAction::Stop => ("syslog_stop", json!({})),
            };
            target.client().await?.request(cmd, args).await?
        }
        Command::Settings { target, action } if !target.no_daemon => match action {
            None => target.client().await?.request("settings", json!({})).await?,
            Some(SettingsAction::Set { name, value }) => {
                Setting::parse(&name, &value)?;
                target.client().await?.request("settings_set", json!({ "name": name, "value": value })).await?
            }
        },
        Command::Settings { target, action } => {
            let mut session = Session::open(target.udid.as_deref()).await?;
            let set = match action {
                Some(SettingsAction::Set { name, value }) => {
                    let setting = Setting::parse(&name, &value)?;
                    session.apply_setting(&setting).await?;
                    Some(setting.name())
                }
                None => None,
            };
            // The same shapes as through the daemon, which also knows the location it set.
            let settings = session.settings().await?;
            match set {
                Some(set) => json!({ "set": set, "settings": settings }),
                None => serde_json::to_value(settings)?,
            }
        }
        Command::Ui { target, all, full } => {
            with_controller(&target, async |c| {
                let began = std::time::Instant::now();
                let screen = c.ui(BuildOptions { all }, full).await?;
                save_refs(&c.session.udid, &screen);
                let orientation = c.display().await?.orientation();
                let mut v = serde_json::to_value(&screen)?;
                v["orientation"] = json!(orientation);
                v["ms"] = json!(began.elapsed().as_millis() as u64);
                Ok(v)
            })
            .await?
        }
        Command::Tap { target, at, hold, count, fingers, settle, .. } => {
            settle.check_daemon(true)?;
            let hold = hold.map_or(TAP_HOLD, Duration::from_millis);
            with_controller(&target, async |c| {
                let (point, element) = resolve_target(c, &at).await?;
                let (sent, points) = c.tap_with(point, fingers, hold, count, |_| {}).await?;
                let mut r = json!({ "tapped": [point.0, point.1], "element": element, "screen": sent.screen, "ms": sent.ms });
                if hold != TAP_HOLD {
                    r["hold_ms"] = json!(hold.as_millis() as u64);
                }
                if count > 1 {
                    r["count"] = json!(count);
                }
                if points.len() > 1 {
                    r["fingers"] = json!(points.iter().map(|p| [p.0, p.1]).collect::<Vec<_>>());
                }
                Ok(r)
            })
            .await?
        }
        Command::Swipe { target, from, to, duration, place, edge, settle, .. } => {
            settle.check_daemon(true)?;
            let (from, to) = (parse_point(&from)?, parse_point(&to)?);
            let motion = if place { Motion::Place } else { Motion::Flick };
            let edge = edge.as_deref().map(Edge::parse).transpose()?;
            with_controller(&target, async |c| {
                let duration = Duration::from_millis(duration);
                Ok(match edge {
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
                })
            })
            .await?
        }
        Command::Pinch { target, at, scale, rotate, distance, duration, settle, .. } => {
            settle.check_daemon(true)?;
            with_controller(&target, async |c| {
                let (center, element) = resolve_target(c, &at).await?;
                let (sent, pinch) = c.pinch(center, scale, rotate, distance, Duration::from_millis(duration), |_| {}).await?;
                let pair = |t: f64| pinch.at(t).map(|p| [p.0, p.1]);
                Ok(json!({
                    "pinched": [center.0, center.1],
                    "element": element,
                    "scale": scale,
                    "rotate": rotate,
                    "from": pair(0.0),
                    "to": pair(1.0),
                    "screen": sent.screen,
                    "ms": sent.ms,
                }))
            })
            .await?
        }
        Command::Launch { target, bundle_id, relaunch, settle } => {
            settle.check_daemon(true)?;
            let mut session = Session::open(target.udid.as_deref()).await?;
            let pid = session.launch(&bundle_id, relaunch).await?;
            json!({ "udid": session.udid, "launched": bundle_id, "pid": pid })
        }
        Command::Button { target, name, settle, .. } => {
            settle.check_daemon(true)?;
            let button = Button::parse(&name)?;
            with_controller(&target, async |c| {
                c.button(button).await?;
                Ok(json!({ "pressed": button }))
            })
            .await?
        }
        Command::Record { target, action } => match action {
            RecordAction::Run { output, seconds } => record::run(target.udid.as_deref(), &output, seconds).await?,
            RecordAction::Start { output } => record::start(target.udid.as_deref(), &output).await?,
            RecordAction::Stop => record::stop(target.udid.as_deref()).await?,
        },
        Command::Media { target, action } => match action {
            MediaAction::Release if target.no_daemon => {
                let session = Session::open(target.udid.as_deref()).await?;
                let stopped = devicesteer_core::stop_leftovers(&session.udid, session.adapter(), session.rsd()).await?;
                json!({ "udid": session.udid, "stopped_leftovers": stopped })
            }
            MediaAction::Release => target.client().await?.request("media_release", json!({})).await?,
            MediaAction::Status => {
                let session = Session::open(target.udid.as_deref()).await?;
                let status = devicesteer_core::server_status(session.adapter(), session.rsd()).await?;
                json!({ "udid": session.udid, "status": plist_to_json(&status) })
            }
            MediaAction::Probe { seconds, video } => {
                let mode = if video { MediaMode::Video } else { MediaMode::InputOnly };
                let session = Session::open(target.udid.as_deref()).await?;
                let mut c = Controller::new(session, mode);
                let began = std::time::Instant::now();
                let r = async {
                    c.ensure_media().await?;
                    let started_ms = began.elapsed().as_millis() as u64;
                    tokio::time::sleep(Duration::from_secs(seconds)).await;
                    let status = c.media_status().await?;
                    Ok::<_, anyhow::Error>(json!({ "started_ms": started_ms, "media": status }))
                }
                .await;
                let closed = c.close().await;
                let mut v = r?;
                closed?;
                v["stopped"] = json!(true);
                v
            }
        },
    })
}

/// `screenshot` on a tunnel of its own, without the daemon.
async fn screenshot_direct(udid: Option<&str>, output: &std::path::Path, display: Option<&str>, raw: bool) -> Result<serde_json::Value> {
    let mut session = Session::open(udid).await?;
    let shot = session.screenshot(display, raw).await?;
    std::fs::write(output, &shot.png).with_context(|| format!("could not write {}", output.display()))?;
    let mut r = serde_json::to_value(&shot)?;
    r["udid"] = json!(session.udid);
    r["transport"] = json!(session.transport);
    r["path"] = json!(output);
    r["bytes"] = json!(shot.png.len());
    Ok(r)
}

/// The agent guide, with the version it belongs to.
fn skill_guide() -> String {
    let v = env!("CARGO_PKG_VERSION");
    format!(
        "[devicesteer:skill] DeviceSteer usage guide v{v}\n\n{}\n[devicesteer:skill] end of guide v{v}\n",
        include_str!("skill.md").trim_end()
    )
}

/// Opens a controller for one command, runs `f`, and always closes it (stopping only our streams).
async fn with_controller(
    target: &Target,
    f: impl AsyncFnOnce(&mut Controller) -> Result<serde_json::Value>,
) -> Result<serde_json::Value> {
    let session = Session::open(target.udid.as_deref()).await?;
    let udid = session.udid.clone();
    let mut c = Controller::new(session, MediaMode::InputOnly);
    let r = f(&mut c).await;
    let closed = c.close().await;
    let mut v = r?;
    closed?;
    v["udid"] = json!(udid);
    Ok(v)
}

/// Where the last `ui` reading's refs are kept between CLI runs. Only refs, roles and frames:
/// labels and values can be personal data and stay out of files.
fn refs_path(udid: &str) -> PathBuf {
    devicesteer_core::paths::state_dir().join(format!("{udid}.refs.json"))
}

fn save_refs(udid: &str, screen: &Screen) {
    let mut slim = screen.clone();
    slim.apps.clear();
    for e in &mut slim.elements {
        e.label = None;
        e.value = None;
        e.identifier = None;
    }
    if let Ok(bytes) = serde_json::to_vec(&slim) {
        let _ = std::fs::write(refs_path(udid), bytes);
    }
}

fn load_refs(udid: &str) -> Result<Screen> {
    let bytes = std::fs::read(refs_path(udid)).context("no earlier `ui` reading to take refs from; run `ui` first")?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// `x,y` in points.
/// A `tap` or `pinch` target for the daemon: `point` for `x,y`, else `target` (`@eN` or a label).
fn target_args(at: &str) -> serde_json::Value {
    match parse_point(at) {
        Ok(p) => json!({ "point": [p.0, p.1] }),
        Err(_) => json!({ "target": at }),
    }
}

/// Where `x,y`, an `@eN` ref saved by the last `ui`, or a label (read now) is, without the daemon.
/// Returns the point and the element (null for a point).
async fn resolve_target(c: &mut Controller, at: &str) -> Result<((f64, f64), serde_json::Value)> {
    if let Ok(p) = parse_point(at) {
        return Ok((p, json!(null)));
    }
    if at.starts_with('@') {
        let saved = load_refs(&c.session.udid)?;
        // Only the size is saved with the refs: a turn or another panel changes it
        // (PITFALLS #79), except a half turn, which the daemon also catches.
        let (w, h) = c.display().await?.size();
        if (saved.width - w).abs() > 0.5 || (saved.height - h).abs() > 0.5 {
            anyhow::bail!(
                "the screen turned or changed size since the `ui` reading that printed {at}, so its refs \
                 point at the wrong places now. Run `ui` again and use a ref it prints"
            );
        }
        let e = saved.find(at).map_err(anyhow::Error::msg)?;
        let point = saved.tap_point(e).context("that element has no frame in screen points (widgets have none); use the point a screenshot shows it at")?;
        return Ok((point, json!({ "ref": e.reference, "role": e.role, "frame": e.frame })));
    }
    let screen = c.ui(BuildOptions::default(), false).await?;
    save_refs(&c.session.udid, &screen);
    let e = screen.find(at).map_err(anyhow::Error::msg)?;
    let point = screen.tap_point(e).context("that element has no frame in screen points (widgets have none); use the point a screenshot shows it at")?;
    Ok((point, serde_json::to_value(e)?))
}

fn parse_point(s: &str) -> Result<(f64, f64)> {
    let (x, y) = s
        .split_once(',')
        .with_context(|| format!("`{s}` is not a point; write it as x,y in screen points, such as 200,400"))?;
    let num = |v: &str| v.trim().parse::<f64>().with_context(|| format!("`{v}` in `{s}` is not a number"));
    Ok((num(x)?, num(y)?))
}

/// A plist value as JSON (data as its length, dates as strings).
fn plist_to_json(v: &plist::Value) -> serde_json::Value {
    use plist::Value as P;
    match v {
        P::Array(a) => a.iter().map(plist_to_json).collect(),
        P::Dictionary(d) => d.iter().map(|(k, v)| (k.clone(), plist_to_json(v))).collect::<serde_json::Map<_, _>>().into(),
        P::Boolean(b) => json!(b),
        P::Data(d) => json!(format!("<{} bytes>", d.len())),
        P::Date(d) => json!(format!("{d:?}")),
        P::Real(r) => json!(r),
        P::Integer(i) => i.as_signed().map(|n| json!(n)).or_else(|| i.as_unsigned().map(|n| json!(n))).unwrap_or(json!(null)),
        P::String(s) => json!(s),
        P::Uid(u) => json!(u.get()),
        _ => json!(null),
    }
}

/// `devicesteer agents`: agent setup from the CLI, through the same code as the app's Settings ›
/// Agents (crates/agents).
fn agents(action: Option<AgentsAction>) -> Result<serde_json::Value> {
    use devicesteer_agents::{Layout, LinkState, Status};
    let layout = Layout::current().context("could not find your home folder")?;
    // The PATH this command runs with; the app checks the login shell's instead.
    let on_path = std::env::var("PATH").ok().map(|p| layout.bin_dir_in(&p));
    let status = layout.status(on_path);
    let items = |st: &Status| std::iter::once(&st.cli).chain(&st.agents).map(|i| (i.id.clone(), i.name.clone(), i.path.clone(), i.detected, i.link.clone())).collect::<Vec<_>>();
    let known: Vec<_> = devicesteer_agents::ids().collect();
    let check = |ids: &[String]| -> Result<()> {
        match ids.iter().find(|id| !known.contains(&id.as_str())) {
            Some(id) => anyhow::bail!("unknown item `{id}`: use one of {}", known.join(", ")),
            None => Ok(()),
        }
    };
    match action.unwrap_or(AgentsAction::Status) {
        AgentsAction::Status => Ok(serde_json::to_value(&status)?),
        AgentsAction::Install { ids, replace } => {
            if let Some(reason) = &status.unavailable {
                anyhow::bail!("{reason} (run the devicesteer inside the installed DeviceSteer.app, for example /Applications/DeviceSteer.app/Contents/MacOS/devicesteer)");
            }
            check(&ids)?;
            let (mut installed, mut skipped, mut notes) = (vec![], vec![], vec![]);
            for (id, name, path, detected, link) in items(&status) {
                let wanted = if ids.is_empty() { id == "cli" || detected } else { ids.contains(&id) };
                if !wanted {
                    continue;
                }
                let already = link == LinkState::Installed;
                match layout.install(&id, replace) {
                    Ok(note) => {
                        installed.push(json!({ "id": id, "name": name, "path": path, "already": already }));
                        notes.extend(note.map(|n| n.message));
                    }
                    Err(error) => skipped.push(json!({ "id": id, "name": name, "path": path, "error": error })),
                }
            }
            let mut v = json!({ "installed": installed, "skipped": skipped, "notes": notes, "on_path": on_path });
            if !skipped.is_empty() {
                v["next"] = json!("something that isn't DeviceSteer's is at a skipped path: ask the user, then rerun with --replace and those ids to replace it (it is moved aside, not deleted)");
            } else if on_path == Some(false) {
                v["next"] = json!("~/.local/bin isn't on PATH: add `export PATH=\"$HOME/.local/bin:$PATH\"` to the shell profile");
            }
            Ok(v)
        }
        AgentsAction::Uninstall { ids } => {
            check(&ids)?;
            let (mut removed, mut kept) = (vec![], vec![]);
            for (id, _, path, _, link) in items(&status) {
                if !(ids.is_empty() && link == LinkState::Installed || ids.contains(&id)) {
                    continue;
                }
                match layout.uninstall(&id) {
                    Ok(()) => removed.push(json!({ "id": id, "path": path })),
                    Err(error) => kept.push(json!({ "id": id, "path": path, "error": error })),
                }
            }
            Ok(json!({ "removed": removed, "kept": kept }))
        }
    }
}

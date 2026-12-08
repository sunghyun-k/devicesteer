//! The device's log stream (os_trace_relay), for developers who want to see what their own app
//! logged after an input.
//!
//! The entry shape, the level order, the app filter by bundle path and the ring buffer with its
//! `seq` cursor are adapted from iphone-cli `src/syslog.rs` (MIT, see THIRD_PARTY_NOTICES.md).
//! Unlike there, nothing is ever written to a file, and a capture must name the processes or apps
//! it keeps: the stream carries every process's log, personal data included (PITFALLS #81).

use std::collections::VecDeque;

use anyhow::{Result, bail};
use idevice::{
    IdeviceError, IdeviceService,
    os_trace_relay::{LogLevel, OsTraceLog, OsTraceRelayClient, OsTraceRelayReceiver},
};
use serde_json::{Value, json};

use crate::{
    Session, Transport,
    devices::{mux_addr, mux_devices, transport_of},
    step,
};

/// Longest message a reading returns.
pub const MESSAGE_CHARS: usize = 500;
/// The buffer keeps at most this many entries, and about [`BUFFER_BYTES`]: the oldest go first.
/// A filtered capture of one app fills it in minutes at the most.
pub const BUFFER_ENTRIES: usize = 20_000;
pub const BUFFER_BYTES: usize = 16 * 1024 * 1024;

/// Severity, lowest first. The device's own codes are not in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Notice,
    Error,
    Fault,
}

impl Level {
    pub fn name(self) -> &'static str {
        match self {
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Notice => "notice",
            Level::Error => "error",
            Level::Fault => "fault",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "debug" => Level::Debug,
            "info" => Level::Info,
            // Apple's tools call this level "default".
            "notice" | "default" => Level::Notice,
            "error" => Level::Error,
            "fault" => Level::Fault,
            other => bail!("unknown log level `{other}`: debug, info, notice, error or fault"),
        })
    }
}

impl From<LogLevel> for Level {
    fn from(level: LogLevel) -> Self {
        match level {
            LogLevel::Debug => Level::Debug,
            LogLevel::Info => Level::Info,
            LogLevel::Notice => Level::Notice,
            LogLevel::Error => Level::Error,
            LogLevel::Fault => Level::Fault,
        }
    }
}

/// One log entry as it is kept. Its `seq` belongs to the buffer, not to it.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// UTC, with microseconds.
    pub time: String,
    pub pid: u32,
    /// The executable's file name, the same across restarts of the app.
    pub process: String,
    /// The library or executable that logged it.
    pub sender: String,
    pub level: Level,
    pub subsystem: Option<String>,
    pub category: Option<String>,
    pub message: String,
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A device path without the `/private` that some answers put in front of `/var`, so paths from
/// installation_proxy and from the log stream compare.
fn plain_path(path: &str) -> &str {
    path.strip_prefix("/private").filter(|p| p.starts_with('/')).unwrap_or(path)
}

impl Entry {
    /// The entry, and the path of the executable that logged it, which only the filter uses.
    pub fn from_log(log: OsTraceLog) -> (Self, String) {
        let (subsystem, category) = match log.label {
            Some(l) => (Some(l.subsystem), Some(l.category)),
            None => (None, None),
        };
        let utc = log.timestamp.and_utc();
        // idevice hands the device's microseconds to a constructor that takes nanoseconds, so the
        // sub-second part it gives back is in microseconds (as iphone-cli found).
        let time = utc_micros(utc.timestamp(), utc.timestamp_subsec_nanos());
        let entry = Entry {
            time,
            pid: log.pid,
            process: file_name(&log.filename).to_string(),
            sender: file_name(&log.image_name).to_string(),
            level: log.level.into(),
            subsystem,
            category,
            message: log.message,
        };
        (entry, log.filename)
    }

    /// The entry as a reading returns it, its message cut at `max_chars`.
    pub fn to_json(&self, seq: u64, max_chars: usize) -> Value {
        let mut v = json!({
            "seq": seq,
            "time": self.time,
            "pid": self.pid,
            "process": self.process,
            "sender": self.sender,
            "level": self.level.name(),
        });
        if let Some(s) = &self.subsystem {
            v["subsystem"] = json!(s);
        }
        if let Some(c) = &self.category {
            v["category"] = json!(c);
        }
        if self.message.len() > max_chars && self.message.chars().count() > max_chars {
            v["message"] = json!(self.message.chars().take(max_chars).collect::<String>());
            v["message_cut"] = json!(true);
        } else {
            v["message"] = json!(self.message);
        }
        v
    }

    /// What the buffer counts against its byte budget: the text, the struct, and an allowance for
    /// the allocations behind it. An estimate, not the allocator's figure.
    fn weight(&self) -> usize {
        const ALLOCATOR_SLACK: usize = 96;
        std::mem::size_of::<Entry>()
            + ALLOCATOR_SLACK
            + self.time.len()
            + self.process.len()
            + self.sender.len()
            + self.subsystem.as_ref().map_or(0, String::len)
            + self.category.as_ref().map_or(0, String::len)
            + self.message.len()
    }
}

/// `secs` since the epoch and `micros`, as `2026-12-08T08:15:42.123456Z`.
fn utc_micros(secs: i64, micros: u32) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:06}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        micros.min(999_999)
    )
}

/// The proleptic Gregorian date of a day count since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// An installed app, by where its bundle lives on the device.
#[derive(Debug, Clone, PartialEq)]
pub struct AppBundle {
    pub bundle_id: String,
    /// The bundle directory (`.../Example.app`), without `/private`.
    pub path: String,
}

impl AppBundle {
    /// `None` when the device gave no absolute path to match against.
    pub fn new(bundle_id: &str, path: &str) -> Option<Self> {
        let path = plain_path(path).trim_end_matches('/');
        path.starts_with('/').then(|| Self { bundle_id: bundle_id.to_string(), path: path.to_string() })
    }

    /// Whether `executable` lies in the bundle: the app's own executable and its extensions, not a
    /// path that only starts with the same letters.
    fn contains(&self, executable: &str) -> bool {
        plain_path(executable).strip_prefix(self.path.as_str()).is_some_and(|rest| rest.starts_with('/'))
    }
}

/// Which entries a capture keeps. It needs a process or an app: the stream has every process's
/// log, and a capture of all of it would hold the person's private data (PITFALLS #81).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Filter {
    /// Executable file names (`Preferences`, not a path).
    pub processes: Vec<String>,
    pub apps: Vec<AppBundle>,
    /// The device sends only this process's entries.
    pub pid: Option<u32>,
    pub min_level: Option<Level>,
}

impl Filter {
    /// Refuses a filter that would keep every process.
    pub fn check(&self) -> Result<()> {
        if self.processes.is_empty() && self.apps.is_empty() && self.pid.is_none() {
            bail!(
                "say whose log to keep with --process <executable name>, --app <bundle id> or --pid: the device's \
                 log has every app's entries, the user's private data included, so a capture of all of it is refused"
            );
        }
        if let Some(p) = self.processes.iter().find(|p| p.is_empty() || p.contains('/')) {
            bail!("--process takes an executable's name such as Preferences, not a path (got `{p}`)");
        }
        Ok(())
    }

    /// `executable` is the logging process's path as the device gave it.
    pub fn keeps(&self, e: &Entry, executable: &str) -> bool {
        let by_name = self.processes.is_empty() && self.apps.is_empty();
        let selected = by_name
            || self.processes.contains(&e.process)
            || self.apps.iter().any(|app| app.contains(executable));
        let pid = self.pid.is_none_or(|p| p == e.pid);
        selected && pid && self.min_level.is_none_or(|min| e.level >= min)
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({});
        if !self.processes.is_empty() {
            v["process"] = json!(self.processes);
        }
        if !self.apps.is_empty() {
            v["app"] = json!(self.apps.iter().map(|a| &a.bundle_id).collect::<Vec<_>>());
        }
        if let Some(pid) = self.pid {
            v["pid"] = json!(pid);
        }
        if let Some(level) = self.min_level {
            v["level"] = json!(level.name());
        }
        v
    }
}

/// The kept entries, newest last. Their seqs run without a gap from the oldest kept to the newest,
/// since only the oldest are evicted, so a seq finds its entry by position.
pub struct Ring {
    entries: VecDeque<Entry>,
    bytes: usize,
    /// The seq of the next entry kept. The first is 1.
    next_seq: u64,
    max_entries: usize,
    max_bytes: usize,
}

/// One reading: the matching entries oldest first, and where to go on.
#[derive(Debug, PartialEq)]
pub struct Page {
    pub entries: Vec<Value>,
    /// Pass it as `after` to the next reading. Everything up to it was returned or didn't match.
    pub cursor: u64,
    /// `max` cut the page short: more matching entries are waiting.
    pub more: bool,
    /// Entries newer than `after` that were evicted before this reading.
    pub dropped: u64,
}

impl Default for Ring {
    fn default() -> Self {
        Self::new(BUFFER_ENTRIES, BUFFER_BYTES)
    }
}

impl Ring {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self { entries: VecDeque::new(), bytes: 0, next_seq: 1, max_entries, max_bytes }
    }

    fn first_seq(&self) -> u64 {
        self.next_seq - self.entries.len() as u64
    }

    fn newest_seq(&self) -> u64 {
        self.next_seq - 1
    }

    /// Keeps an entry, evicting the oldest while over a limit. Returns its seq.
    pub fn push(&mut self, entry: Entry) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.bytes += entry.weight();
        self.entries.push_back(entry);
        while self.entries.len() > self.max_entries || self.bytes > self.max_bytes {
            let Some(old) = self.entries.pop_front() else { break };
            self.bytes = self.bytes.saturating_sub(old.weight());
        }
        seq
    }

    pub fn usage(&self) -> Value {
        let mut v = json!({
            "entries": self.entries.len(),
            "bytes": self.bytes,
            "evicted": self.first_seq() - 1,
        });
        if self.next_seq > 1 {
            v["newest_seq"] = json!(self.newest_seq());
        }
        v
    }

    /// The entries newer than `after` whose message contains `contains` (ignoring case), at most
    /// `max`, oldest first. A cursor means something only in the capture that gave it: seqs start
    /// at 1 again with each capture. One newer than every entry returns nothing and gets the newest
    /// seq back, so it can't run ahead of the buffer.
    pub fn read(&self, after: u64, contains: Option<&str>, max: usize) -> Page {
        let first = self.first_seq();
        let newest = self.newest_seq();
        let next = after.saturating_add(1);
        let skip = usize::try_from(next.saturating_sub(first)).unwrap_or(usize::MAX);
        let needle = contains.map(str::to_lowercase);
        let mut entries = Vec::new();
        let mut last = None;
        let mut more = false;
        for (i, entry) in self.entries.iter().enumerate().skip(skip) {
            if needle.as_deref().is_some_and(|n| !entry.message.to_lowercase().contains(n)) {
                continue;
            }
            if entries.len() == max {
                more = true;
                break;
            }
            let seq = first + i as u64;
            entries.push(entry.to_json(seq, MESSAGE_CHARS));
            last = Some(seq);
        }
        Page {
            entries,
            cursor: if more { last.unwrap_or(after.min(newest)) } else { newest },
            more,
            dropped: first.saturating_sub(next),
        }
    }
}

/// What the stream gave next.
pub enum Next {
    Entry(Entry, String),
    /// An entry the parser couldn't read; the stream goes on after it.
    Unparsed,
}

/// The device's log stream, every process's entries (or one pid's) as they are logged.
pub struct LogStream {
    receiver: OsTraceRelayReceiver,
    pub transport: Transport,
}

impl LogStream {
    /// Opens the stream: through lockdown over USB, through the tunnel's RSD shim over Wi-Fi
    /// (`com.apple.os_trace_relay.shim.remote`), where lockdown isn't there with our own pairing.
    /// `pid` makes the device send only that process's entries.
    pub async fn open(session: &mut Session, pid: Option<u32>) -> Result<Self> {
        let client = match session.transport {
            Transport::Usb => {
                let devices = mux_devices().await?;
                let Some(device) = devices
                    .into_iter()
                    .find(|d| d.udid == session.udid && transport_of(&d.connection_type) == Some(Transport::Usb))
                else {
                    bail!("the device is no longer on USB (connection lost); retry");
                };
                let provider = device.to_provider(mux_addr(), "devicesteer");
                step("os_trace_relay connection", OsTraceRelayClient::connect(&provider)).await?
            }
            Transport::Wifi => session.connect::<OsTraceRelayClient>().await?,
        };
        let receiver = step("log stream start", client.start_trace(pid)).await?;
        Ok(Self { receiver, transport: session.transport })
    }

    /// The next entry. Never put this under a timeout: an entry is several reads, and stopping
    /// between them would leave the stream in the middle of one.
    pub async fn next(&mut self) -> Result<Next> {
        match self.receiver.next().await {
            Ok(log) => {
                let (entry, executable) = Entry::from_log(log);
                Ok(Next::Entry(entry, executable))
            }
            // The library reads a whole entry before parsing it, so one it can't parse costs only
            // that entry. A missing leading byte means the stream lost its place.
            Err(IdeviceError::UnexpectedResponse(m)) if !m.contains("leading byte") => Ok(Next::Unparsed),
            Err(e) => bail!("the log stream ended (connection error: {e:?})"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(process: &str, level: Level, message: &str) -> Entry {
        Entry {
            time: "2026-01-01T00:00:00.000000Z".into(),
            pid: 42,
            process: process.into(),
            sender: process.into(),
            level,
            subsystem: None,
            category: None,
            message: message.into(),
        }
    }

    #[test]
    fn formats_utc_with_microseconds() {
        assert_eq!(utc_micros(0, 0), "1970-01-01T00:00:00.000000Z");
        assert_eq!(utc_micros(1_796_717_742, 123_456), "2026-12-08T08:15:42.123456Z");
        assert_eq!(utc_micros(951_782_400, 1), "2000-02-29T00:00:00.000001Z");
    }

    #[test]
    fn a_filter_without_a_process_is_refused() {
        assert!(Filter::default().check().is_err());
        assert!(Filter { min_level: Some(Level::Error), ..Default::default() }.check().is_err());
        assert!(Filter { processes: vec!["a/b".into()], ..Default::default() }.check().is_err());
        assert!(Filter { processes: vec!["Example".into()], ..Default::default() }.check().is_ok());
        assert!(Filter { pid: Some(7), ..Default::default() }.check().is_ok());
    }

    #[test]
    fn keeps_the_named_process_and_the_apps_bundle() {
        let app = AppBundle::new("com.example.app", "/private/var/containers/Bundle/Application/X/Example.app").unwrap();
        let f = Filter { processes: vec!["Other".into()], apps: vec![app], ..Default::default() };
        let e = entry("Example", Level::Info, "hi");
        assert!(f.keeps(&e, "/var/containers/Bundle/Application/X/Example.app/Example"));
        assert!(f.keeps(&e, "/private/var/containers/Bundle/Application/X/Example.app/PlugIns/W.appex/W"));
        assert!(!f.keeps(&e, "/var/containers/Bundle/Application/X/Example.apple/Example"));
        assert!(f.keeps(&entry("Other", Level::Info, ""), "/usr/bin/Other"));
        assert!(!f.keeps(&entry("Third", Level::Info, ""), "/usr/bin/Third"));
        let errors = Filter { processes: vec!["Other".into()], min_level: Some(Level::Error), ..Default::default() };
        assert!(!errors.keeps(&entry("Other", Level::Notice, ""), "/usr/bin/Other"));
        assert!(errors.keeps(&entry("Other", Level::Fault, ""), "/usr/bin/Other"));
    }

    #[test]
    fn reads_from_a_cursor_and_counts_what_was_evicted() {
        let mut ring = Ring::new(3, usize::MAX);
        for m in ["a", "b", "c", "d", "e"] {
            ring.push(entry("P", Level::Info, m));
        }
        // Kept: 3 (c), 4 (d), 5 (e).
        let page = ring.read(0, None, 10);
        assert_eq!(page.dropped, 2);
        assert_eq!(page.cursor, 5);
        assert_eq!(page.entries.len(), 3);
        assert_eq!(page.entries[0]["seq"], 3);
        let page = ring.read(3, None, 1);
        assert_eq!((page.entries[0]["message"].as_str(), page.cursor, page.more), (Some("d"), 4, true));
        let page = ring.read(4, Some("E"), 10);
        assert_eq!((page.entries.len(), page.cursor, page.more), (1, 5, false));
        let page = ring.read(99, None, 10);
        assert_eq!((page.entries.len(), page.cursor, page.dropped), (0, 5, 0));
    }

    #[test]
    fn cuts_long_messages() {
        let long = "x".repeat(MESSAGE_CHARS + 5);
        let v = entry("P", Level::Info, &long).to_json(1, MESSAGE_CHARS);
        assert_eq!(v["message"].as_str().map(str::len), Some(MESSAGE_CHARS));
        assert_eq!(v["message_cut"], true);
    }
}

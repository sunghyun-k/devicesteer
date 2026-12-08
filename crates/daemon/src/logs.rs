//! `syslog`: one capture of the device's log at a time, kept in the daemon's memory so an agent can
//! read what an app logged after an input. Never written to disk (PITFALLS #81).
//!
//! The stream is read by a task of its own that never takes the device lock, so commands go on
//! while it runs. Entries that pass the filter go into a ring buffer (`devicesteer_core::syslog`)
//! and get a `seq`; `read` returns what is newer than a `seq` the agent already has. The capture
//! ends with `stop`, when the agent session it was started in ends, or when the daemon exits.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use devicesteer_core::{
    Transport,
    syslog::{Entry, Filter, LogStream, Next, Ring},
};
use serde_json::{Value, json};

/// Longest page a `read` returns, and its default.
pub const MAX_READ: usize = 1000;
pub const DEFAULT_READ: usize = 100;
/// After this long with nothing received at all, the report says why that can be.
const SILENT_HINT_AFTER: Duration = Duration::from_secs(5);

/// What the reading task and the commands share.
struct Live {
    ring: Ring,
    filter: Filter,
    /// Entries the device sent, kept or not.
    seen: u64,
    kept: u64,
    /// Entries the parser couldn't read; the stream goes on after them.
    unparsed: u64,
    ended: Option<String>,
}

impl Live {
    fn take(&mut self, entry: Entry, executable: &str) {
        if self.ended.is_some() {
            return;
        }
        self.seen += 1;
        if self.filter.keeps(&entry, executable) {
            self.ring.push(entry);
            self.kept += 1;
        }
    }

    fn end(&mut self, reason: &str) {
        if self.ended.is_none() {
            self.ended = Some(reason.to_string());
        }
    }
}

pub struct Capture {
    live: Arc<Mutex<Live>>,
    task: tokio::task::JoinHandle<()>,
    started: Instant,
    transport: Transport,
    /// The agent session it was started in: it ends with that session.
    pub session: Option<String>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn pump(mut stream: LogStream, live: Arc<Mutex<Live>>) {
    let reason = loop {
        match stream.next().await {
            Ok(Next::Entry(entry, executable)) => live.lock().unwrap().take(entry, &executable),
            Ok(Next::Unparsed) => live.lock().unwrap().unparsed += 1,
            Err(e) => break format!("{e:#}"),
        }
    };
    tracing::info!("log capture ended: {reason}");
    live.lock().unwrap().end(&reason);
}

impl Capture {
    pub fn start(stream: LogStream, filter: Filter, session: Option<String>) -> Self {
        let transport = stream.transport;
        let live = Arc::new(Mutex::new(Live { ring: Ring::default(), filter, seen: 0, kept: 0, unparsed: 0, ended: None }));
        let task = tokio::task::spawn_local(pump(stream, live.clone()));
        Self { live, task, started: Instant::now(), transport, session }
    }

    /// Ends it now; what it kept stays readable until it is dropped.
    pub fn end(&self, reason: &str) {
        self.task.abort();
        self.live.lock().unwrap().end(reason);
    }

    /// A task that stopped without saying why panicked in the parser.
    fn check(&self) {
        if self.task.is_finished() {
            self.live.lock().unwrap().end("the log reader stopped unexpectedly");
        }
    }

    pub fn is_running(&self) -> bool {
        self.check();
        self.live.lock().unwrap().ended.is_none()
    }

    fn state(live: &Live, out: &mut Value) {
        out["state"] = json!(if live.ended.is_none() { "running" } else { "ended" });
        if let Some(reason) = &live.ended {
            out["ended_reason"] = json!(reason);
        }
    }

    fn hint_if_silent(&self, live: &Live, out: &mut Value) {
        if live.ended.is_some() || self.started.elapsed() < SILENT_HINT_AFTER {
            return;
        }
        if live.seen == 0 && live.filter.pid.is_none() {
            // iphone-cli saw this; not yet seen here (PITFALLS #81).
            out["hint"] = json!(
                "the device has sent no log entry yet. Right after an earlier capture's connection was dropped it \
                 may start only about 30 s later; read again in a while"
            );
        } else if live.kept == 0 {
            out["hint"] = json!(
                "nothing matched the filter yet: the process may not have logged, or its executable has another name \
                 (`process` is the executable's file name, not the app's display name; `--app <bundle id>` matches \
                 the app and its extensions)"
            );
        }
    }

    /// `status`, and the start of the other results.
    pub fn report(&self) -> Value {
        self.check();
        let live = self.live.lock().unwrap();
        let mut out = json!({
            "filter": live.filter.to_json(),
            "transport": self.transport,
            "seconds": self.started.elapsed().as_secs(),
            "seen": live.seen,
            "kept": live.kept,
            "unparsed": live.unparsed,
            "buffer": live.ring.usage(),
        });
        Self::state(&live, &mut out);
        self.hint_if_silent(&live, &mut out);
        out
    }

    /// `read`: the entries after `after` whose message contains `contains`, at most `max`.
    pub fn read(&self, after: u64, contains: Option<&str>, max: usize) -> Value {
        self.check();
        let live = self.live.lock().unwrap();
        let page = live.ring.read(after, contains, max);
        let mut out = json!({
            "count": page.entries.len(),
            "entries": page.entries,
            "cursor": page.cursor,
            "more": page.more,
            "dropped": page.dropped,
        });
        Self::state(&live, &mut out);
        self.hint_if_silent(&live, &mut out);
        out
    }
}

//! Engine tests against a fake transport (no processes, no GPUI).

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use std::rc::Rc;

use anyhow::Result;
use futures::channel::oneshot;
use futures::io::{AsyncRead, AsyncWrite};
use serde_json::{Value, json};

use super::actions::PendingStop;
use super::open::Body;
use super::{
    Action, Engine, EngineHandle, Event, Method, Reply, SessionHeader, StateFile, View, patch,
};
use crate::agent::{Answer, PendingRequest, RequestScan};
use crate::driver::{ConnState, NoticeLevel};
use crate::pi::rpc::Line;
use crate::screen::{Screen, parse_screenshot};
use crate::transport::{
    Attachment, LogStream, RemoteHost, RunSpec, SessionInfo, SessionRef, SessionState,
    SessionStatus, SharedTransport, Transport, parse_list,
};
use crate::ui::action::{self as ui_action, Resolved};
use crate::ui::path::Scope;
use crate::ui::script::Script;
use crate::ui::{ActionProp, Node, NodeKind};
use crate::update::Update;

const LIST_FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/babysit-list-all-hosts.json");
const ALL_KINDS: &[u8] = include_bytes!("../../tests/fixtures/babysit-list-all-kinds.json");

#[derive(Default)]
struct Log {
    /// The hosts of `babysit events` calls (with `events_live`).
    events: Vec<String>,
    /// The scopes of those calls, in the same order.
    event_scopes: Vec<crate::transport::SessionScope>,
    attaches: Vec<SessionRef>,
    /// The offset of each attach.
    attach_since: Vec<u64>,
    /// `log` calls: session and offset.
    logs: Vec<(SessionRef, u64)>,
    /// Whether each `log` call follows the output.
    follows: Vec<bool>,
    screenshots: Vec<SessionRef>,
    runs: Vec<RunSpec>,
    kills: Vec<SessionRef>,
    /// `set_title` calls.
    titles: Vec<(SessionRef, Option<String>)>,
    /// The hosts' labels (`babysit host-label`).
    labels: std::collections::BTreeMap<String, String>,
    lists: usize,
    /// `babysit list` calls for every session (no `--recent`).
    full_lists: usize,
    statuses: usize,
    /// Commands written to each session, in order.
    writes: Vec<(SessionRef, Value)>,
}

/// A transport without processes and without `babysit events` (every
/// host's list is polled). Attachments read a session's `outputs` from
/// their offset (none by default) and then wait for more, which never
/// comes; one past the end of the outputs ends at once, as babysit's does.
/// Their writes are recorded (or fail while `fail_writes` is set) and `open` counts
/// attachments and log streams not yet dropped. `babysit log` reads a
/// session's `outputs` (empty by default) and then, when following, waits
/// forever. `babysit status` says what the row's babysit `state` says (as
/// babysit 0.21.0 does: `running` for a dead session).
#[derive(Clone)]
struct Fake {
    log: Arc<Mutex<Log>>,
    open: Arc<AtomicUsize>,
    rows: Arc<Mutex<Vec<SessionInfo>>>,
    /// Rows only a host's full list has: sessions that ended before the
    /// `--recent` window.
    old_rows: Arc<Mutex<Vec<SessionInfo>>>,
    outputs: Arc<Mutex<std::collections::HashMap<SessionRef, Vec<u8>>>>,
    /// Remote hosts (`babysit hosts`).
    hosts: Arc<Mutex<Vec<String>>>,
    /// The hosts of `hosts` that `babysit hosts` reports offline (the
    /// others online).
    offline: Arc<Mutex<Vec<String>>>,
    /// Writes of commands of this `type` fail (as all do while
    /// `fail_writes` is set).
    fail_type: Arc<Mutex<Option<String>>>,
    /// This machine's tailnet host (`babysit tailnet status`).
    this_host: Arc<Mutex<Option<String>>>,
    fail_writes: Arc<AtomicBool>,
    /// `babysit events` starts and ends at once, before `hello` (an older
    /// babysit), instead of failing to start.
    events_eof: Arc<AtomicBool>,
    /// `babysit log` without `--follow` (reading earlier output) waits
    /// forever instead of reading.
    hold_reads: Arc<AtomicBool>,
    /// Attachments answer the status commands (`get_state`,
    /// `get_session_stats`) as pi does, after the session's output.
    answer_sync: Arc<AtomicBool>,
    /// `babysit list` fails on every host (the network is down).
    fail_lists: Arc<AtomicBool>,
    /// `babysit list` for every session (no `--recent`) fails.
    fail_full_lists: Arc<AtomicBool>,
    /// `babysit events` works as babysit's does: `hello`, a snapshot of
    /// the host's rows in its scope (only those that have not ended,
    /// unless it holds the ended rows), then nothing more.
    events_live: Arc<AtomicBool>,
    /// `babysit list` with `--recent` (the ended rows) waits while set.
    hold_lists: Arc<AtomicBool>,
    /// With `events_live`, streams started while set say nothing until
    /// [`Fake::release_events`].
    hold_events: Arc<AtomicBool>,
    /// With `events_live`, the streams of these hosts end at once, before
    /// `hello` (the host cannot be reached).
    fail_events: Arc<Mutex<Vec<String>>>,
    held_events: Arc<Mutex<Vec<HeldStream>>>,
    /// `babysit send --key`: how the next calls go, and what it recorded.
    keyed: Arc<Mutex<Keyed>>,
    /// The answers of this many next `babysit run` calls are lost.
    lose_runs: Arc<AtomicUsize>,
    /// `babysit host-label` reads answer, while set, only once it is
    /// cleared, with the label they read when they were called.
    hold_label_reads: Arc<AtomicBool>,
    /// How many `babysit host-label` reads were called.
    label_reads: Arc<AtomicUsize>,
}

/// A stream held by [`Fake::hold_events`]: where it reads, and what it
/// will read.
type HeldStream = (Arc<Mutex<Pipe>>, Vec<u8>);

/// How a `babysit send --key` call of the [`Fake`] goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendHow {
    /// Writes the text (as babysit does: once per key) and says so.
    Write,
    /// Writes the text, but the answer is lost (no outcome).
    LoseAnswer,
    /// Fails before writing anything, without an outcome (the network).
    NoAnswer,
    /// `written: "none"`: nothing written, not recorded.
    Unwritten,
    /// Writes the text whole, but times out with `written: "maybe"`
    /// (recorded: repeats of the key fail the same way).
    Maybe,
    /// The session's worker predates `--key`.
    Unsupported,
    /// The CLI predates `--key` (a usage error).
    UsageError,
    /// Writes the text, then never answers (the app stops meanwhile).
    Hang,
}

/// The [`Fake`]'s `babysit send --key`.
#[derive(Default)]
struct Keyed {
    /// How the next calls go (then [`SendHow::Write`]).
    script: std::collections::VecDeque<SendHow>,
    /// Every call: session, key and text.
    calls: Vec<(SessionRef, String, String)>,
    /// The outcome each key recorded (babysit's dedupe).
    recorded: std::collections::HashMap<String, crate::transport::KeyedSend>,
    /// Held calls wait until this is false (a call that is out).
    hold: bool,
}

impl Fake {
    /// The next `babysit send --key` calls go as `sends` say.
    fn script(&self, sends: &[SendHow]) {
        self.keyed.lock().unwrap().script.extend(sends);
    }
    /// The keys and texts sent with `babysit send --key`.
    fn keyed_calls(&self) -> Vec<(String, String)> {
        let k = self.keyed.lock().unwrap();
        k.calls
            .iter()
            .map(|(_, key, text)| (key.clone(), text.clone()))
            .collect()
    }
    /// Holds (or releases) the `babysit send --key` calls that are out.
    fn hold_sends(&self, hold: bool) {
        self.keyed.lock().unwrap().hold = hold;
    }
}

impl Fake {
    /// The recorded deck list plus running deck sessions `local/s1` and
    /// `local/s2`.
    fn new() -> Self {
        let mut rows = parse_list(LIST_FIXTURE).unwrap();
        for id in ["s1", "s2"] {
            rows.push(
                SessionInfo::from_value(json!({"id": id, "host": "local",
                    "state": "running", "started_at": "2020-01-01T00:00:00Z",
                    "cmd": ["pi", "--mode", "rpc"]}))
                .unwrap(),
            );
        }
        Self::with_rows(rows)
    }
    /// `rows`; the remote hosts are `ts://h1`, `ts://h2` and the rows'.
    fn with_rows(rows: Vec<SessionInfo>) -> Self {
        let mut hosts = vec!["ts://h1".to_owned(), "ts://h2".to_owned()];
        for r in &rows {
            if r.host != "local" && !hosts.contains(&r.host) {
                hosts.push(r.host.clone());
            }
        }
        Self {
            log: Arc::default(),
            open: Arc::default(),
            rows: Arc::new(Mutex::new(rows)),
            old_rows: Arc::default(),
            outputs: Arc::default(),
            hosts: Arc::new(Mutex::new(hosts)),
            offline: Arc::default(),
            fail_type: Arc::default(),
            this_host: Arc::default(),
            fail_writes: Arc::default(),
            events_eof: Arc::default(),
            hold_reads: Arc::default(),
            answer_sync: Arc::default(),
            fail_lists: Arc::default(),
            fail_full_lists: Arc::default(),
            events_live: Arc::default(),
            hold_lists: Arc::default(),
            hold_events: Arc::default(),
            fail_events: Arc::default(),
            held_events: Arc::default(),
            keyed: Arc::default(),
            lose_runs: Arc::default(),
            hold_label_reads: Arc::default(),
            label_reads: Arc::default(),
        }
    }
    /// Adds (or replaces) a row.
    fn put_row(&self, row: Value) {
        let row = SessionInfo::from_value(row).unwrap();
        let mut rows = self.rows.lock().unwrap();
        rows.retain(|r| !(r.host == row.host && r.id == row.id));
        rows.push(row);
    }
    /// The streams held by `hold_events` say what they hold; later ones
    /// are not held.
    fn release_events(&self) {
        self.hold_events.store(false, Ordering::SeqCst);
        for (pipe, bytes) in self.held_events.lock().unwrap().drain(..) {
            let mut p = pipe.lock().unwrap();
            p.bytes.extend(bytes);
            if let Some(w) = p.waker.take() {
                w.wake();
            }
        }
    }
    /// Sets the output of `session`.
    fn set_output(&self, session: &SessionRef, bytes: Vec<u8>) {
        self.outputs.lock().unwrap().insert(session.clone(), bytes);
    }
    /// `$.hosts` once the host list has loaded.
    fn host_options(&self) -> Vec<String> {
        let mut out = vec!["local".to_owned()];
        out.extend(self.hosts.lock().unwrap().iter().cloned());
        out
    }
    /// Every kind (recorded all-hosts list).
    fn all_kinds() -> Self {
        Self::with_rows(parse_list(ALL_KINDS).unwrap())
    }
    fn log<R>(&self, f: impl FnOnce(&Log) -> R) -> R {
        f(&self.log.lock().unwrap())
    }
    fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }
}

/// Bytes, then the end of the stream (or, when `follow`, nothing more, or
/// what is written to `more`).
struct Output {
    bytes: Vec<u8>,
    follow: bool,
    more: Option<Arc<Mutex<Pipe>>>,
}

/// What an attachment's writer answers, for its reader (see
/// [`Fake::answer_sync`]).
#[derive(Default)]
struct Pipe {
    bytes: Vec<u8>,
    waker: Option<std::task::Waker>,
}

impl AsyncRead for Output {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.bytes.is_empty()
            && let Some(more) = self.more.clone()
        {
            let mut pipe = more.lock().unwrap();
            if pipe.bytes.is_empty() {
                pipe.waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
            self.bytes = std::mem::take(&mut pipe.bytes);
        }
        if self.bytes.is_empty() {
            return if self.follow {
                Poll::Pending
            } else {
                Poll::Ready(Ok(0))
            };
        }
        let n = buf.len().min(self.bytes.len());
        buf[..n].copy_from_slice(&self.bytes[..n]);
        self.bytes.drain(..n);
        Poll::Ready(Ok(n))
    }
}

struct Recorder {
    session: SessionRef,
    log: Arc<Mutex<Log>>,
    buf: Vec<u8>,
    fail: Arc<AtomicBool>,
    fail_type: Arc<Mutex<Option<String>>>,
    /// Where the sync commands are answered (see [`Fake::answer_sync`]).
    answers: Option<Arc<Mutex<Pipe>>>,
    /// The fake's outputs: answers are part of the session's output.
    outputs: Arc<Mutex<std::collections::HashMap<SessionRef, Vec<u8>>>>,
}

impl AsyncWrite for Recorder {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut TaskContext<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let failing_type = self.fail_type.lock().unwrap().as_ref().is_some_and(|t| {
            let pattern = format!(r#""type":"{t}""#);
            data.windows(pattern.len()).any(|w| w == pattern.as_bytes())
        });
        if self.fail.load(Ordering::SeqCst) || failing_type {
            return Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
        }
        self.buf.extend_from_slice(data);
        while let Some(p) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=p).collect();
            // The LF that ends a torn line after a failed write.
            if line == b"\n" {
                continue;
            }
            let v: Value = serde_json::from_slice(&line).unwrap();
            if let Some(answers) = &self.answers {
                let data = match v["type"].as_str() {
                    Some("get_state") => Some(json!({"isStreaming": false})),
                    Some("get_session_stats") => Some(json!({})),
                    _ => None,
                };
                if let Some(data) = data {
                    let response = json!({"type": "response", "id": v["id"],
                        "command": v["type"], "success": true, "data": data});
                    let mut response = response.to_string().into_bytes();
                    response.push(b'\n');
                    self.outputs
                        .lock()
                        .unwrap()
                        .entry(self.session.clone())
                        .or_default()
                        .extend(&response);
                    let mut pipe = answers.lock().unwrap();
                    pipe.bytes.extend(response);
                    if let Some(w) = pipe.waker.take() {
                        w.wake();
                    }
                }
            }
            let s = self.session.clone();
            self.log.lock().unwrap().writes.push((s, v));
        }
        Poll::Ready(Ok(data.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_close(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// The end of `babysit events` on a host whose babysit is too old for it.
struct NoEventsCommand;

impl crate::transport::StreamGuard for NoEventsCommand {
    fn finish(&mut self) -> Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async {
            Err(crate::transport::ProcessFailed {
                command: "babysit events".into(),
                code: Some(2),
                stderr:
                    "error: unrecognized subcommand 'events'\n\nUsage: babysit [OPTIONS] <COMMAND>"
                        .into(),
            }
            .into())
        })
    }
}

struct OpenGuard(Arc<AtomicUsize>);

impl crate::transport::StreamGuard for OpenGuard {}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Transport for Fake {
    /// Its `log` reads the plain output, as a babysit older than 0.30.0:
    /// no flags are given to it, and windows and steps are sized by the
    /// output they cover (the filtered reads are tested in `tail` and
    /// `pi::sync`).
    fn log_flags(&self, _: &str) -> crate::transport::LogFlags {
        crate::transport::LogFlags::Plain
    }
    /// The babysit `state` of the session's row (running when it has
    /// none), and the size of its output.
    async fn status(&self, s: &SessionRef) -> Result<SessionStatus> {
        self.log.lock().unwrap().statuses += 1;
        let state = self
            .rows
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.host == s.host && r.id == s.id)
            .map(|r| {
                r.raw["state"]
                    .as_str()
                    .map_or_else(|| r.state.clone(), str::to_owned)
            })
            .unwrap_or_else(|| "running".into());
        let output_bytes = self
            .outputs
            .lock()
            .unwrap()
            .get(s)
            .map_or(0, |o| o.len() as u64);
        Ok(SessionStatus {
            state: if state == "running" {
                SessionState::Running
            } else {
                SessionState::Stopped(state)
            },
            output_bytes,
            exit_code: None,
        })
    }
    fn events(&self, host: &str, scope: crate::transport::SessionScope) -> Result<LogStream> {
        if self.events_live.load(Ordering::SeqCst) {
            if self.fail_events.lock().unwrap().iter().any(|h| h == host) {
                return Ok(LogStream {
                    reader: Box::pin(Output {
                        bytes: Vec::new(),
                        follow: false,
                        more: None,
                    }),
                    guard: Box::new(()),
                });
            }
            let rows: Vec<Value> = self
                .rows
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.host == host && (scope.has_ended() || r.ended_status().is_none()))
                .map(|r| r.raw.clone())
                .collect();
            let mut bytes = json!({"type": "hello", "protocol": 1}).to_string();
            bytes.push('\n');
            bytes.push_str(&json!({"type": "snapshot", "sessions": rows}).to_string());
            bytes.push('\n');
            {
                let mut log = self.log.lock().unwrap();
                log.events.push(host.to_owned());
                log.event_scopes.push(scope);
            }
            let mut more = None;
            let mut bytes = bytes.into_bytes();
            if self.hold_events.load(Ordering::SeqCst) {
                let pipe = Arc::<Mutex<Pipe>>::default();
                let held = std::mem::take(&mut bytes);
                self.held_events.lock().unwrap().push((pipe.clone(), held));
                more = Some(pipe);
            }
            return Ok(LogStream {
                reader: Box::pin(Output {
                    bytes,
                    follow: true,
                    more,
                }),
                guard: Box::new(()),
            });
        }
        if !self.events_eof.load(Ordering::SeqCst) {
            // As a transport without events says it.
            return Err(
                crate::transport::Unsupported(format!("no session events on {host}")).into(),
            );
        }
        Ok(LogStream {
            reader: Box::pin(Output {
                bytes: Vec::new(),
                follow: false,
                more: None,
            }),
            guard: Box::new(NoEventsCommand),
        })
    }
    fn attach(&self, session: &SessionRef, since: u64) -> Result<Attachment> {
        {
            let mut l = self.log.lock().unwrap();
            l.attaches.push(session.clone());
            l.attach_since.push(since);
        }
        self.open.fetch_add(1, Ordering::SeqCst);
        let output = self.outputs.lock().unwrap().get(session).cloned();
        let output = output.unwrap_or_default();
        let answers = self
            .answer_sync
            .load(Ordering::SeqCst)
            .then(Arc::<Mutex<Pipe>>::default);
        let reader = match output.get(since as usize..) {
            Some(rest) => Output {
                bytes: rest.to_vec(),
                follow: true,
                more: answers.clone(),
            },
            None => Output {
                bytes: Vec::new(),
                follow: false,
                more: None,
            },
        };
        Ok(Attachment {
            reader: Box::pin(reader),
            writer: Box::pin(Recorder {
                session: session.clone(),
                log: self.log.clone(),
                buf: Vec::new(),
                fail: self.fail_writes.clone(),
                fail_type: self.fail_type.clone(),
                answers,
                outputs: self.outputs.clone(),
            }),
            guard: Box::new(OpenGuard(self.open.clone())),
        })
    }
    fn log(&self, session: &SessionRef, since: u64, follow: bool) -> Result<LogStream> {
        {
            let mut l = self.log.lock().unwrap();
            l.logs.push((session.clone(), since));
            l.follows.push(follow);
        }
        self.open.fetch_add(1, Ordering::SeqCst);
        let output = self.outputs.lock().unwrap().get(session).cloned();
        let bytes = output
            .map(|o| o.get(since as usize..).unwrap_or_default().to_vec())
            .unwrap_or_default();
        let (bytes, follow) = if !follow && self.hold_reads.load(Ordering::SeqCst) {
            (Vec::new(), true)
        } else {
            (bytes, follow)
        };
        Ok(LogStream {
            reader: Box::pin(Output {
                bytes,
                follow,
                more: None,
            }),
            guard: Box::new(OpenGuard(self.open.clone())),
        })
    }
    async fn screenshot(&self, session: &SessionRef) -> Result<Screen> {
        self.log.lock().unwrap().screenshots.push(session.clone());
        parse_screenshot(
            br#"{"cols":10,"rows":2,"screen_seq":3,"screen_hash":"h",
                "cells":[{"char":"o","col":0,"row":0},{"char":"k","col":1,"row":0}]}"#,
        )
    }
    async fn list(
        &self,
        host: &str,
        scope: crate::transport::SessionScope,
    ) -> Result<Vec<SessionInfo>> {
        let full = scope.recent.is_none();
        {
            let mut l = self.log.lock().unwrap();
            l.lists += 1;
            l.full_lists += usize::from(full);
        }
        while !full && self.hold_lists.load(Ordering::SeqCst) {
            async_io::Timer::after(Duration::from_millis(5)).await;
        }
        if self.fail_lists.load(Ordering::SeqCst)
            || (full && self.fail_full_lists.load(Ordering::SeqCst))
        {
            anyhow::bail!("{host} unreachable");
        }
        let rows = self.rows.lock().unwrap().clone();
        let old = if full {
            self.old_rows.lock().unwrap().clone()
        } else {
            Vec::new()
        };
        Ok(rows
            .into_iter()
            .chain(old)
            .filter(|r| r.host == host)
            .collect())
    }
    async fn hosts(&self, _known: &[String]) -> Result<Vec<RemoteHost>> {
        Ok(reported(&self.hosts.lock().unwrap(), &self.offline))
    }
    async fn self_host(&self) -> Result<Option<String>> {
        Ok(self.this_host.lock().unwrap().clone())
    }
    /// Starts the session with the spec's id (`new<n>` without one), as
    /// babysit does: an id that exists is refused. `lose_runs` loses the
    /// answers of the next calls (the first of them starts it).
    async fn run(&self, spec: &RunSpec) -> Result<SessionRef> {
        self.log.lock().unwrap().runs.push(spec.clone());
        let id = spec
            .id
            .clone()
            .unwrap_or_else(|| format!("new{}", self.log(|l| l.runs.len())));
        let exists = self
            .rows
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.host == spec.host && r.id == id);
        if exists {
            return Err(crate::transport::ProcessFailed {
                command: "babysit".into(),
                code: Some(1),
                stderr: format!("error: session `{id}` already exists; pick another --id"),
            }
            .into());
        }
        let row = json!({"id": id, "host": spec.host,
            "state": "running", "started_at": "2030-01-01T00:00:00Z", "cmd": spec.command});
        self.rows
            .lock()
            .unwrap()
            .push(SessionInfo::from_value(row).unwrap());
        let lose = self.lose_runs.load(Ordering::SeqCst);
        if lose > 0 {
            self.lose_runs.store(lose - 1, Ordering::SeqCst);
            anyhow::bail!("babysit run timed out after 15s");
        }
        Ok(SessionRef::new(spec.host.clone(), id))
    }
    /// As babysit's `send --key` (see [`SendHow`]): a key that recorded an
    /// outcome reports it again as a duplicate, writing nothing. Written
    /// commands are recorded as the attachment's are.
    async fn send_keyed(
        &self,
        session: &SessionRef,
        key: &str,
        text: &str,
    ) -> Result<crate::transport::KeyedSend> {
        use crate::transport::KeyedSend;
        while self.keyed.lock().unwrap().hold {
            async_io::Timer::after(Duration::from_millis(2)).await;
        }
        let how = {
            let mut k = self.keyed.lock().unwrap();
            k.calls
                .push((session.clone(), key.to_owned(), text.to_owned()));
            if let Some(o) = k.recorded.get(key) {
                return Ok(match o.clone() {
                    KeyedSend::Sent { offset, .. } => KeyedSend::Sent {
                        offset,
                        duplicate: true,
                    },
                    other => other,
                });
            }
            k.script.pop_front().unwrap_or(SendHow::Write)
        };
        let write = || {
            if !text.is_empty() {
                let v: Value = serde_json::from_str(text).unwrap();
                self.log.lock().unwrap().writes.push((session.clone(), v));
            }
        };
        let record = |o: KeyedSend| {
            self.keyed
                .lock()
                .unwrap()
                .recorded
                .insert(key.to_owned(), o.clone());
            o
        };
        let sent = KeyedSend::Sent {
            offset: 0,
            duplicate: false,
        };
        match how {
            SendHow::Write => {
                write();
                Ok(record(sent))
            }
            SendHow::LoseAnswer => {
                write();
                record(sent);
                anyhow::bail!("babysit send: connection lost")
            }
            SendHow::NoAnswer => anyhow::bail!("babysit send: unreachable"),
            SendHow::Hang => {
                write();
                record(sent);
                std::future::pending::<()>().await;
                unreachable!()
            }
            SendHow::Unwritten => Ok(KeyedSend::Unwritten {
                error: "input closed".into(),
            }),
            SendHow::Maybe => {
                write();
                Ok(record(KeyedSend::Maybe {
                    error: "timed out".into(),
                }))
            }
            SendHow::Unsupported => Ok(KeyedSend::Unsupported {
                error: "worker too old".into(),
            }),
            SendHow::UsageError => Err(crate::transport::ProcessFailed {
                command: "babysit send".into(),
                code: Some(2),
                stderr: "error: unexpected argument '--key'\n\nUsage: babysit send".into(),
            }
            .into()),
        }
    }
    async fn kill(&self, session: &SessionRef) -> Result<()> {
        self.log.lock().unwrap().kills.push(session.clone());
        for r in self.rows.lock().unwrap().iter_mut() {
            if r.host == session.host && r.id == session.id {
                r.state = "killed".into();
                r.raw["state"] = json!("killed");
            }
        }
        Ok(())
    }
    async fn host_label(
        &self,
        host: &str,
        change: crate::transport::LabelChange,
    ) -> Result<Option<String>> {
        if let crate::transport::LabelChange::Read = change {
            let label = self.log.lock().unwrap().labels.get(host).cloned();
            self.label_reads.fetch_add(1, Ordering::SeqCst);
            while self.hold_label_reads.load(Ordering::SeqCst) {
                async_io::Timer::after(Duration::from_millis(2)).await;
            }
            return Ok(label);
        }
        let labels = &mut self.log.lock().unwrap().labels;
        match change {
            crate::transport::LabelChange::Read => {}
            crate::transport::LabelChange::Set(l) => {
                labels.insert(host.to_owned(), l);
            }
            crate::transport::LabelChange::Clear => {
                labels.remove(host);
            }
        }
        Ok(labels.get(host).cloned())
    }
    async fn set_title(&self, session: &SessionRef, title: Option<&str>) -> Result<()> {
        self.log
            .lock()
            .unwrap()
            .titles
            .push((session.clone(), title.map(str::to_owned)));
        for r in self.rows.lock().unwrap().iter_mut() {
            if r.host == session.host && r.id == session.id {
                r.title = title.map(str::to_owned);
            }
        }
        Ok(())
    }
}

/// `hosts` as `babysit hosts` reports them: those of `offline` offline,
/// the others online.
fn reported(hosts: &[String], offline: &Mutex<Vec<String>>) -> Vec<RemoteHost> {
    let offline = offline.lock().unwrap();
    hosts
        .iter()
        .map(|h| RemoteHost {
            host: h.clone(),
            online: Some(!offline.contains(h)),
        })
        .collect()
}

const TIMEOUT: Duration = Duration::from_secs(10);

/// An engine on a fake transport, its first list loaded.
struct Deck {
    fake: Fake,
    h: EngineHandle,
}

impl Deck {
    fn new(fake: &Fake) -> Self {
        Self::with_state(fake, None)
    }
    fn with_state(fake: &Fake, state: Option<std::path::PathBuf>) -> Self {
        let h = Engine::spawn(
            SharedTransport::new(fake.clone()),
            state.map(StateFile::read_write),
        );
        let d = Self {
            fake: fake.clone(),
            h,
        };
        let hosts = json!(fake.host_options());
        d.wait_data("the first list and the hosts", |d| {
            d["deck"]["list_loaded"] == true && d["hosts"] == hosts
        });
        d
    }
    /// Runs an action. One on the open session that does not name it names
    /// the session the data model shows open, as the window does.
    fn act(&self, mut action: Value) -> Result<Value, String> {
        let on_open = [
            "send_prompt",
            "abort",
            "dequeue",
            "send_rpc",
            "set_model",
            "set_thinking",
            "set_view",
            "load_earlier",
        ];
        if on_open.contains(&action["name"].as_str().unwrap_or_default())
            && action.get("id").is_none()
        {
            let d = self.data();
            action["host"] = d["session"]["host"].clone();
            action["id"] = d["session"]["id"].clone();
        }
        let action: Action = serde_json::from_value(action).unwrap();
        futures::executor::block_on(self.h.action(action))
    }
    fn data(&self) -> Value {
        let mut d = futures::executor::block_on(self.h.state()).unwrap();
        // Bindings see the client's inputs (none here).
        d["input"] = json!({});
        d
    }
    fn wait_data(&self, what: &str, f: impl Fn(&Value) -> bool) -> Value {
        let end = Instant::now() + TIMEOUT;
        loop {
            let d = self.data();
            if f(&d) {
                return d;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}: {d:#}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn wait(&self, what: &str, f: impl Fn(&Fake) -> bool) {
        wait_for(what, || f(&self.fake));
    }
    /// Waits until the open deck session's transcript holds its window
    /// (the driver read it): what is injected after it is not replaced by
    /// it.
    fn wait_window(&self) {
        wait_for("the window", || {
            self.h.with(|e| {
                e.shown_conn()
                    .is_some_and(|o| matches!(o.body, Body::Deck { synced: true, .. }))
            })
        });
    }
    fn inject(&self, updates: Vec<Update>) {
        self.h.with(move |e| e.apply_shown(updates));
    }
    fn driver_session(&self) -> Option<SessionRef> {
        self.h.with(|e| {
            e.shown_conn()
                .filter(|o| o.driver.is_some())
                .map(|o| o.session.clone())
        })
    }
    /// Opens `host/id` and waits until its driver is reading.
    fn open(&self, host: &str, id: &str) {
        let before = self.fake.log(|l| l.attaches.len() + l.logs.len());
        // Connected in the background (shown before): it is only shown.
        let s = SessionRef::new(host, id);
        let connected = self.h.with(move |e| {
            !e.is_shown(&s)
                && e.conns
                    .get(&s)
                    .is_some_and(|o| o.driver.as_ref().is_some_and(|d| !d.done.get()))
        });
        self.act(json!({"name": "open_session", "host": host, "id": id}))
            .unwrap();
        if connected {
            return;
        }
        self.wait("the driver", |f| {
            f.log(|l| l.attaches.len() + l.logs.len()) > before
        });
        // A deck driver (a controlled session) has sent its status
        // commands, and its transcript holds its window.
        if self
            .h
            .with(|e| e.shown_conn().is_some_and(|o| o.conn.control))
        {
            let s = SessionRef::new(host, id);
            self.wait("the status commands", |f| {
                f.log(|l| l.writes.iter().filter(|(w, _)| *w == s).count() >= 2)
            });
            self.wait_window();
        }
    }
    /// Waits until the connection to `host/id` (not shown) went, as it
    /// does after its idle time.
    fn wait_gone(&self, host: &str, id: &str) {
        let s = SessionRef::new(host, id);
        wait_for("the idle connection to go", || {
            let s = s.clone();
            self.h.with(move |e| !e.is_connected(&s))
        });
    }
    /// A session shown before goes at once, as after its idle time: for
    /// tests of a connection that went while it was not shown (what is
    /// kept of it), without waiting out the idle time at every switch
    /// ([`Self::wait_gone`] waits for one).
    fn drop_left(&self) {
        self.h.with(|e| e.drop_left = true);
    }
    /// Shows every session (all kinds, stopped ones too).
    fn show_all(&self) {
        self.act(json!({"name": "set_filter", "field": "kinds", "value": "deck,pi_rpc,process"}))
            .unwrap();
        self.act(json!({"name": "set_filter", "field": "running_only", "value": "false"}))
            .unwrap();
    }
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + TIMEOUT;
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The session items of the sidebar (host items left out).
fn sessions(data: &Value) -> Vec<Value> {
    data["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "session")
        .cloned()
        .collect()
}

fn row(data: &Value, host: &str, id: &str) -> Value {
    sessions(data)
        .iter()
        .find(|r| r["host"] == host && r["id"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("no row {host}/{id}"))
}

fn item_ref(r: &Value) -> SessionRef {
    SessionRef::new(r["host"].as_str().unwrap(), r["id"].as_str().unwrap())
}

/// `{"host", "id"}` arguments of a row.
fn target(name: &str, r: &Value) -> Value {
    json!({"name": name, "host": r["host"], "id": r["id"]})
}

/// A line of the output, as the deck driver sends it: each at an offset
/// after the last one's.
fn line(v: Value) -> Update {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 30);
    let bytes = v.to_string().into_bytes();
    let start = NEXT.fetch_add(bytes.len() as u64 + 1, Ordering::SeqCst);
    let end = start + bytes.len() as u64 + 1;
    Update::Frame { bytes, start, end }
}

/// The output line that ends message `m`.
fn message(m: Value) -> Update {
    line(json!({"type": "message_end", "message": m}))
}

fn row_by_kind(d: &Value, kind: &str, running: bool) -> Value {
    sessions(d)
        .iter()
        .find(|r| r["session_kind"] == kind && r["running"] == running)
        .cloned()
        .unwrap_or_else(|| panic!("no {kind} row (running: {running})"))
}

fn writes_of(fake: &Fake, ty: &str) -> Vec<Value> {
    fake.log(|l| {
        l.writes
            .iter()
            .filter(|(_, v)| v["type"] == ty)
            .map(|(_, v)| v.clone())
            .collect()
    })
}

fn find_node<'a>(n: &'a Node, id: &str) -> Option<&'a Node> {
    if n.id == id {
        return Some(n);
    }
    n.children.iter().find_map(|c| find_node(c, id))
}

/// The built-in window (`App`) drawn with `data`.
fn window(data: &Value) -> Rc<Node> {
    thread_local! {
        static SCRIPT: Script = Script::builtin();
    }
    SCRIPT.with(|script| {
        let drawn = script.draw("App", "app", &Rc::new(Value::Null), &Rc::new(data.clone()));
        assert_eq!(script.problems(), []);
        drawn.expect("the built-in window draws")
    })
}

/// Whether a node of the built-in window is disabled with `data`.
fn disabled(data: &Value, id: &str) -> bool {
    let window = window(data);
    let node = find_node(&window, id).unwrap_or_else(|| panic!("no node {id}"));
    let scope = Scope::new(data);
    match &node.kind {
        NodeKind::Textarea(p) => p.is_disabled(scope),
        NodeKind::Button(p) => p.is_disabled(scope),
        other => panic!("{id} is {other:?}"),
    }
}

/// A node of the built-in layout is shown with `data`: its `visible`
/// condition and its ancestors' hold, and none of them is `hidden`. One not
/// in the tree is not shown.
fn shown(data: &Value, id: &str) -> bool {
    fn walk(n: &Node, id: &str) -> Option<bool> {
        let visible = n.shown();
        if n.id == id {
            return Some(visible);
        }
        let found = n.children.iter().find_map(|c| walk(c, id))?;
        Some(visible && found)
    }
    walk(&window(data), id).unwrap_or(false)
}

/// The composer of a deck session shows while it runs (disabled while not
/// connected); one that ended has a note instead. Read-only kinds have
/// their own note.
fn assert_composer(d: &Value, composer: bool) {
    assert_eq!(d["session"]["writable"], composer, "{:#}", d["session"]);
    assert_eq!(shown(d, "input"), composer, "the composer");
    assert_eq!(shown(d, "read-only-note"), !composer, "the note");
    let ended = !composer && d["session"]["read_only"] == false;
    assert_eq!(shown(d, "session-ended"), ended, "the ended note");
    if !composer {
        assert!(!can_abort(d));
        assert_eq!(d["session"]["connected"], false);
    }
}

#[test]
fn polls_sessions_and_hosts() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.show_all();
    let d = deck.data();
    let rows = sessions(&d);
    assert_eq!(rows.len(), parse_list(LIST_FIXTURE).unwrap().len() + 2);
    assert!(rows.iter().all(|r| r["kind"] == "session"));
    assert!(rows.iter().any(|r| r["host"] == "local"));
    assert!(rows.iter().any(|r| r["host"] == "ts://yusuke-t4-3"));
    assert_eq!(
        d["hosts"],
        json!(["local", "ts://h1", "ts://h2", "ts://yusuke-t4-3"])
    );
    assert_eq!(d["deck"]["list_loaded"], true);
    assert_eq!(d["session"]["open"], false);
    assert!(deck.driver_session().is_none());
    assert_eq!(fake.log(|l| l.attaches.len()), 0);
}

#[test]
fn open_switch_and_back_keeps_one_driver_per_session() {
    let fake = Fake::new();
    // Every session is running here, so each open attaches.
    for r in fake.rows.lock().unwrap().iter_mut() {
        r.state = "running".into();
    }
    let deck = Deck::new(&fake);
    let d = deck.data();
    let rows = sessions(&d);
    let a = rows[0].clone();
    let b = rows[1].clone();
    let (a_ref, b_ref) = (item_ref(&a), item_ref(&b));

    deck.open(&a_ref.host, &a_ref.id);
    assert_eq!(fake.open(), 1);
    let d = deck.data();
    assert_eq!(d["session"]["id"], a["id"]);
    assert_eq!(d["session"]["open"], true);
    assert_eq!(row(&d, &a_ref.host, &a_ref.id)["selected"], true);
    // The status commands went to A.
    let types: Vec<Value> = fake.log(|l| l.writes.iter().map(|(_, v)| v["type"].clone()).collect());
    assert_eq!(types, [json!("get_state"), json!("get_session_stats")]);

    // Feed A some output, then switch to B: A stays connected in the
    // background (its one driver), B starts with an empty transcript.
    deck.inject(vec![
        Update::Synced,
        message(json!({"role": "user", "content": "from A"})),
    ]);
    deck.open(&b_ref.host, &b_ref.id);
    assert_eq!(fake.open(), 2, "A stays attached in the background");
    assert_eq!(
        fake.log(|l| l.attaches.clone()),
        [a_ref.clone(), b_ref.clone()]
    );
    let d = deck.data();
    assert_eq!(d["session"]["id"], b["id"]);
    assert_eq!(d["session"]["status"], "connecting");
    // Nothing of A (the header says it is connecting, as for a read-only
    // session: no notice in the transcript).
    let items = d["current"]["items"].as_array().unwrap();
    assert!(items.is_empty(), "{items:?}");
    assert_eq!(row(&d, &a_ref.host, &a_ref.id)["selected"], false);
    assert_eq!(row(&d, &b_ref.host, &b_ref.id)["selected"], true);
    assert_eq!(deck.driver_session(), Some(b_ref.clone()));

    // Commands go to B only (once it is live).
    deck.inject(vec![Update::Synced]);
    deck.act(json!({"name": "send_rpc", "rpc": {"type": "get_state"}}))
        .unwrap();
    // Two status commands each for A and B, then this one.
    deck.wait("the command", |f| f.log(|l| l.writes.len()) == 5);
    let last = fake.log(|l| l.writes.last().cloned()).unwrap();
    assert_eq!(last.0, b_ref);
    assert_eq!(last.1["type"], "get_state");

    // Opening the open session again is a no-op: the same driver (checked
    // on the engine thread after the action, not after a pause).
    let driver = || {
        deck.h.with(|e| {
            e.shown_conn()
                .and_then(|o| o.driver.as_ref())
                .map(|d| Rc::as_ptr(&d.done) as usize)
        })
    };
    let before = driver();
    deck.act(target("open_session", &b)).unwrap();
    assert_eq!(driver(), before);
    assert_eq!(fake.log(|l| l.attaches.len()), 2);

    // And back to A: its connection is reused, nothing attaches again.
    deck.open(&a_ref.host, &a_ref.id);
    assert_eq!(fake.open(), 2);
    assert_eq!(fake.log(|l| l.attaches.len()), 2);
    assert_eq!(deck.driver_session(), Some(a_ref));

    // Dropping the last handle stops the engine and ends the last driver.
    drop(deck);
    wait_for("the last attachment to end", || fake.open() == 0);
}

#[test]
fn reopening_a_stopped_session_runs_a_new_driver() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.show_all();
    let d = deck.data();
    let stopped = sessions(&d)
        .iter()
        .find(|r| r["running"] == false)
        .cloned()
        .unwrap();
    deck.act(target("open_session", &stopped)).unwrap();
    let d = deck.wait_data("exited", |d| d["session"]["status"] == "exited");
    assert_eq!(d["session"]["running"], false);
    assert_eq!(fake.log(|l| (l.statuses, l.attaches.len())), (1, 0));
    // The driver has ended, so opening it again checks its status again.
    deck.act(target("open_session", &stopped)).unwrap();
    deck.wait("a second status", |f| f.log(|l| l.statuses) == 2);
    assert_eq!(fake.log(|l| l.attaches.len()), 0);
}

#[test]
fn new_session_runs_pi_and_opens_it() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    let r = deck
        .act(json!({"name": "new_session", "host": "ts://h2"}))
        .unwrap();
    let runs = fake.log(|l| l.runs.clone());
    assert_eq!(runs.len(), 1);
    // An id of the app's own.
    let new1 = runs[0].id.clone().expect("run --id");
    assert_eq!(r["session"], json!({"host": "ts://h2", "id": new1}));
    assert_eq!(runs[0].host, "ts://h2");
    assert_eq!(runs[0].command, ["pi", "--mode", "rpc"]);
    assert_eq!(
        deck.driver_session(),
        Some(SessionRef::new("ts://h2", new1.as_str()))
    );
    let d = deck.data();
    assert_eq!(d["session"]["id"], new1.as_str());
    assert_eq!(d["session"]["kind"], "agent");
    assert_eq!(d["deck"]["busy"], Value::Null);
    // No notice: the session opening says it started.
    assert_eq!(d["deck"]["notices"][0], Value::Null);
    // The list is refreshed and shows the new session, selected.
    deck.wait_data("the new row", |d| {
        sessions(d)
            .iter()
            .any(|r| r["id"] == new1.as_str() && r["selected"] == true)
    });

    // Another host.
    deck.act(json!({"name": "new_session", "host": "local"}))
        .unwrap();
    let runs = fake.log(|l| l.runs.clone());
    assert_eq!(runs[1].host, "local");
    assert_ne!(runs[1].id, runs[0].id);
    assert_eq!(
        deck.driver_session(),
        Some(SessionRef::new("local", runs[1].id.clone().unwrap()))
    );
    deck.wait("one attachment", |f| f.open() == 1);
}

#[test]
fn new_session_runs_claude_when_chosen() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.act(json!({"name": "new_session", "host": "local", "agent": "claude"}))
        .unwrap();
    let runs = fake.log(|l| l.runs.clone());
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].command[..2], ["claude", "-p"]);
    let d = deck.data();
    assert_eq!(d["session"]["id"], runs[0].id.clone().unwrap().as_str());
    // An unknown agent is not an action.
    assert!(
        serde_json::from_value::<Action>(
            json!({"name": "new_session", "host": "local", "agent": "nope"})
        )
        .is_err()
    );
}

/// A `run` whose answer was lost is repeated with the same id: babysit
/// refuses the id it started, which counts as started (its row runs pi
/// without a parent), so one session starts and opens.
#[test]
fn new_session_repeats_a_lost_run_with_its_id() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    fake.lose_runs.store(1, Ordering::SeqCst);
    let r = deck
        .act(json!({"name": "new_session", "host": "local"}))
        .unwrap();
    let runs = fake.log(|l| l.runs.clone());
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].id, runs[1].id);
    let id = runs[0].id.clone().unwrap();
    assert_eq!(r["session"], json!({"host": "local", "id": id}));
    let started = fake
        .rows
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.id == id)
        .count();
    assert_eq!(started, 1);
    assert_eq!(
        deck.driver_session(),
        Some(SessionRef::new("local", id.as_str()))
    );
}

#[test]
fn stop_session_kills_the_named_session() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.show_all();
    let d = deck.data();
    let running = sessions(&d)
        .iter()
        .find(|r| r["running"] == true && r["session_kind"] == "agent")
        .cloned()
        .unwrap();
    let r_ref = item_ref(&running);

    // The open session.
    deck.open(&r_ref.host, &r_ref.id);
    let lists_before = fake.log(|l| l.lists);
    // A session the app started needs confirming too: killing it cannot
    // be undone.
    let r = deck.act(target("stop_session", &running)).unwrap();
    assert_eq!(r["confirm"], true);
    assert!(fake.log(|l| l.kills.is_empty()), "the first call only asks");
    let d = deck.data();
    assert_eq!(d["deck"]["confirm_stop"]["id"], r_ref.id.as_str());
    assert_eq!(d["deck"]["confirm_stop"]["kind"], "agent");
    assert_eq!(d["deck"]["confirm_stop"]["read_only"], false);
    assert_eq!(d["deck"]["confirm_stop"]["owned_elsewhere"], false);
    // The reply comes once it is killed.
    std::thread::sleep(super::CONFIRM_DELAY);
    deck.act(target("stop_session", &running)).unwrap();
    assert_eq!(fake.log(|l| l.kills.clone()), std::slice::from_ref(&r_ref));
    let d = deck.wait_data("the refreshed list", |d| {
        row(d, &r_ref.host, &r_ref.id)["state"] == "killed"
    });
    assert!(fake.log(|l| l.lists) > lists_before, "list refreshed");
    assert_eq!(row(&d, &r_ref.host, &r_ref.id)["running"], false);
    // No notice: the row (and the header) say it ended.
    assert_eq!(d["deck"]["notices"][0], Value::Null);
    assert_eq!(d["deck"]["busy"], Value::Null);

    // Another row.
    let other = sessions(&d)
        .iter()
        .find(|r| r["id"] != running["id"] && r["session_kind"] == "agent")
        .cloned()
        .unwrap();
    deck.act(target("stop_session", &other)).unwrap();
    assert_eq!(fake.log(|l| l.kills.len()), 1);
    std::thread::sleep(super::CONFIRM_DELAY);
    deck.act(target("stop_session", &other)).unwrap();
    assert_eq!(
        fake.log(|l| l.kills.last().cloned()).unwrap(),
        item_ref(&other)
    );
}

/// A confirmed Stop (`confirmed: true`, a CLI's `--yes`) kills at once,
/// without a first call or its delay.
#[test]
fn a_confirmed_stop_kills_at_once() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.show_all();
    let d = deck.data();
    let running = sessions(&d)
        .iter()
        .find(|r| r["running"] == true && r["session_kind"] == "agent")
        .cloned()
        .unwrap();
    let mut stop = target("stop_session", &running);
    stop["confirmed"] = json!(true);
    let r = deck.act(stop).unwrap();
    assert_eq!(r.get("confirm"), None);
    assert_eq!(
        fake.log(|l| l.kills.clone()),
        std::slice::from_ref(&item_ref(&running))
    );
    assert_eq!(deck.data()["deck"]["confirm_stop"], Value::Null);
}

/// `$.actions` says what can run now and why not, and an action it says
/// cannot run is refused with that reason (every action of every test is
/// checked against it too, see `guard::check_guarded`).
#[test]
fn actions_say_what_can_run_now() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    let d = deck.data();
    // Every action of the engine, by name.
    let mut names: Vec<&str> = d["actions"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let mut all: Vec<&str> = super::ActionKind::ALL.iter().map(|k| k.name()).collect();
    names.sort_unstable();
    all.sort_unstable();
    assert_eq!(names, all);
    assert_eq!(
        d["actions"]["set_filter"],
        json!({"enabled": true, "reason": null})
    );
    // No session is open.
    assert_eq!(
        d["actions"]["abort"],
        json!({"enabled": false, "reason": "no session is open"})
    );
    assert_eq!(d["actions"]["new_session"]["enabled"], true);

    // A deck session, connecting: prompts go through the outbox; the
    // live commands wait for the connection.
    deck.open("local", "s1");
    let d = deck.data();
    assert_eq!(d["actions"]["send_prompt"]["enabled"], true);
    let reason = d["actions"]["abort"]["reason"].as_str().unwrap().to_owned();
    assert!(
        reason.starts_with("not connected") && reason.ends_with("abort not sent"),
        "{reason}"
    );
    assert_eq!(deck.act(json!({"name": "abort"})).unwrap_err(), reason);
    assert_eq!(deck.data()["deck"]["notices"][0]["text"], reason.as_str());
    assert_eq!(
        d["actions"]["answer_dialog"]["reason"],
        "no dialog waits for an answer: answer not sent"
    );
    assert_eq!(
        d["actions"]["cancel_outbox"]["reason"],
        "cancel_outbox: the outbox is empty"
    );
    // Live: the live commands can run.
    deck.inject(vec![Update::Synced]);
    let d = deck.data();
    assert_eq!(d["actions"]["abort"]["enabled"], true);
    assert_eq!(d["actions"]["dequeue"]["enabled"], true);

    // Busy: New and Stop wait.
    deck.h
        .with(|e| e.busy = Some("starting pi on local…".into()));
    let d = deck.data();
    assert_eq!(
        d["actions"]["new_session"],
        json!({"enabled": false, "reason": "busy: starting pi on local…"})
    );
    let e = deck
        .act(json!({"name": "stop_session", "host": "local", "id": "s1", "confirmed": true}))
        .unwrap_err();
    assert_eq!(e, "busy: starting pi on local…");
    assert!(fake.log(|l| l.kills.is_empty()));
}

#[test]
fn feeding_records_updates_the_data_model() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.inject(vec![
        Update::Synced,
        message(json!({"role": "user", "content": "hello"})),
        line(json!({"type": "agent_start"})),
        line(json!({"type": "message_update", "assistantMessageEvent":
            {"type": "text_delta", "contentIndex": 0, "delta": "Hi "}})),
        line(json!({"type": "message_update", "assistantMessageEvent":
            {"type": "text_delta", "contentIndex": 0, "delta": "there"}})),
        Update::Offset(123),
    ]);
    let d = deck.data();
    assert_eq!(d["session"]["status"], "live");
    assert_eq!(d["session"]["running"], true);
    assert_eq!(d["session"]["offset"], 123);
    assert_eq!(d["current"]["streaming"], true);
    let content = |d: &Value| -> Vec<Value> {
        d["current"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["kind"] != "notice")
            .cloned()
            .collect()
    };
    // `agent_start` (pi does not show it) is left out by default.
    assert_eq!(d["current"]["quiet_shown"], false);
    let items = content(&d);
    assert_eq!(items[0]["text"], "hello");
    assert_eq!(items[1]["kind"], "assistant");
    assert_eq!(items[1]["text"], "Hi there");
    assert_eq!(items[1]["placeholder"], true);
    // Shown on the user's word: every record is there.
    deck.act(json!({"name": "show_quiet_records", "shown": true}))
        .unwrap();
    let d = deck.wait_data("quiet rows", |d| d["current"]["quiet_shown"] == true);
    let items = content(&d);
    assert_eq!(items[0]["text"], "hello");
    assert_eq!(items[1]["label"], "agent_start", "every record is shown");
    assert_eq!(items[2]["kind"], "assistant");
    deck.act(json!({"name": "show_quiet_records", "shown": false}))
        .unwrap();
    let d = deck.wait_data("no quiet rows", |d| d["current"]["quiet_shown"] == false);
    assert_eq!(content(&d).len(), 2);
}

/// Resolves an action of the built-in UI like the window does
/// (with `$.input` values `input`) and runs it.
fn run_builtin_with(
    deck: &Deck,
    spec: &ActionProp,
    data: &Value,
    input: &Value,
    item: &Value,
) -> Result<Value, String> {
    let current = SessionRef::new(
        data["session"]["host"].as_str().unwrap(),
        data["session"]["id"].as_str().unwrap(),
    );
    let header = SessionHeader {
        session: Some(current),
        ..SessionHeader::default()
    };
    let cx = ui_action::Context {
        scope: Scope::new(data).with_input(input).with_item(item),
        header: &header,
        textarea: None,
    };
    let action = match ui_action::resolve(spec.spec().unwrap(), cx).unwrap() {
        Resolved::Engine(a @ (Action::SendRpc { .. } | Action::AnswerDialog { .. })) => {
            serde_json::to_value(a).unwrap()
        }
        other => panic!("unexpected {other:?}"),
    };
    deck.act(action)
}

/// The dialog item `request_id` of `$.current.items`.
fn dialog_item(d: &Value, request_id: &str) -> Value {
    d["current"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "request" && i["request_id"] == request_id)
        .cloned()
        .unwrap_or_else(|| panic!("dialog {request_id}"))
}

/// A dialog request.
fn dialog_request(id: &str, method: &str, extra: Value) -> Update {
    let mut v = json!({"type": "extension_ui_request", "id": id, "method": method,
        "title": format!("{method}?")});
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    line(v)
}

/// The built-in dialog row answers each method with the response
/// pi's RPC documents, with the request's id (not an id of ours); the
/// dialog then shows how it was answered, and its controls go.
#[test]
fn the_default_dialog_answers_each_method() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.inject(vec![
        Update::Synced,
        dialog_request(
            "c1",
            "confirm",
            json!({"message": "Sure?", "timeout": 60000}),
        ),
        dialog_request("c2", "confirm", json!({})),
        dialog_request("s1", "select", json!({"options": ["Allow", "Block"]})),
        dialog_request("i1", "input", json!({"placeholder": "name"})),
        dialog_request("e1", "editor", json!({"prefill": "a\nb"})),
        dialog_request("x1", "select", json!({"options": ["A"]})),
    ]);
    let d = deck.data();
    assert_eq!(d["session"]["needs_attention"], true);
    assert_eq!(row(&d, "local", "s1")["needs_attention"], true);
    let item = dialog_item(&d, "s1");
    assert_eq!(item["pending"], true);
    assert_eq!(item["is_select"], true);
    assert_eq!(
        item["choices"],
        json!([{"request_id": "s1", "value": "Allow", "index": 0},
            {"request_id": "s1", "value": "Block", "index": 1}])
    );
    assert_eq!(dialog_item(&d, "e1")["is_text"], true);
    assert_eq!(dialog_item(&d, "c1")["is_text"], false);
    // Its controls show while it is pending in a connected session.
    let script = Script::builtin();
    let draw = |d: &Value, id: &str| {
        let item = Rc::new(dialog_item(d, id));
        let d = Rc::new(d.clone());
        script.draw("DialogRow", id, &item, &d).unwrap()
    };
    let confirm = draw(&d, "c1");
    match &find_node(&confirm, "ext-confirm").unwrap().kind {
        NodeKind::Button(b) => assert!(!b.is_disabled(Scope::new(&d))),
        _ => unreachable!(),
    }

    let answer = |button: &str, id: &str, input: Value| {
        let d = deck.data();
        let node = draw(&d, id);
        let action = match &find_node(&node, button).unwrap().kind {
            NodeKind::Button(b) => b.action.clone(),
            NodeKind::Textarea(t) => t.submit.clone().unwrap(),
            other => panic!("{button} is {other:?}"),
        };
        let ActionProp::Handler(handler) = action else {
            panic!("{button}: {action:?}");
        };
        let acts = script.press(handler, &Rc::new(d.clone()), input.clone(), &Value::Null);
        assert_eq!(acts.actions.len(), 1, "{button}");
        run_builtin_with(&deck, &acts.actions[0], &d, &input, &dialog_item(&d, id)).unwrap();
    };
    answer("ext-confirm", "c1", json!({}));
    answer("ext-deny", "c2", json!({}));
    answer("ext-choice-2", "s1", json!({}));
    answer("ext-submit", "i1", json!({"ext-text": "Ada"}));
    answer("ext-text", "e1", json!({"ext-text": "a\nb\nc"}));
    answer("ext-cancel", "x1", json!({}));
    deck.wait("the responses", |f| {
        writes_of(f, "extension_ui_response").len() == 6
    });
    let response = |rest: Value| {
        let mut v = json!({"type": "extension_ui_response"});
        for (k, x) in rest.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    };
    assert_eq!(
        writes_of(&fake, "extension_ui_response"),
        [
            response(json!({"id": "c1", "confirmed": true})),
            response(json!({"id": "c2", "confirmed": false})),
            response(json!({"id": "s1", "value": "Block"})),
            response(json!({"id": "i1", "value": "Ada"})),
            response(json!({"id": "e1", "value": "a\nb\nc"})),
            response(json!({"id": "x1", "cancelled": true})),
        ]
    );
    let d = deck.data();
    let shown: Vec<(Value, Value)> = ["c1", "c2", "s1", "i1", "e1", "x1"]
        .iter()
        .map(|id| {
            let i = dialog_item(&d, id);
            (i["pending"].clone(), i["response"].clone())
        })
        .collect();
    assert_eq!(
        shown,
        [
            (json!(false), json!("confirmed: true")),
            (json!(false), json!("confirmed: false")),
            (json!(false), json!("answered: Block")),
            (json!(false), json!("answered: Ada")),
            (json!(false), json!("answered: a\nb\nc")),
            (json!(false), json!("cancelled")),
        ]
    );
    assert!(find_node(&draw(&d, "s1"), "ext-pending").is_none());
    assert_eq!(d["session"]["needs_attention"], false);
    assert_eq!(row(&d, "local", "s1")["needs_attention"], false);

    // Answering again, or with an answer the method does not take, is
    // refused (a transcript notice) and writes nothing.
    let act = |request_id: &str, answer: Value| {
        deck.act(json!({"name": "answer_dialog", "host": "local", "id": "s1",
            "request_id": request_id, "answer": answer}))
    };
    assert!(act("c1", json!({"confirmed": true})).is_err());
    deck.inject(vec![dialog_request("c3", "confirm", json!({}))]);
    let e = act("c3", json!({"value": "yes"})).unwrap_err();
    assert!(e.contains("a confirm dialog takes `confirmed`"), "{e}");
    assert!(act("nope", json!("cancelled")).is_err());
    assert_eq!(writes_of(&fake, "extension_ui_response").len(), 6);
    assert_eq!(dialog_item(&deck.data(), "c3")["pending"], true);
}

/// pi resolves a dialog on its own: one asked in a run when that run
/// settles (pi settles a run only once nothing of it waits), any when the
/// session ends, or when its timeout passes (from when the app saw it, or
/// once pi's messages show that much time passing). An extension
/// command's dialog (outside any run) outlives runs.
#[test]
fn dialogs_close_when_pi_no_longer_waits() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.inject(vec![
        Update::Synced,
        line(json!({"type": "agent_start"})),
        dialog_request("r1", "confirm", json!({})),
        dialog_request("t1", "select", json!({"options": ["a"], "timeout": 300})),
        line(json!({"type": "agent_settled", "aborted": false})),
        dialog_request("t2", "input", json!({"timeout": 300})),
        dialog_request("c1", "confirm", json!({})),
        line(json!({"type": "agent_start"})),
        line(json!({"type": "agent_settled", "aborted": false})),
    ]);
    let d = deck.data();
    assert_eq!(dialog_item(&d, "r1")["response"], "closed");
    assert_eq!(dialog_item(&d, "t1")["response"], "closed");
    let t2 = dialog_item(&d, "t2");
    assert_eq!(t2["pending"], true);
    assert_eq!(dialog_item(&d, "c1")["pending"], true, "not the run's");
    assert_eq!(d["session"]["needs_attention"], true);
    // The engine marks it when its timeout passes, and publishes that.
    let d = deck.wait_data("the timeout", |d| {
        dialog_item(d, "t2")["response"] == "timed out"
    });
    assert_eq!(d["session"]["needs_attention"], true, "c1 waits");
    // pi's messages show the timeout passing after a dialog.
    let message_at = |at: u64| {
        line(json!({"type": "message_start", "message": {"role": "user",
            "content": "x", "timestamp": at}}))
    };
    deck.inject(vec![
        dialog_request("t3", "confirm", json!({"timeout": 60000})),
        message_at(1000),
    ]);
    assert_eq!(dialog_item(&deck.data(), "t3")["pending"], true);
    deck.inject(vec![message_at(61_000)]);
    assert_eq!(dialog_item(&deck.data(), "t3")["response"], "timed out");
    // The session ends: nothing waits.
    deck.inject(vec![dialog_request("r2", "editor", json!({}))]);
    assert_eq!(deck.data()["session"]["needs_attention"], true);
    deck.inject(vec![Update::State(ConnState::Exited(SessionStatus {
        state: SessionState::Stopped("exited".into()),
        exit_code: Some(0),
        output_bytes: 0,
    }))]);
    let d = deck.data();
    assert_eq!(dialog_item(&d, "r2")["response"], "closed");
    assert_eq!(dialog_item(&d, "c1")["response"], "closed");
    assert_eq!(d["session"]["needs_attention"], false);
}

/// A dialog request found before a window (or kept): `in_run` says
/// whether it was asked inside a run.
fn earlier_dialog(id: &str, in_run: bool) -> PendingRequest {
    PendingRequest {
        id: id.into(),
        record: json!({"type": "extension_ui_request", "id": id, "method": "confirm",
            "title": "Go?"}),
        in_run,
        elapsed: 0,
        expires_at: None,
    }
}

/// What the deck driver sends when it starts over (a kept transcript that
/// cannot resume): connecting, then an empty window at the output's start,
/// then live.
fn starting_over() -> Vec<Update> {
    vec![
        Update::State(ConnState::Connecting),
        Update::Window {
            frames: Vec::new(),
            from: 0,
        },
        Update::Synced,
    ]
}

/// What the deck driver sends on a first open of an empty output: an
/// empty window at its start, then live.
fn synced() -> Vec<Update> {
    vec![
        Update::Window {
            frames: Vec::new(),
            from: 0,
        },
        Update::Synced,
    ]
}

/// What the scan of the output before a window found: `open` dialogs,
/// `asked` (and those open), a run `settled`.
fn scanned(open: Vec<PendingRequest>, asked: &[&str], settled: bool) -> Update {
    let mut all: HashSet<String> = asked.iter().map(|s| s.to_string()).collect();
    all.extend(open.iter().map(|d| d.id().to_owned()));
    Update::Dialogs(RequestScan {
        open,
        asked: all,
        settled,
    })
}

/// Dialogs asked before the window ([`Update::Dialogs`]) show as pending
/// unless the app answered them already; a session left while a dialog
/// waits keeps `needs_attention` on its row until it is opened again.
#[test]
fn dialogs_from_before_the_window_and_sessions_left_waiting() {
    let fake = Fake::new();
    for r in fake.rows.lock().unwrap().iter_mut() {
        r.state = "running".into();
    }
    let deck = Deck::new(&fake);
    let d = deck.data();
    let rows = sessions(&d);
    let (a, b) = (item_ref(&rows[0]), item_ref(&rows[1]));
    let earlier = |id: &str| earlier_dialog(id, true);
    deck.open(&a.host, &a.id);
    deck.inject(vec![
        Update::Synced,
        scanned(vec![earlier("p1"), earlier("p2")], &[], false),
    ]);
    let d = deck.data();
    assert_eq!(dialog_item(&d, "p1")["pending"], true);
    deck.act(json!({"name": "answer_dialog", "host": a.host, "id": a.id,
        "request_id": "p1", "answer": {"confirmed": true}}))
        .unwrap();
    let d = deck.wait_data("answered", |d| dialog_item(d, "p1")["pending"] == false);
    assert_eq!(row(&d, &a.host, &a.id)["needs_attention"], true, "p2 waits");

    // Left with p2 waiting: its row still needs attention.
    deck.open(&b.host, &b.id);
    let d = deck.data();
    assert_eq!(d["session"]["needs_attention"], false);
    assert_eq!(row(&d, &a.host, &a.id)["needs_attention"], true);
    assert_eq!(row(&d, &b.host, &b.id)["needs_attention"], false);

    // Opened again: until its dialogs are reported, the row still needs
    // attention. The scan finds both, and p1 shows as answered here.
    deck.open(&a.host, &a.id);
    assert_eq!(row(&deck.data(), &a.host, &a.id)["needs_attention"], true);
    deck.inject(vec![
        Update::Synced,
        scanned(vec![earlier("p1"), earlier("p2")], &[], false),
        // A dialog shown already is not added twice.
        scanned(vec![earlier("p2")], &[], false),
    ]);
    let d = deck.data();
    assert_eq!(dialog_item(&d, "p1")["response"], "confirmed: true");
    assert_eq!(dialog_item(&d, "p2")["pending"], true);
    let dialogs = d["current"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["kind"] == "request")
        .count();
    assert_eq!(dialogs, 2);
    // Answered elsewhere (its run settled): nothing needs attention.
    deck.inject(vec![line(
        json!({"type": "agent_settled", "aborted": false}),
    )]);
    deck.open(&b.host, &b.id);
    assert_eq!(row(&deck.data(), &a.host, &a.id)["needs_attention"], false);
}

/// The dialogs a session left pending come back when it is opened again,
/// also when the scan of the output before the window misses them (a long
/// run of output can push them out of it), unless what
/// was read since closes them: a run settling closes those asked in a run.
/// The row needs attention meanwhile. An ended session's are dropped.
#[test]
fn dialogs_left_pending_come_back() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    // About a connection that went while not shown (its dialogs, kept
    // transcript or mirror come back): a session switched away from goes
    // at once, as after its idle time, without the test waiting it out.
    deck.drop_left();
    let kinds = |d: &Value| -> Vec<(String, Value)> {
        d["current"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["kind"] == "request")
            .map(|i| {
                (
                    i["request_id"].as_str().unwrap().to_owned(),
                    i["pending"].clone(),
                )
            })
            .collect()
    };
    deck.open("local", "s1");
    deck.inject(vec![
        Update::Synced,
        scanned(vec![earlier_dialog("cmd", false)], &[], false),
        line(json!({"type": "agent_start"})),
        dialog_request("run", "confirm", json!({})),
    ]);
    assert_eq!(deck.data()["session"]["needs_attention"], true);
    let s1 = SessionRef::new("local", "s1");
    let uncache = |deck: &Deck| {
        let s = s1.clone();
        deck.h.with(move |e| {
            e.cache.take(&s);
        });
    };

    // Twice away and back without the kept transcript (dropped from the
    // cache), the scans finding nothing: both come back.
    for _ in 0..2 {
        deck.open("local", "s2");
        assert_eq!(row(&deck.data(), "local", "s1")["needs_attention"], true);
        uncache(&deck);
        deck.open("local", "s1");
        let d = deck.data();
        assert_eq!(d["session"]["needs_attention"], false, "not reported yet");
        assert_eq!(row(&d, "local", "s1")["needs_attention"], true);
        deck.inject(vec![Update::Synced, scanned(vec![], &[], false)]);
        let d = deck.data();
        assert_eq!(
            kinds(&d),
            [
                ("cmd".to_owned(), json!(true)),
                ("run".to_owned(), json!(true))
            ]
        );
        assert_eq!(d["session"]["needs_attention"], true);
    }

    // With the kept transcript: shown at once, resumed once its
    // attachment works (pi answers; the fake's attachment says nothing).
    deck.open("local", "s2");
    deck.open("local", "s1");
    deck.inject(vec![Update::Resumed]);
    let d = deck.wait_data("the resumed transcript", |d| {
        d["session"]["needs_attention"] == true
    });
    assert_eq!(
        kinds(&d),
        [
            ("cmd".to_owned(), json!(true)),
            ("run".to_owned(), json!(true))
        ]
    );
    assert!(
        !deck
            .h
            .with(|e| e.waiting.contains_key(&SessionRef::new("local", "s1")))
    );

    // Left before its dialogs were reported: they stay kept.
    deck.open("local", "s2");
    uncache(&deck);
    deck.open("local", "s1");
    deck.open("local", "s2");
    assert_eq!(row(&deck.data(), "local", "s1")["needs_attention"], true);

    // A run settled since: the run's dialog is closed, the command's
    // stays. Whether the settling is in the scan or arrives live before
    // the report. (A window replacing a kept transcript, when the driver
    // starts over, keeps its pending dialogs apart first, so the same holds
    // with it.)
    deck.open("local", "s1");
    deck.inject(vec![Update::Synced, scanned(vec![], &[], true)]);
    assert_eq!(kinds(&deck.data()), [("cmd".to_owned(), json!(true))]);
    deck.inject(vec![
        line(json!({"type": "agent_start"})),
        dialog_request("run2", "confirm", json!({})),
    ]);
    deck.open("local", "s2");
    deck.open("local", "s1");
    deck.inject(
        [
            starting_over(),
            vec![
                line(json!({"type": "agent_settled", "aborted": false})),
                scanned(vec![], &[], false),
            ],
        ]
        .concat(),
    );
    assert_eq!(kinds(&deck.data()), [("cmd".to_owned(), json!(true))]);

    // The scan decides a dialog it read: answered meanwhile (its run
    // settled), it does not come back.
    deck.open("local", "s2");
    deck.open("local", "s1");
    deck.inject([starting_over(), vec![scanned(vec![], &["cmd"], false)]].concat());
    assert!(kinds(&deck.data()).is_empty());
    assert_eq!(deck.data()["session"]["needs_attention"], false);

    // The session ended while away: its kept dialogs are dropped.
    deck.inject(vec![dialog_request("late", "confirm", json!({}))]);
    deck.open("local", "s2");
    assert_eq!(row(&deck.data(), "local", "s1")["needs_attention"], true);
    fake.put_row(row_json("s1", None, PI, "exited", "exited"));
    let s1 = SessionRef::new("local", "s1");
    let ended = s1.clone();
    wait_for("the ended row", || {
        let s = ended.clone();
        deck.h
            .with(move |e| e.list.row(&s).and_then(SessionInfo::ended_status).is_some())
    });
    // Without opening it again.
    let kept = s1.clone();
    assert!(!deck.h.with(move |e| e.waiting.contains_key(&kept)));
    assert!(!deck.h.with(move |e| e.attention_rows().contains(&ended)));
    deck.act(json!({"name": "open_session", "host": "local", "id": "s1"}))
        .unwrap();
    assert!(!deck.h.with(move |e| e.waiting.contains_key(&s1)));

    // A fresh engine (the app restarted) has nothing kept: it shows what
    // the scan finds.
    let deck = Deck::new(&fake);
    deck.open("local", "s2");
    deck.inject(vec![
        Update::Synced,
        scanned(vec![earlier_dialog("found", false)], &[], false),
    ]);
    assert_eq!(kinds(&deck.data()), [("found".to_owned(), json!(true))]);
}

/// A deck session left before its dialogs were reported (here: before its
/// window and the scan before it were read) is not kept: kept, it would
/// resume without ever reading that output again. Opened again, it reads
/// its window and scans again, and shows the dialog pi waits for. Once its
/// dialogs were reported, it is kept and resumes without reading the
/// output before its offset.
#[test]
fn a_session_left_before_its_dialogs_were_reported_opens_afresh() {
    let fake = Fake::new();
    fake.answer_sync.store(true, Ordering::SeqCst);
    let s1 = SessionRef::new("local", "s1");
    let mut out = json!({"type": "extension_ui_request", "id": "before",
        "method": "confirm", "title": "Go?"})
    .to_string()
    .into_bytes();
    out.push(b'\n');
    fake.set_output(&s1, out);
    let reads = || fake.log(|l| l.logs.len());
    let deck = Deck::new(&fake);
    // About a connection that went while not shown (its dialogs, kept
    // transcript or mirror come back): a session switched away from goes
    // at once, as after its idle time, without the test waiting it out.
    deck.drop_left();

    // The read of the output before the attach does not answer.
    fake.hold_reads.store(true, Ordering::SeqCst);
    deck.act(json!({"name": "open_session", "host": "local", "id": "s1"}))
        .unwrap();
    deck.wait("the read", |_| reads() == 1);
    assert_eq!(deck.data()["session"]["status"], "connecting");
    deck.open("local", "s2");
    fake.hold_reads.store(false, Ordering::SeqCst);
    assert_eq!(row(&deck.data(), "local", "s1")["needs_attention"], false);
    assert!(deck.h.with(|e| e.cache.sessions().is_empty()), "not kept");

    deck.open("local", "s1");
    let d = deck.wait_data("the dialog asked before the attach", |d| {
        d["session"]["needs_attention"] == true
    });
    assert_eq!(dialog_item(&d, "before")["pending"], true);
    deck.wait("the dialogs reported", |_| {
        deck.h.with(|e| {
            e.shown_conn().is_some_and(|o| {
                matches!(
                    o.body,
                    Body::Deck {
                        dialogs_reported: true,
                        ..
                    }
                )
            })
        })
    });

    // Reported: kept, and resumed without reading the output again.
    let states = || writes_of(&fake, "get_state").len();
    deck.open("local", "s2");
    let (before, read) = (states(), reads());
    deck.open("local", "s1");
    deck.wait("the resumed transcript's get_state", |_| states() > before);
    let d = deck.wait_data("the resumed transcript", |d| {
        d["session"]["status"] == "live"
    });
    assert_eq!(dialog_item(&d, "before")["pending"], true);
    assert_eq!(reads(), read, "resumed");
}

/// Two answers to one dialog before the first is written (a double click
/// on two options): only the first is sent; pi takes only the first, and
/// the app shows that one.
#[test]
fn a_dialog_takes_one_answer_at_a_time() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.inject(vec![
        Update::Synced,
        dialog_request("q", "select", json!({"options": ["a", "b"]})),
    ]);
    let (first, second) = deck.h.with(|e| {
        let mut replies = Vec::new();
        for value in ["a", "b"] {
            let (tx, rx) = oneshot::channel();
            e.answer_shown("q".into(), Answer::Value(value.into()), Reply::new(0, tx));
            replies.push(rx);
        }
        let second = replies.pop().unwrap();
        (replies.pop().unwrap(), second)
    });
    let first = futures::executor::block_on(first).unwrap().result;
    let second = futures::executor::block_on(second).unwrap().result;
    assert!(first.is_ok(), "{first:?}");
    let e = second.unwrap_err();
    assert!(e.contains("is being answered already"), "{e}");
    // Queued in the outbox: sent right after.
    deck.wait_data("the answer", |d| {
        dialog_item(d, "q")["response"] == "answered: a"
    });
    let writes = writes_of(&fake, "extension_ui_response");
    assert_eq!(
        writes,
        [json!({"type": "extension_ui_response", "id": "q", "value": "a"})]
    );
    assert_eq!(dialog_item(&deck.data(), "q")["response"], "answered: a");
    assert!(deck.h.with(|e| e.answering.is_empty()));

    // A failed send clears the mark too, and so does a cancel.
    deck.inject(vec![dialog_request("r", "confirm", json!({}))]);
    fake.script(&[SendHow::Maybe]);
    deck.act(json!({"name": "answer_dialog", "host": "local", "id": "s1",
        "request_id": "r", "answer": {"confirmed": true}}))
        .unwrap();
    let d = deck.wait_data("the failed answer", |d| {
        d["session"]["outbox"][0]["failed"] == true
    });
    assert_eq!(d["session"]["outbox"][0]["kind"], "answer");
    assert_eq!(d["session"]["outbox"][0]["text"], "answer: confirm");
    assert!(deck.h.with(|e| e.answering.is_empty()));
    assert_eq!(dialog_item(&d, "r")["pending"], true);
    let key = d["session"]["outbox"][0]["key"].clone();
    let r = deck
        .act(json!({"name": "cancel_outbox", "host": "local", "id": "s1", "key": key}))
        .unwrap();
    // No text for the composer: it was a dialog's answer.
    assert_eq!(r["text"], Value::Null);
    assert_eq!(deck.data()["session"]["outbox"], json!([]));
}

/// The output before a session's offset is read backwards for dialogs:
/// command responses (another client's `get_messages` answer holds the
/// whole conversation) do not count towards how much is read, so a dialog before several large
/// ones is found; other output does, so reading is bounded.
#[test]
fn the_scan_before_the_offset_reads_past_large_responses() {
    use crate::pi::sync::{DIALOG_SCAN_BYTES, scan_before};
    let fake = Fake::new();
    let s = SessionRef::new("local", "s1");
    let record = |v: Value| {
        let mut b = v.to_string().into_bytes();
        b.push(b'\n');
        b
    };
    let big = "x".repeat(900 * 1024);
    let mut out = Vec::new();
    out.extend(record(json!({"type": "agent_start"})));
    out.extend(record(json!({"type": "extension_ui_request", "id": "q",
        "method": "confirm", "title": "?"})));
    for i in 0..3 {
        out.extend(record(json!({"type": "response", "id": format!("c-{i}"),
            "command": "get_messages", "success": true,
            "data": {"messages": [{"role": "user", "content": big}]}})));
        out.extend(record(json!({"type": "response", "id": format!("d-{i}"),
            "command": "get_session_stats", "success": true, "data": {}})));
    }
    fake.set_output(&s, out.clone());
    let marks = futures::executor::block_on(scan_before(&fake, &s, out.len() as u64)).unwrap();
    let kinds: Vec<String> = marks
        .iter()
        .map(|m| match m {
            Line::Json(r) => r.raw["type"].as_str().unwrap().to_owned(),
            Line::Text(t) => t.clone(),
        })
        .collect();
    assert_eq!(kinds, ["agent_start", "extension_ui_request"]);
    // Read from the start of the line at the offset, one chunk at a time.
    let reads = fake.log(|l| l.logs.len());
    assert!(reads > 2, "{reads}");

    // Other output counts: past enough of it, reading stops.
    let mut more = out.clone();
    let filler = record(json!({"type": "message_update", "text": "y".repeat(1000)}));
    while (more.len() - out.len()) as u64 <= DIALOG_SCAN_BYTES + 64 * 1024 {
        more.extend(&filler);
    }
    fake.set_output(&s, more.clone());
    let marks = futures::executor::block_on(scan_before(&fake, &s, more.len() as u64)).unwrap();
    assert!(marks.is_empty(), "{marks:?}");
}

impl Deck {
    /// Runs an action on the open session, answering its `clear_queue` with
    /// `steering` and `follow_up` (`None`: never answered) while it waits.
    fn act_answering_queue(
        &self,
        name: &str,
        answer: Option<(Value, Value)>,
    ) -> Result<Value, String> {
        let d = self.data();
        let action: Action = serde_json::from_value(json!({
            "name": name, "host": d["session"]["host"], "id": d["session"]["id"]}))
        .unwrap();
        let before = writes_of(&self.fake, "clear_queue").len();
        let reply = self.h.action(action);
        if let Some((steering, follow_up)) = answer {
            self.wait("the clear_queue", |f| {
                writes_of(f, "clear_queue").len() > before
            });
            let id = writes_of(&self.fake, "clear_queue")[before]["id"].clone();
            self.inject(vec![line(json!({"id": id, "type": "response",
                "command": "clear_queue", "success": true,
                "data": {"steering": steering, "followUp": follow_up}}))]);
        }
        futures::executor::block_on(reply)
    }
}

/// Interrupting sends `clear_queue`, then `abort` (as pi's TUI does on
/// Esc; `abort` alone would go on with the queued messages), and replies
/// with the texts taken from the queue. `dequeue` takes them without
/// aborting.
#[test]
fn interrupt_clears_the_queue_then_aborts() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.inject(vec![Update::Synced, line(json!({"type": "agent_start"}))]);
    assert!(can_abort(&deck.data()));

    let r = deck
        .act_answering_queue("abort", Some((json!(["one"]), json!(["two"]))))
        .unwrap();
    assert_eq!(r["steering"], json!(["one"]));
    assert_eq!(r["follow_up"], json!(["two"]));
    let kinds: Vec<Value> = fake.log(|l| {
        l.writes
            .iter()
            .map(|(_, v)| v["type"].clone())
            .filter(|t| t == "clear_queue" || t == "abort")
            .collect()
    });
    assert_eq!(kinds, [json!("clear_queue"), json!("abort")]);
    // The id is this client's own, so only its response is taken.
    let id = writes_of(&fake, "clear_queue")[0]["id"].clone();
    assert!(id.as_str().unwrap().starts_with("babysit-app-"), "{id}");

    // No answer to clear_queue: aborted anyway, nothing to restore, and
    // the failure is a notice.
    let r = deck.act_answering_queue("abort", None).unwrap();
    assert_eq!(r["steering"], json!([]));
    assert_eq!(r["follow_up"], json!([]));
    assert_eq!(writes_of(&fake, "abort").len(), 2);
    // A toast (a warning notice), not a transcript line.
    let d = deck.data();
    assert_eq!(
        d["deck"]["notices"][0]["text"],
        "clear_queue failed: no response"
    );
    assert_eq!(d["deck"]["notices"][0]["level"], "warning");
    assert!(
        !d["current"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["text"] == "clear_queue failed: no response"),
    );

    // `clear_queue` written and answered, `abort` not written: nothing was
    // taken and the run goes on, so the interrupt failed.
    *fake.fail_type.lock().unwrap() = Some("abort".into());
    let e = deck
        .act_answering_queue("abort", Some((json!([]), json!([]))))
        .unwrap_err();
    assert!(e.starts_with("abort not sent"), "{e}");
    assert_eq!(writes_of(&fake, "clear_queue").len(), 3);
    assert_eq!(writes_of(&fake, "abort").len(), 2);
    *fake.fail_type.lock().unwrap() = None;
    // The failed write ended the attachment: live again once resynced.
    deck.wait("the attach after the failed write", |f| {
        f.log(|l| l.attaches.len()) == 2
    });
    deck.inject(vec![Update::Synced]);

    // Dequeue: clear_queue only.
    let r = deck
        .act_answering_queue("dequeue", Some((json!(["a", "b"]), json!([]))))
        .unwrap();
    assert_eq!(r["steering"], json!(["a", "b"]));
    assert_eq!(writes_of(&fake, "clear_queue").len(), 4);
    assert_eq!(writes_of(&fake, "abort").len(), 2);
    // A dequeue pi does not answer fails.
    let e = deck.act_answering_queue("dequeue", None).unwrap_err();
    assert_eq!(e, "clear_queue failed: no response");

    // Not connected: both refused.
    deck.inject(vec![Update::State(ConnState::Reconnecting { offset: 1 })]);
    let e = deck.act_answering_queue("abort", None).unwrap_err();
    assert!(
        e.starts_with("not connected") && e.ends_with("abort not sent"),
        "{e}"
    );
    let e = deck.act_answering_queue("dequeue", None).unwrap_err();
    assert!(e.ends_with("clear_queue not sent"), "{e}");
    assert_eq!(writes_of(&fake, "abort").len(), 2);
}

/// Prompts go through the outbox whether or not the session is connected
/// (`babysit send --key`, no attachment needed); live-only commands
/// (Interrupt) only while connected. A written prompt shows as sent until
/// pi's response accepts it.
#[test]
fn prompts_go_through_the_outbox_connected_or_not() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    // Connecting: the fake attachment never answers (it never works).
    // The composer works anyway, and says the messages wait.
    let d = deck.data();
    assert_eq!(d["session"]["status"], "connecting");
    assert_eq!(d["session"]["connected"], false);
    assert_eq!(d["actions"]["send_prompt"]["enabled"], true);
    assert!(!disabled(&d, "input"), "input disabled while connecting");
    assert!(shown(&d, "header-link-waiting"));
    // An empty prompt is not sent.
    assert!(
        deck.act(json!({"name": "send_prompt", "text": " \n"}))
            .is_err()
    );
    deck.act(json!({"name": "send_prompt", "text": "hello"}))
        .unwrap();
    deck.wait("the prompt", |f| writes_of(f, "prompt").len() == 1);
    let prompts = writes_of(&fake, "prompt");
    assert_eq!(prompts[0]["message"], "hello");
    // Always a steer: pi uses it only while it streams.
    assert_eq!(prompts[0]["streamingBehavior"], "steer");
    // The id is the key, with a prefix of this client's own.
    let id = prompts[0]["id"].as_str().unwrap();
    assert!(
        id.starts_with("babysit-app-") && id.contains("-out-"),
        "{id}"
    );
    assert_eq!(fake.keyed_calls()[0].0, id);
    // Sent, until pi accepts it.
    let d = deck.wait_data("the sent entry", |d| {
        d["session"]["outbox"][0]["sent"] == true
    });
    let item = &d["session"]["outbox"][0];
    assert_eq!(item["text"], "hello");
    assert_eq!(item["can_cancel"], false);
    assert!(shown(&d, "outbox-entry-0-outbox-state"));
    deck.inject(vec![
        Update::Synced,
        line(json!({"type": "response", "id": id, "command": "prompt", "success": true})),
    ]);
    assert_eq!(deck.data()["session"]["outbox"], json!([]));

    // Synced: enabled, and the hint is gone.
    let d = deck.data();
    assert_eq!(d["session"]["connected"], true);
    assert!(!disabled(&d, "input"), "input disabled while live");
    assert!(shown(&d, "header-link-live"));
    // Abort is shown only while there is a run to abort.
    assert!(!can_abort(&d));
    // The first prompt names the untitled session, and the label follows.
    deck.wait("the title", |f| !f.log(|l| l.titles.is_empty()));
    assert_eq!(
        fake.log(|l| l.titles.clone()),
        [(SessionRef::new("local", "s1"), Some("hello".to_owned()))]
    );
    deck.wait_data("the label", |d| d["session"]["label"] == "hello");
    assert_eq!(deck.data()["session"]["title"], "hello");
    deck.inject(vec![line(json!({"type": "agent_start"}))]);
    let d = deck.data();
    assert!(can_abort(&d));
    assert!(!disabled(&d, "input"));
    // While streaming a prompt steers.
    deck.act(json!({"name": "send_prompt", "text": "faster"}))
        .unwrap();
    deck.wait("the steer", |f| writes_of(f, "prompt").len() == 2);
    assert_eq!(writes_of(&fake, "prompt")[1]["streamingBehavior"], "steer");
    // Only the first prompt names it.
    assert_eq!(fake.log(|l| l.titles.len()), 1);

    // Reconnecting: still enabled, with the offset in the status.
    deck.inject(vec![Update::State(ConnState::Reconnecting {
        offset: 4242,
    })]);
    let d = deck.data();
    assert_eq!(d["session"]["status"], "reconnecting");
    assert_eq!(d["session"]["reconnect_offset"], 4242);
    assert_eq!(d["session"]["status_text"], "reconnecting…");
    // In the header, not the transcript.
    let notices = |d: &Value| {
        items(d)
            .iter()
            .filter(|i| i["kind"] == "notice")
            .map(|i| i["text"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(notices(&d), Vec::<String>::new());
    // A step of the reconnect is the header's note until it is live.
    deck.inject(vec![Update::Status("status failed, retrying: down".into())]);
    let d = deck.data();
    assert_eq!(
        d["session"]["connection_note"],
        "status failed, retrying: down"
    );
    assert_eq!(notices(&d), Vec::<String>::new());
    assert!(!disabled(&d, "input"), "input disabled while reconnecting");
    assert_composer(&d, true);
    // A prompt goes anyway; Interrupt is refused (live only).
    deck.act(json!({"name": "send_prompt", "text": "later"}))
        .unwrap();
    deck.wait("the third prompt", |f| writes_of(f, "prompt").len() == 3);
    let e = deck.act(json!({"name": "abort"})).unwrap_err();
    assert!(e.starts_with("not connected"), "{e}");
    assert!(writes_of(&fake, "abort").is_empty());
    // The refusal is a toast (a warning notice), not a transcript line.
    let d = deck.data();
    assert_eq!(d["deck"]["notices"][0]["text"], e);
    assert_eq!(d["deck"]["notices"][0]["level"], "warning");
    assert_eq!(notices(&d), Vec::<String>::new());

    // Live again ("reconnected" only clears the state), then the
    // session exits.
    deck.inject(vec![Update::State(ConnState::Live)]);
    let d = deck.data();
    assert!(!disabled(&d, "input"));
    assert_eq!(d["session"]["connection_note"], "");
    assert_eq!(notices(&d), Vec::<String>::new());
    deck.inject(vec![Update::State(ConnState::Exited(SessionStatus {
        state: SessionState::Stopped("killed".into()),
        output_bytes: 0,
        exit_code: Some(143),
    }))]);
    let d = deck.data();
    assert_eq!(d["session"]["status"], "exited");
    assert_eq!(d["session"]["exited"], true);
    assert_eq!(d["session"]["running"], false);
    assert_eq!(d["session"]["exit_code"], 143);
    assert_eq!(d["session"]["status_text"], "session killed, exit code 143");
    // The exit is the transcript's last line too.
    assert_eq!(notices(&d), ["session killed, exit code 143"]);
    assert_eq!(d["current"]["streaming"], false);
    assert!(disabled(&d, "input"));
    // Ended: no composer, a note instead; nothing is sent.
    assert_composer(&d, false);
    assert_eq!(d["session"]["read_only"], false);
    for a in [
        json!({"name": "send_prompt", "text": "after"}),
        json!({"name": "abort"}),
        json!({"name": "dequeue"}),
    ] {
        let e = deck.act(a.clone()).unwrap_err();
        assert!(e.starts_with("not connected (session killed"), "{a}: {e}");
    }
    assert_eq!(writes_of(&fake, "prompt").len(), 3);
    // The written prompts pi did not answer leave with the session.
    assert_eq!(d["session"]["outbox"], json!([]));
    assert!(writes_of(&fake, "abort").is_empty());
    assert!(writes_of(&fake, "clear_queue").is_empty());

    // A driver error.
    deck.inject(vec![Update::State(ConnState::Error(
        "attach failed: boom".into(),
    ))]);
    let d = deck.data();
    assert_eq!(d["session"]["status"], "error");
    assert_eq!(d["session"]["error"], "attach failed: boom");
    // Prompts still go through the outbox (no attachment needed); live-only
    // commands do not.
    assert_eq!(d["session"]["connected"], false);
    assert!(!can_abort(&d));
}

#[test]
fn default_filter_shows_running_pi_rpc_sessions() {
    let fake = Fake::all_kinds();
    let deck = Deck::new(&fake);
    let d = deck.data();
    let rows = sessions(&d);
    assert!(!rows.is_empty());
    assert!(
        rows.iter()
            .all(|r| r["running"] == true && r["session_kind"] != "process")
    );
    assert!(rows.iter().any(|r| r["host"] != "local"), "across hosts");
    assert_eq!(d["filter"]["is_default"], true);
    assert_eq!(d["filter"]["total"], parse_list(ALL_KINDS).unwrap().len());
}

/// The open session, if any.
fn open_ref(d: &Value) -> Option<SessionRef> {
    let s = &d["session"];
    (s["open"] == true).then(|| item_ref(s))
}

/// Runs `open_adjacent_session` in `direction` until the open session
/// stays: the sessions it opened, in order.
fn walk(deck: &Deck, direction: &str) -> Vec<SessionRef> {
    let mut opened: Vec<SessionRef> = Vec::new();
    loop {
        let before = open_ref(&deck.data());
        deck.act(json!({"name": "open_adjacent_session", "direction": direction}))
            .unwrap();
        let now = open_ref(&deck.data());
        if now == before {
            return opened;
        }
        opened.push(now.expect("a session opened"));
        assert!(opened.len() < 100, "no end: {opened:?}");
    }
}

/// The sessions of the sidebar's rows, in order.
fn row_refs(d: &Value) -> Vec<SessionRef> {
    sessions(d).iter().map(item_ref).collect()
}

#[test]
fn adjacent_sessions_follow_the_sidebar_rows() {
    let fake = Fake::all_kinds();
    // Nothing open: `previous` opens the last row.
    let deck = Deck::new(&fake);
    deck.show_all();
    let rows = row_refs(&deck.data());
    assert!(rows.len() > 3, "{rows:?}");
    deck.act(json!({"name": "open_adjacent_session", "direction": "previous"}))
        .unwrap();
    assert_eq!(open_ref(&deck.data()).as_ref(), rows.last());
    drop(deck);

    // Nothing open: `next` opens the first row, then each row below in
    // turn, and stops at the last.
    let deck = Deck::new(&fake);
    deck.show_all();
    assert_eq!(walk(&deck, "next"), rows);
    // Back up to the first, where it stops.
    let mut up = rows[..rows.len() - 1].to_vec();
    up.reverse();
    assert_eq!(walk(&deck, "previous"), up);
    assert_eq!(open_ref(&deck.data()).as_ref(), rows.first());

    // A closed host section's rows are skipped.
    let d = deck.data();
    let first_host = rows[0].host.clone();
    let other = rows
        .iter()
        .find(|r| r.host != first_host)
        .expect("rows on two hosts")
        .host
        .clone();
    deck.act(json!({"name": "toggle_host", "host": other}))
        .unwrap();
    let shown = row_refs(&deck.data());
    assert!(shown.iter().all(|r| r.host != other));
    assert!(shown.len() < row_refs(&d).len());
    assert_eq!(walk(&deck, "next"), shown[1..]);
    deck.act(json!({"name": "toggle_host", "host": other}))
        .unwrap();

    // The filter's rows only; with the open session filtered out, `next`
    // opens the first row and `previous` the last.
    let open = open_ref(&deck.data()).unwrap();
    deck.act(json!({"name": "set_filter", "field": "hosts", "value": other}))
        .unwrap();
    let filtered = row_refs(&deck.data());
    assert!(!filtered.is_empty() && !filtered.contains(&open));
    assert!(filtered.iter().all(|r| r.host == other));
    assert_eq!(walk(&deck, "next"), filtered);
    deck.act(json!({"name": "open_session", "host": open.host, "id": open.id}))
        .unwrap();
    deck.act(json!({"name": "open_adjacent_session", "direction": "previous"}))
        .unwrap();
    assert_eq!(open_ref(&deck.data()).as_ref(), filtered.last());

    // No rows: nothing opens.
    deck.act(json!({"name": "set_filter", "field": "query", "value": "no such session"}))
        .unwrap();
    assert!(row_refs(&deck.data()).is_empty());
    let before = open_ref(&deck.data());
    deck.act(json!({"name": "open_adjacent_session", "direction": "next"}))
        .unwrap();
    assert_eq!(open_ref(&deck.data()), before);
}

/// User sections head the sidebar, in their order, however it is grouped
/// and whatever the filter shows (an ended session too while Running Only
/// would leave it out). An empty one shows too. A session is in one at
/// most; the keyboard visits each session once; a section can be closed,
/// renamed, moved and deleted (its sessions go back to their own
/// sections); they are saved (Reset Filter keeps them) and loaded at the
/// next start.
#[test]
fn user_sections_head_the_sidebar() {
    let path = scratch_state("sections");
    let fake = Fake::all_kinds();
    let deck = Deck::with_state(&fake, Some(path.clone()));
    deck.show_all();
    let keys = |d: &Value| -> Vec<String> {
        d["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["key"].as_str().unwrap().to_owned())
            .collect()
    };
    let before = keys(&deck.data());
    assert!(!before.iter().any(|k| k.starts_with("section:")));

    // An empty name is refused.
    assert!(
        deck.act(json!({"name": "create_section", "label": "  "}))
            .is_err()
    );
    // A section created with a session, an ended process; then an empty one.
    deck.act(
        json!({"name": "create_section", "label": " Work ", "host": "local", "id": "d1fd-7701ee"}),
    )
    .unwrap();
    deck.act(json!({"name": "create_section", "label": "Later"}))
        .unwrap();
    let d = deck.data();
    let k = keys(&d);
    assert_eq!(k[..3], ["section:s1", "local/d1fd-7701ee", "section:s2"]);
    assert_eq!(d["sessions"][0]["label"], "Work");
    assert_eq!(d["sessions"][0]["count"], 1);
    assert_eq!(d["sessions"][0]["first"], true);
    assert_eq!(d["sessions"][0]["next"], "s2");
    assert_eq!(d["sessions"][2]["prev"], "s1");
    assert_eq!(d["sessions"][2]["empty"], true);
    let r = row(&d, "local", "d1fd-7701ee");
    assert_eq!(r["section"], "s1");
    assert_eq!(r["section_label"], "Work");
    assert_eq!(r["section_choices"][0]["current"], true);
    assert_eq!(r["section_choices"][1]["section"], "s2");

    // Moved into another section: out of the first (one at most).
    deck.act(json!({"name": "move_to_section", "host": "local", "id": "worker-1-1b1802", "section": "s2"}))
        .unwrap();
    deck.act(
        json!({"name": "move_to_section", "host": "local", "id": "d1fd-7701ee", "section": "s2"}),
    )
    .unwrap();
    let d = deck.data();
    let k = keys(&d);
    assert_eq!(
        k[..4],
        [
            "section:s1",
            "section:s2",
            "local/d1fd-7701ee",
            "local/worker-1-1b1802"
        ]
    );
    assert_eq!(d["sessions"][0]["empty"], true);
    // Moved: the other sections are as they were without them.
    let rest: Vec<&String> = before.iter().filter(|b| !k[2..4].contains(b)).collect();
    assert_eq!(k[4..].iter().collect::<Vec<_>>(), rest);
    assert_eq!(k.iter().filter(|x| *x == "local/d1fd-7701ee").count(), 1);

    // The keyboard visits each session once, the sections' first.
    let rows = walk(&deck, "next");
    assert_eq!(
        rows[..2],
        [
            SessionRef::new("local", "d1fd-7701ee"),
            SessionRef::new("local", "worker-1-1b1802")
        ]
    );
    let mut unique = rows.clone();
    unique.sort_by(|a, b| (&a.host, &a.id).cmp(&(&b.host, &b.id)));
    unique.dedup();
    assert_eq!(unique.len(), rows.len());

    // Running Only leaves the ended process out of its own section, not
    // out of a user one; nor does any filter.
    deck.act(json!({"name": "set_filter", "field": "running_only", "value": "true"}))
        .unwrap();
    assert_eq!(keys(&deck.data())[2], "local/d1fd-7701ee");
    deck.act(json!({"name": "set_filter", "field": "query", "value": "no such session"}))
        .unwrap();
    assert_eq!(sessions(&deck.data()).len(), 2);

    // However the sidebar is grouped.
    for group_by in ["kind", "parent"] {
        deck.act(json!({"name": "set_group_by", "value": group_by}))
            .unwrap();
        let k = keys(&deck.data());
        assert_eq!(
            k[..3],
            ["section:s1", "section:s2", "local/d1fd-7701ee"],
            "{group_by}"
        );
        assert_eq!(k.iter().filter(|x| *x == "local/d1fd-7701ee").count(), 1);
    }

    // Closed: the heading stays, its rows are left out.
    deck.act(json!({"name": "toggle_section", "section": "s2"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["sessions"][1]["collapsed"], true);
    assert!(!keys(&d).contains(&"local/d1fd-7701ee".to_owned()));
    deck.act(json!({"name": "toggle_section", "section": "s2"}))
        .unwrap();

    // Renamed and moved up.
    deck.act(json!({"name": "rename_section", "section": "s2", "label": "Now"}))
        .unwrap();
    deck.act(json!({"name": "move_section", "section": "s2", "to": "s1"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(keys(&d)[0], "section:s2");
    assert_eq!(d["sessions"][0]["label"], "Now");
    assert!(
        deck.act(json!({"name": "move_section", "section": "s2", "to": "s9"}))
            .is_err()
    );
    // Moved down, and back up.
    deck.act(json!({"name": "move_section", "section": "s2", "to": "s1"}))
        .unwrap();
    assert_eq!(keys(&deck.data())[0], "section:s1");
    deck.act(json!({"name": "move_section", "section": "s2", "to": "s1"}))
        .unwrap();
    // Into an unknown section: refused, nothing moves.
    assert!(
        deck.act(json!({"name": "move_to_section", "host": "local", "id": "d1fd-7701ee", "section": "s9"}))
            .is_err()
    );
    assert_eq!(row(&deck.data(), "local", "d1fd-7701ee")["section"], "s2");

    // Reset Filter keeps them; they are saved and loaded.
    deck.act(json!({"name": "reset_filter"})).unwrap();
    let saved = crate::filter::SavedState::parse(&std::fs::read_to_string(&path).unwrap())
        .unwrap()
        .0;
    let saved: Vec<(&str, &str, usize)> = saved
        .sections
        .iter()
        .map(|s| (s.id.as_str(), s.name.as_str(), s.sessions.len()))
        .collect();
    assert_eq!(saved, [("s2", "Now", 2), ("s1", "Work", 0)]);
    drop(deck);
    let deck = Deck::with_state(&fake, Some(path.clone()));
    deck.show_all();
    assert_eq!(
        keys(&deck.data())[..4],
        [
            "section:s2",
            "local/d1fd-7701ee",
            "local/worker-1-1b1802",
            "section:s1"
        ]
    );

    // Out of its section; then the section deleted: its sessions go back.
    deck.act(json!({"name": "move_to_section", "host": "local", "id": "d1fd-7701ee"}))
        .unwrap();
    assert_eq!(
        row(&deck.data(), "local", "d1fd-7701ee")["section"],
        Value::Null
    );
    for s in ["s1", "s2"] {
        deck.act(json!({"name": "delete_section", "section": s}))
            .unwrap();
    }
    assert!(!keys(&deck.data()).iter().any(|k| k.starts_with("section")));
}

/// The Section sheet opens for a new section (with the session it will
/// take) or to rename one, and creating or renaming closes it.
#[test]
fn the_section_sheet_creates_and_renames() {
    let fake = Fake::all_kinds();
    let deck = Deck::new(&fake);
    deck.act(json!({"name": "begin_new_section", "host": "local", "id": "d1fd-7701ee"}))
        .unwrap();
    let sheet = deck.data()["app"]["sheets"]["section"].clone();
    assert_eq!(sheet["new"], true);
    assert_eq!(sheet["id"], "d1fd-7701ee");
    deck.act(
        json!({"name": "create_section", "label": "Work", "host": "local", "id": "d1fd-7701ee"}),
    )
    .unwrap();
    assert!(deck.data()["app"]["sheets"]["section"].is_null());
    assert!(
        deck.act(json!({"name": "begin_rename_section", "section": "s9"}))
            .is_err()
    );
    deck.act(json!({"name": "begin_rename_section", "section": "s1"}))
        .unwrap();
    let sheet = deck.data()["app"]["sheets"]["section"].clone();
    assert_eq!(sheet["section"], "s1");
    assert_eq!(sheet["name"], "Work");
    deck.act(json!({"name": "cancel_rename"})).unwrap();
    assert!(deck.data()["app"]["sheets"]["section"].is_null());
    // Deleting the section it renames closes it.
    deck.act(json!({"name": "begin_rename_section", "section": "s1"}))
        .unwrap();
    deck.act(json!({"name": "delete_section", "section": "s1"}))
        .unwrap();
    assert!(deck.data()["app"]["sheets"]["section"].is_null());
    // A new section's id is past every other's: a deleted one's below
    // the last is not reused.
    for name in ["A", "B"] {
        deck.act(json!({"name": "create_section", "label": name}))
            .unwrap();
    }
    deck.act(json!({"name": "delete_section", "section": "s1"}))
        .unwrap();
    deck.act(json!({"name": "create_section", "label": "C"}))
        .unwrap();
    let ids: Vec<Value> = deck.data()["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["kind"] == "section")
        .map(|i| i["section"].clone())
        .collect();
    assert_eq!(ids, [json!("s2"), json!("s3")]);
}

/// Grouped by type, the sidebar has a section per type of session with
/// the same rows, the keyboard follows its order and skips a closed
/// type's rows, and the grouping and the closed types are saved apart
/// from the filter (Reset Filter keeps them) and loaded at the next start.
#[test]
fn sidebar_grouped_by_type() {
    let path = scratch_state("group-by");
    let fake = Fake::all_kinds();
    let deck = Deck::with_state(&fake, Some(path.clone()));
    deck.show_all();
    let d = deck.data();
    assert_eq!(d["group_by"], "host");
    assert_eq!(d["group_by_host"], true);
    assert_eq!(d["group_by_kind"], false);
    assert_eq!(d["group_by_parent"], false);
    let key = |r: &SessionRef| format!("{}/{}", r.host, r.id);
    let mut by_host: Vec<String> = row_refs(&d).iter().map(key).collect();
    by_host.sort();

    deck.act(json!({"name": "set_group_by", "value": "kind"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["group_by"], "kind");
    assert_eq!(d["group_by_host"], false);
    assert_eq!(d["group_by_kind"], true);
    let items = d["sessions"].as_array().unwrap();
    let heads: Vec<&str> = items
        .iter()
        .filter(|i| i["kind"] != "session")
        .map(|i| i["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        heads,
        ["group:agents", "group:subagents", "group:processes"]
    );
    // The same rows, each under its type, in the types' order.
    let rows = row_refs(&d);
    let mut by_kind: Vec<String> = rows.iter().map(key).collect();
    by_kind.sort();
    assert_eq!(by_kind, by_host);
    let section = |kind: &Value| match kind.as_str().unwrap() {
        "agent" => 0,
        "subagent" => 1,
        _ => 2,
    };
    let order: Vec<usize> = sessions(&d)
        .iter()
        .map(|r| section(&r["session_kind"]))
        .collect();
    assert!(order.is_sorted(), "{order:?}");
    assert!(sessions(&d).iter().all(|r| r["host_label"].is_string()));
    assert_eq!(walk(&deck, "next"), rows);

    // A closed type keeps its heading; its rows are left out, also for
    // the keyboard.
    deck.act(json!({"name": "toggle_group", "group": "agents"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["sessions"][0]["collapsed"], true);
    let open: Vec<SessionRef> = row_refs(&d);
    assert!(sessions(&d).iter().all(|r| section(&r["session_kind"]) > 0));
    assert!(open.len() < rows.len());

    // Reset Filter keeps the grouping and the closed types.
    deck.act(json!({"name": "reset_filter"})).unwrap();
    assert_eq!(deck.data()["group_by"], "kind");
    let saved = crate::filter::SavedState::parse(&std::fs::read_to_string(&path).unwrap())
        .unwrap()
        .0;
    assert_eq!(saved.group_by, crate::sessions::GroupBy::Kind);
    assert_eq!(saved.collapsed_groups, ["agents"]);
    assert!(saved.collapsed_hosts.is_empty(), "kept apart");
    drop(deck);

    // Loaded at the next start.
    let deck = Deck::with_state(&fake, Some(path.clone()));
    deck.show_all();
    let d = deck.data();
    assert_eq!(d["group_by_kind"], true);
    assert_eq!(d["sessions"][0]["key"], "group:agents");
    assert_eq!(d["sessions"][0]["collapsed"], true);
    assert_eq!(walk(&deck, "next"), open);

    // By parent: one list without headings, with the same rows.
    deck.act(json!({"name": "set_group_by", "value": "parent"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["group_by"], "parent");
    assert_eq!(d["group_by_parent"], true);
    assert_eq!(d["group_by_kind"], false);
    let items = d["sessions"].as_array().unwrap();
    assert!(items.iter().all(|i| i["kind"] == "session"));
    let rows = row_refs(&d);
    let mut by_parent: Vec<String> = rows.iter().map(key).collect();
    by_parent.sort();
    assert_eq!(by_parent, by_host);
    walk(&deck, "previous");
    assert_eq!(walk(&deck, "next"), rows[1..]);

    // Back to hosts: the hosts' sections again.
    deck.act(json!({"name": "set_group_by", "value": "host"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["sessions"][0]["kind"], "host");
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains("group_by"), "{saved}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn the_sidebar_sorts_by_recent_or_label_and_saves_it() {
    let path = scratch_state("sort-by");
    let fake = Fake::all_kinds();
    let deck = Deck::with_state(&fake, Some(path.clone()));
    deck.show_all();
    let d = deck.data();
    assert_eq!(d["sort_by"], "recent");
    assert_eq!(d["sort_by_label"], false);

    deck.act(json!({"name": "set_group_by", "value": "kind"}))
        .unwrap();
    deck.act(json!({"name": "set_sort_by", "value": "label"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["sort_by"], "label");
    assert_eq!(d["sort_by_label"], true);
    // Within each type's section, the rows by label, case-insensitively.
    let section = |kind: &Value| match kind.as_str().unwrap() {
        "agent" => 0,
        "subagent" => 1,
        _ => 2,
    };
    let rows: Vec<(usize, String)> = sessions(&d)
        .iter()
        .map(|r| {
            (
                section(&r["session_kind"]),
                r["label"].as_str().unwrap().to_lowercase(),
            )
        })
        .collect();
    assert!(rows.is_sorted(), "{rows:?}");

    // Reset Filter keeps it; it is saved and loaded at the next start.
    deck.act(json!({"name": "reset_filter"})).unwrap();
    assert_eq!(deck.data()["sort_by"], "label");
    drop(deck);
    let deck = Deck::with_state(&fake, Some(path.clone()));
    assert_eq!(deck.data()["sort_by"], "label");

    // Back to the default: not written.
    deck.act(json!({"name": "set_sort_by", "value": "recent"}))
        .unwrap();
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains("sort_by"), "{saved}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn the_header_lists_every_session_filtered_or_not() {
    let fake = Fake::all_kinds();
    let deck = Deck::new(&fake);
    let listed = deck.h.with(|e| e.header().listed);
    let all: std::collections::BTreeSet<SessionRef> = parse_list(ALL_KINDS)
        .unwrap()
        .iter()
        .map(|s| SessionRef::new(s.host.clone(), s.id.clone()))
        .collect();
    assert_eq!(*listed, all);
    // More than the default filter shows.
    assert!(row_refs(&deck.data()).len() < all.len());
}

#[test]
fn read_only_kinds_never_attach_or_write() {
    let fake = Fake::all_kinds();
    let deck = Deck::new(&fake);
    deck.show_all();
    let d = deck.data();

    // A pi RPC session that is not ours: read-only transcript from `log`.
    let sub = row_by_kind(&d, "subagent", true);
    deck.open(sub["host"].as_str().unwrap(), sub["id"].as_str().unwrap());
    assert_eq!(fake.log(|l| l.logs.clone()), [(item_ref(&sub), 0)]);
    let d = deck.data();
    assert_eq!(d["session"]["kind"], "subagent");
    assert_eq!(d["session"]["read_only"], true);
    assert_eq!(d["session"]["view"], "transcript");
    deck.inject(vec![
        Update::Tail {
            start: 0,
            output_bytes: 10,
        },
        line(json!({"type": "agent_start"})),
        line(json!({"type": "message_update", "assistantMessageEvent":
            {"type": "text_delta", "contentIndex": 0, "delta": "working"}})),
        line(
            json!({"type": "extension_ui_request", "id": "req-1", "method": "confirm", "title": "ok?"}),
        ),
        Update::Offset(10),
    ]);
    let d = deck.data();
    assert_eq!(d["session"]["live"], true);
    assert_eq!(
        d["session"]["connected"], false,
        "never connected for writing"
    );
    assert!(!can_abort(&d));
    assert!(
        d["current"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["text"] == "working")
    );
    // No composer (the read-only note instead) and every writing action is
    // refused.
    assert_composer(&d, false);
    for a in [
        json!({"name": "send_prompt", "text": "hello"}),
        json!({"name": "abort"}),
        json!({"name": "send_rpc", "rpc": {"type": "get_state"}}),
        json!({"name": "send_rpc", "rpc": {"type": "extension_ui_response", "id": "req-1", "cancelled": true}}),
    ] {
        let e = deck.act(a.clone()).unwrap_err();
        assert!(e.starts_with("read-only session"), "{a}: {e}");
    }

    // A plain process: Log view from `log`, Screen view from screenshots.
    let proc_row = row_by_kind(&deck.data(), "process", true);
    deck.open(
        proc_row["host"].as_str().unwrap(),
        proc_row["id"].as_str().unwrap(),
    );
    assert_eq!(
        fake.open(),
        2,
        "the subagent's stream stays, in the background"
    );
    let d = deck.data();
    assert_eq!(d["session"]["kind"], "process");
    assert_eq!(d["session"]["view_log"], true);
    deck.inject(vec![
        Update::Tail {
            start: 0,
            output_bytes: 4,
        },
        Update::LogLine {
            text: "one".into(),
            start: 0,
        },
        Update::LogLine {
            text: "two".into(),
            start: 4,
        },
        Update::Offset(4),
    ]);
    let d = deck.data();
    assert_eq!(d["log"]["count"], 2);
    assert_eq!(d["log"]["lines"][1]["text"], "two");
    deck.act(json!({"name": "set_view", "view": "screen"}))
        .unwrap();
    let d = deck.wait_data("the screen", |d| d["screen"]["loaded"] == true);
    assert_eq!(d["session"]["view_screen"], true);
    assert_eq!(d["screen"]["text"], "ok");
    assert_eq!(fake.log(|l| l.screenshots.len()), 1);
    deck.act(json!({"name": "set_view", "view": "log"}))
        .unwrap();
    assert!(deck.h.with(|e| matches!(
        &e.shown_conn().unwrap().body,
        Body::Process(p) if p.poller.is_none()
    )));
    // No transcript view for processes.
    assert!(
        deck.act(json!({"name": "set_view", "view": "transcript"}))
            .is_err()
    );
    assert_eq!(deck.data()["session"]["view"], "log");
    assert!(deck.act(json!({"name": "abort"})).is_err());

    // A session not in the list opens read-only too.
    deck.open("local", "unknown");
    assert_eq!(deck.data()["session"]["kind"], "process");

    // Nothing ever attached or wrote.
    assert_eq!(fake.log(|l| l.attaches.len()), 0);
    assert!(fake.log(|l| l.writes.is_empty()));
    assert_eq!(fake.log(|l| l.logs.len()), 3);
}

/// The Screen view of a process that ended takes one screenshot: its screen
/// no longer changes.
#[test]
fn an_ended_process_is_screenshot_once() {
    let fake = Fake::new();
    fake.put_row(row_json("p", None, &["sleep", "1"], "exited", "exited"));
    let p = SessionRef::new("local", "p");
    fake.set_output(&p, b"done\n".to_vec());
    let deck = Deck::new(&fake);
    deck.open("local", "p");
    wait_for("the driver to read the end", || {
        deck.h.with(|e| {
            e.shown_conn()
                .and_then(|o| o.driver.as_ref())
                .is_some_and(|d| d.done.get())
        })
    });
    deck.act(json!({"name": "set_view", "view": "screen"}))
        .unwrap();
    deck.wait_data("the screen", |d| d["screen"]["loaded"] == true);
    // Past the next screenshot of a running process.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(fake.log(|l| l.screenshots.len()), 1);
    // Shown again: one more.
    deck.act(json!({"name": "set_view", "view": "log"}))
        .unwrap();
    deck.act(json!({"name": "set_view", "view": "screen"}))
        .unwrap();
    deck.wait("the second screenshot", |f| {
        f.log(|l| l.screenshots.len()) == 2
    });
}

/// The process view chosen last is the one every process opens with.
#[test]
fn processes_open_in_the_view_chosen_last() {
    let fake = Fake::new();
    for id in ["p", "q"] {
        fake.put_row(row_json(id, None, &["sleep", "9"], "running", "running"));
    }
    let deck = Deck::new(&fake);
    deck.open("local", "p");
    assert_eq!(deck.data()["session"]["view"], "log");
    deck.act(json!({"name": "set_view", "view": "screen"}))
        .unwrap();
    assert_eq!(
        deck.h.with(|e| e.list.process_view),
        crate::filter::SavedView::Screen
    );
    // Another process opens in the Screen view, and polls screenshots.
    deck.open("local", "q");
    let d = deck.wait_data("q's screen", |d| {
        d["session"]["id"] == "q" && d["screen"]["loaded"] == true
    });
    assert_eq!(d["session"]["view"], "screen");
    deck.act(json!({"name": "set_view", "view": "log"}))
        .unwrap();
    // p, still connected, shows the view it had: its connection is only
    // shown again. A new connection to it opens in the view chosen last.
    deck.open("local", "p");
    assert_eq!(deck.data()["session"]["view"], "screen");
    deck.act(json!({"name": "set_view", "view": "log"}))
        .unwrap();
    deck.act(json!({"name": "set_view", "view": "screen"}))
        .unwrap();
    deck.open("local", "q");
    deck.act(json!({"name": "reconnect"})).unwrap();
    assert_eq!(deck.data()["session"]["view"], "screen");
}

#[test]
fn backlog_lists_stay_empty_until_caught_up() {
    let fake = Fake::all_kinds();
    let deck = Deck::new(&fake);
    deck.show_all();
    let sub = row_by_kind(&deck.data(), "subagent", true);
    deck.open(sub["host"].as_str().unwrap(), sub["id"].as_str().unwrap());
    deck.inject(vec![
        Update::Tail {
            start: 100,
            output_bytes: 300,
        },
        Update::Notice {
            level: NoticeLevel::Info,
            text: "early".into(),
        },
        Update::Offset(200),
    ]);
    let d = deck.data();
    assert_eq!(d["session"]["status"], "loading");
    assert_eq!(d["session"]["status_text"], "loading history… 50%");
    assert_eq!(d["current"]["items"], json!([]));
    deck.inject(vec![Update::Offset(300)]);
    let d = deck.data();
    assert_eq!(d["session"]["status"], "live");
    // Caught up: the transcript, after a row for the earlier output.
    let items = d["current"]["items"].as_array().unwrap();
    assert_eq!(
        items[0],
        json!({"key": "earlier", "kind": "earlier", "loading": false})
    );
    assert!(items.len() > 1);
    assert_eq!(d["current"]["prepended"], 0);
}

#[test]
fn stop_needs_a_confirming_call() {
    let fake = Fake::all_kinds();
    let deck = Deck::new(&fake);
    deck.show_all();
    let d = deck.data();
    let sub = row_by_kind(&d, "subagent", true);
    let sub_ref = item_ref(&sub);
    deck.open(&sub_ref.host, &sub_ref.id);

    let r = deck.act(target("stop_session", &sub)).unwrap();
    assert_eq!(r["confirm"], true);
    assert!(fake.log(|l| l.kills.is_empty()), "the first call only asks");
    let d = deck.data();
    // One pending state: `$.deck.confirm_stop` (and the row's flag).
    assert!(d["session"].get("stop_pending").is_none());
    assert_eq!(d["deck"]["confirm_stop"]["id"], sub_ref.id.as_str());
    assert_eq!(d["session"]["stop_label"], "Confirm Stop");
    assert_eq!(d["deck"]["confirm_stop"]["kind"], "subagent");
    assert_eq!(d["deck"]["confirm_stop"]["read_only"], true);
    assert_eq!(d["deck"]["confirm_stop"]["owned_elsewhere"], true);
    // What the confirmation sheet names.
    assert_eq!(
        d["deck"]["confirm_stop"]["label"],
        sub["label"].as_str().unwrap()
    );
    assert!(d["deck"]["confirm_stop"]["host_label"].is_string());
    // The sheet asks; no notice.
    assert_eq!(d["deck"]["notices"][0], Value::Null);
    // cancel_stop drops it.
    deck.act(json!({"name": "cancel_stop"})).unwrap();
    assert_eq!(deck.data()["deck"]["confirm_stop"], Value::Null);
    deck.act(target("stop_session", &sub)).unwrap();
    assert_eq!(
        deck.data()["deck"]["confirm_stop"]["id"],
        sub_ref.id.as_str()
    );
    // Loading earlier output (a list scrolled to its start runs it) does
    // not cancel it.
    deck.act(json!({"name": "load_earlier"})).unwrap();
    assert_eq!(
        deck.data()["deck"]["confirm_stop"]["id"],
        sub_ref.id.as_str()
    );
    // Another action in between cancels it.
    deck.act(json!({"name": "set_filter", "field": "query", "value": ""}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["session"]["stop_label"], "Stop");
    assert_eq!(d["deck"]["confirm_stop"], Value::Null);
    assert_eq!(d["deck"]["notices"][0], Value::Null);
    deck.act(target("stop_session", &sub)).unwrap();
    assert!(fake.log(|l| l.kills.is_empty()));
    // The second click of a double-click (on the place where Confirm Stop
    // appears) is ignored: the Stop stays pending.
    let r = deck.act(target("stop_session", &sub)).unwrap();
    assert_eq!(r["confirm"], true);
    assert!(fake.log(|l| l.kills.is_empty()));
    assert_eq!(
        deck.data()["deck"]["confirm_stop"]["id"],
        sub_ref.id.as_str()
    );
    // The confirming call kills it.
    std::thread::sleep(super::CONFIRM_DELAY);
    deck.act(target("stop_session", &sub)).unwrap();
    assert_eq!(
        fake.log(|l| l.kills.clone()),
        std::slice::from_ref(&sub_ref)
    );
    assert_eq!(deck.data()["deck"]["confirm_stop"], Value::Null);

    // A process row also needs two calls, and a Stop of another session
    // does not confirm it.
    let proc_row = row_by_kind(&deck.data(), "process", true);
    assert_eq!(proc_row["can_stop"], true);
    assert_eq!(proc_row["stop_pending"], false);
    deck.act(target("stop_session", &proc_row)).unwrap();
    assert_eq!(fake.log(|l| l.kills.len()), 1);
    // The sidebar row asks for the confirmation, not the open session's
    // header.
    let d = deck.data();
    let pending = sessions(&d)
        .iter()
        .find(|r| r["key"] == proc_row["key"])
        .cloned()
        .unwrap();
    assert_eq!(pending["stop_pending"], true);
    assert_eq!(pending["can_stop"], false);
    assert_eq!(d["session"]["stop_label"], "Stop");
    deck.act(json!({"name": "stop_session", "host": "local", "id": "unknown"}))
        .unwrap();
    deck.act(target("stop_session", &proc_row)).unwrap();
    assert_eq!(fake.log(|l| l.kills.len()), 1);
    std::thread::sleep(super::CONFIRM_DELAY);
    deck.act(target("stop_session", &proc_row)).unwrap();
    assert_eq!(
        fake.log(|l| l.kills.last().cloned()),
        Some(item_ref(&proc_row))
    );

    // A session not in the list needs confirming too.
    deck.act(json!({"name": "stop_session", "host": "local", "id": "unknown"}))
        .unwrap();
    assert_eq!(fake.log(|l| l.kills.len()), 2);
}

#[test]
fn stop_on_a_deck_session_needs_confirming() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    let stop = json!({"name": "stop_session", "host": "local", "id": "s1"});
    deck.act(stop.clone()).unwrap();
    assert!(fake.log(|l| l.kills.is_empty()), "the first call only asks");
    std::thread::sleep(super::CONFIRM_DELAY);
    deck.act(stop).unwrap();
    assert_eq!(
        fake.log(|l| l.kills.clone()),
        [SessionRef::new("local", "s1")]
    );
}

#[test]
fn open_waits_for_the_first_list() {
    let fake = Fake::new();
    let h = Engine::spawn(SharedTransport::new(fake.clone()), None);
    // Sent at once: opened with its kind from the list (deck: attached).
    futures::executor::block_on(h.action(Action::OpenSession {
        host: "local".into(),
        id: "s1".into(),
    }))
    .unwrap();
    wait_for("the attach", || {
        fake.log(|l| l.attaches.clone()) == [SessionRef::new("local", "s1")]
    });
    assert!(fake.log(|l| l.logs.is_empty()));
}

fn scratch_state(name: &str) -> std::path::PathBuf {
    let dir =
        std::env::temp_dir().join(format!("babysit-app-engine-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir.join("state.json")
}

/// A collapsible's toggle is kept per session in the state file and shows
/// in `$.session.collapsibles` of that session alone, after a restart too.
#[test]
fn collapsible_toggles_are_persisted_per_session() {
    let path = scratch_state("collapsibles");
    let fake = Fake::new();
    let deck = Deck::with_state(&fake, Some(path.clone()));
    deck.open("local", "s1");
    assert_eq!(deck.data()["session"]["collapsibles"], json!({}));
    let set = |id: &str, open: bool| {
        deck.act(json!({"name": "set_collapsible", "host": "local", "id": id,
            "key": "children", "open": open}))
            .unwrap();
    };
    set("s1", true);
    set("s1", false);
    set("s2", true);
    assert_eq!(
        deck.data()["session"]["collapsibles"],
        json!({"children": false})
    );
    let saved = crate::filter::SavedState::parse(&std::fs::read_to_string(&path).unwrap())
        .unwrap()
        .0;
    let kept: Vec<_> = saved
        .collapsibles
        .iter()
        .map(|c| (c.id.as_str(), c.key.as_str(), c.open))
        .collect();
    assert_eq!(kept, [("s1", "children", false), ("s2", "children", true)]);
    drop(deck);

    let deck = Deck::with_state(&fake, Some(path.clone()));
    deck.open("local", "s2");
    assert_eq!(
        deck.data()["session"]["collapsibles"],
        json!({"children": true})
    );
}

#[test]
fn filter_changes_are_persisted() {
    let path = scratch_state("save");
    let fake = Fake::all_kinds();
    let deck = Deck::with_state(&fake, Some(path.clone()));
    assert!(!path.exists(), "nothing written until the filter changes");
    deck.act(json!({"name": "set_filter", "field": "query", "value": "worker"}))
        .unwrap();
    deck.act(json!({"name": "toggle_filter", "field": "kinds", "value": "process"}))
        .unwrap();
    deck.act(json!({"name": "toggle_host", "host": "ts://yusuke-t4"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["filter"]["query"], "worker");
    assert_eq!(d["filter"]["kind_process"], true);
    assert!(
        sessions(&d)
            .iter()
            .all(|r| r["id"].as_str().unwrap().contains("worker"))
    );
    let saved = crate::filter::SavedState::parse(&std::fs::read_to_string(&path).unwrap())
        .unwrap()
        .0;
    assert_eq!(saved.filter.query, "worker");
    assert!(
        saved
            .filter
            .kinds
            .contains(&crate::sessions::SessionKind::Process)
    );
    assert_eq!(saved.collapsed_hosts, ["ts://yusuke-t4"]);

    // Bad values are errors (shown as a notice). (Unknown fields are not a
    // `FilterField`: the action does not parse.)
    let e = deck
        .act(json!({"name": "set_filter", "field": "kinds", "value": "robot"}))
        .unwrap_err();
    assert_eq!(deck.data()["deck"]["notices"][0]["text"], e);

    deck.act(json!({"name": "reset_filter"})).unwrap();
    assert_eq!(deck.data()["filter"]["is_default"], true);
    let saved = crate::filter::SavedState::parse(&std::fs::read_to_string(&path).unwrap())
        .unwrap()
        .0;
    assert_eq!(saved.filter, Default::default());
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// A state file of a version with color tags loads without a notice:
/// the tags are ignored, no copy of the file is kept, and the file is
/// saved again without them.
#[test]
fn a_state_file_with_color_tags_loads_without_them() {
    let path = scratch_state("tags");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text = r#"{"filter": {"kinds": ["deck"], "running_only": false},
        "collapsed_hosts": ["ts://h1"],
        "tags": {"local/s1": {"color": "red", "seen": 1},
                 "local/s2": {"color": "teal", "seen": 1}}}"#;
    std::fs::write(&path, text).unwrap();
    let fake = Fake::new();
    let deck = Deck::with_state(&fake, Some(path.clone()));
    let d = deck.data();
    assert_eq!(d["deck"]["notices"][0], Value::Null);
    assert_eq!(d["filter"]["kinds"], json!(["agent"]));
    assert_eq!(d["filter"]["running_only"], false);
    assert!(!path.with_file_name("state.json.bad").exists());
    deck.act(json!({"name": "toggle_host", "host": "ts://h2"}))
        .unwrap();
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains("tags"), "{saved}");
    let saved = crate::filter::SavedState::parse(&saved).unwrap().0;
    assert_eq!(saved.collapsed_hosts, ["ts://h1", "ts://h2"]);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// A host's label is babysit's (`babysit host-label`): read from each
/// host whose list is followed, set and cleared with `rename_host`, and
/// shown wherever the app names the host, while host rows keep its own
/// name.
#[test]
fn host_labels_are_read_set_shown_and_cleared() {
    let fake = Fake::all_kinds();
    fake.log
        .lock()
        .unwrap()
        .labels
        .insert("local".into(), "Studio Mac".into());
    let deck = Deck::new(&fake);
    deck.show_all();
    let host_row = |d: &Value, host: &str| {
        d["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["kind"] == "host" && r["host"] == host)
            .cloned()
            .unwrap_or(Value::Null)
    };
    let item = |d: &Value, host: &str| {
        d["host_items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["host"] == host)
            .cloned()
            .unwrap_or(Value::Null)
    };
    let filter_label = |d: &Value, host: &str| {
        d["filter"]["host_items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["host"] == host)
            .map(|i| i["label"].clone())
            .unwrap()
    };
    // Read from the host once its list is followed.
    let d = deck.wait_data("the label of local", |d| {
        host_row(d, "local")["label"] == "Studio Mac"
    });
    assert_eq!(host_row(&d, "local")["name"], "This Mac");
    assert_eq!(item(&d, "local")["custom_label"], "Studio Mac");
    let d = deck.wait_data("the remote host", |d| {
        !item(d, "ts://yusuke-t4").is_null() && !host_row(d, "ts://yusuke-t4").is_null()
    });
    assert_eq!(
        item(&d, "ts://yusuke-t4"),
        json!({"host": "ts://yusuke-t4", "name": "yusuke-t4", "label": "yusuke-t4",
               "custom_label": null})
    );

    // Set on the host, and shown at once.
    deck.act(json!({"name": "rename_host", "host": "ts://yusuke-t4", "label": " GPU  box "}))
        .unwrap();
    assert_eq!(
        fake.log(|l| l.labels.get("ts://yusuke-t4").cloned()),
        Some("GPU  box".into())
    );
    let d = deck.data();
    let h = host_row(&d, "ts://yusuke-t4");
    assert_eq!(h["label"], "GPU box");
    assert_eq!(h["name"], "yusuke-t4");
    assert_eq!(h["custom_label"], "GPU box");
    assert_eq!(item(&d, "ts://yusuke-t4")["label"], "GPU box");
    assert_eq!(filter_label(&d, "ts://yusuke-t4"), "GPU box");

    // The open session's host and its Stop confirmation name it so.
    let r = sessions(&d)
        .into_iter()
        .find(|r| r["host"] == "ts://yusuke-t4" && r["running"] == true)
        .unwrap();
    deck.act(target("open_session", &r)).unwrap();
    let d = deck.wait_data("the open session", |d| d["session"]["open"] == true);
    assert_eq!(d["session"]["host_label"], "GPU box");
    deck.act(target("stop_session", &r)).unwrap();
    assert_eq!(deck.data()["deck"]["confirm_stop"]["host_label"], "GPU box");
    deck.act(json!({"name": "cancel_stop"})).unwrap();

    // A label set elsewhere shows once it is read again.
    fake.log
        .lock()
        .unwrap()
        .labels
        .insert("ts://yusuke-t4".into(), "Render box".into());
    deck.wait_data("the label set elsewhere", |d| {
        host_row(d, "ts://yusuke-t4")["label"] == "Render box"
    });

    // An empty label clears it on the host.
    deck.act(json!({"name": "rename_host", "host": "ts://yusuke-t4", "label": " "}))
        .unwrap();
    assert_eq!(fake.log(|l| l.labels.get("ts://yusuke-t4").cloned()), None);
    let d = deck.data();
    let h = host_row(&d, "ts://yusuke-t4");
    assert_eq!(h["label"], "yusuke-t4");
    assert_eq!(h["custom_label"], Value::Null);
    assert_eq!(filter_label(&d, "ts://yusuke-t4"), "yusuke-t4");
    // A host is needed.
    assert!(
        deck.act(json!({"name": "rename_host", "host": " ", "label": "x"}))
            .is_err()
    );
}

/// A label read that was out when a rename started (babysit answered it
/// with the old label) does not undo the rename when it answers after it.
#[test]
fn a_label_read_older_than_a_rename_does_not_undo_it() {
    let fake = Fake::new();
    fake.log
        .lock()
        .unwrap()
        .labels
        .insert("local".into(), "Old".into());
    fake.hold_label_reads.store(true, Ordering::SeqCst);
    let deck = Deck::new(&fake);
    wait_for("a label read", || {
        fake.label_reads.load(Ordering::SeqCst) > 0
    });
    let label = |deck: &Deck| {
        deck.h
            .with(|e| e.list.host_labels.get("local").map(str::to_owned))
    };
    deck.act(json!({"name": "rename_host", "host": "local", "label": "New"}))
        .unwrap();
    assert_eq!(label(&deck).as_deref(), Some("New"));
    // The read answers now, with what it read before the rename.
    fake.hold_label_reads.store(false, Ordering::SeqCst);
    let reads = fake.label_reads.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(label(&deck).as_deref(), Some("New"));
    // Reads started after the rename are taken.
    fake.log
        .lock()
        .unwrap()
        .labels
        .insert("local".into(), "Elsewhere".into());
    wait_for("the next read", || {
        fake.label_reads.load(Ordering::SeqCst) > reads
            && label(&deck).as_deref() == Some("Elsewhere")
    });
}

#[test]
fn saved_filter_is_loaded() {
    let path = scratch_state("load");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        r#"{"filter": {"query": "make", "kinds": ["process"], "running_only": false, "hosts": ["ts://yusuke-t4"]}}"#,
    )
    .unwrap();
    let fake = Fake::all_kinds();
    let deck = Deck::with_state(&fake, Some(path.clone()));
    let d = deck.data();
    assert_eq!(d["filter"]["query"], "make");
    assert_eq!(d["filter"]["host_choice"], "ts://yusuke-t4");
    let rows = sessions(&d);
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0]["command"], "/bin/zsh -c make test");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn last_session_is_saved_and_restored() {
    let path = scratch_state("restore");
    let fake = Fake::new();
    let deck = Deck::with_state(&fake, Some(path.clone()));
    deck.open("local", "s1");
    let saved = crate::filter::SavedState::parse(&std::fs::read_to_string(&path).unwrap())
        .unwrap()
        .0;
    assert_eq!(
        saved.last_session,
        Some(crate::filter::SavedSession {
            host: "local".into(),
            id: "s1".into()
        })
    );
    drop(deck);

    // The next start reopens it.
    let deck = Deck::with_state(&fake, Some(path.clone()));
    deck.act(json!({"name": "restore_session"})).unwrap();
    let d = deck.data();
    assert_eq!(d["session"]["open"], true);
    assert_eq!(d["session"]["id"], "s1");
    drop(deck);

    // A read-only state file (`ui render --live`) is loaded, never written.
    let before = std::fs::read_to_string(&path).unwrap();
    let h = Engine::spawn(
        SharedTransport::new(fake.clone()),
        Some(StateFile::read_only(path.clone())),
    );
    futures::executor::block_on(h.call(Method::Action(Action::OpenSession {
        host: "local".into(),
        id: "s2".into(),
    })))
    .unwrap();
    // Wait until it has opened (after the first list), when the app would
    // save it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let d = futures::executor::block_on(h.state()).unwrap();
        if d["session"]["id"] == "s2" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "s2 did not open");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    drop(h);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

    // A session that is gone is not opened.
    std::fs::write(
        &path,
        r#"{"last_session": {"host": "local", "id": "gone"}}"#,
    )
    .unwrap();
    let deck = Deck::with_state(&fake, Some(path.clone()));
    deck.act(json!({"name": "restore_session"})).unwrap();
    assert_eq!(deck.data()["session"]["open"], false);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn invalid_state_file_falls_back_to_defaults() {
    let path = scratch_state("invalid");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{ nope").unwrap();
    let fake = Fake::all_kinds();
    let deck = Deck::with_state(&fake, Some(path.clone()));
    let d = deck.data();
    assert_eq!(d["filter"]["is_default"], true);
    assert_eq!(d["deck"]["notices"][0]["level"], "error");
    // Moved aside, never overwritten: the next save writes a new file.
    let bad = path.with_file_name("state.json.bad");
    assert_eq!(std::fs::read_to_string(&bad).unwrap(), "{ nope");
    assert!(!path.exists());
    deck.act(json!({"name": "toggle_filter", "field": "running_only"}))
        .unwrap();
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("running_only")
    );
    assert_eq!(std::fs::read_to_string(&bad).unwrap(), "{ nope");
    // Written through a file beside it, which is gone.
    assert!(!path.with_file_name("state.json.tmp").exists());
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// A state file with a value this version of the app cannot read (a newer one's kind)
/// keeps everything else, and a copy of it is kept before it is saved
/// again.
#[test]
fn a_state_file_with_unknown_values_keeps_the_others() {
    let path = scratch_state("unknown-values");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text = r#"{"filter": {"kinds": ["deck", "robot"], "running_only": false},
        "collapsed_hosts": ["ts://h1"]}"#;
    std::fs::write(&path, text).unwrap();
    let fake = Fake::new();
    let deck = Deck::with_state(&fake, Some(path.clone()));
    let d = deck.data();
    assert_eq!(d["deck"]["notices"][0]["level"], "warning");
    assert_eq!(d["filter"]["kinds"], json!(["agent"]));
    assert_eq!(d["filter"]["running_only"], false);
    let bad = path.with_file_name("state.json.bad");
    assert_eq!(std::fs::read_to_string(&bad).unwrap(), text);
    deck.act(json!({"name": "toggle_host", "host": "ts://h2"}))
        .unwrap();
    let saved = crate::filter::SavedState::parse(&std::fs::read_to_string(&path).unwrap())
        .unwrap()
        .0;
    assert_eq!(saved.collapsed_hosts, ["ts://h1", "ts://h2"]);
    assert_eq!(saved.filter.kinds, [crate::sessions::SessionKind::Agent]);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// Applies the events of `rx` received so far to `data`; the last revision.
fn drain(
    rx: &mut futures::channel::mpsc::UnboundedReceiver<Event>,
    data: &mut Value,
    rev: &mut u64,
    patches: &mut usize,
) {
    while let Ok(e) = rx.try_recv() {
        match e {
            Event::Snapshot {
                rev: r, data: d, ..
            } => {
                *data = d;
                *rev = r;
            }
            Event::Patch { rev: r, ops, .. } => {
                assert_eq!(r, *rev + 1, "revisions follow each other");
                for op in &ops {
                    patch::apply(data, op).unwrap();
                }
                *rev = r;
                *patches += 1;
            }
        }
    }
}

/// The header of the last event of `rx` received so far, if any.
fn last_header(
    rx: &mut futures::channel::mpsc::UnboundedReceiver<Event>,
    last: &mut Option<SessionHeader>,
) {
    while let Ok(e) = rx.try_recv() {
        *last = Some(match e {
            Event::Snapshot { header, .. } | Event::Patch { header, .. } => header,
        });
    }
}

/// A window that does not take its events for a while (its main thread is
/// busy, the app is in the background) has a bounded number waiting,
/// whatever five hosts report meanwhile, and ends up with the state of the
/// engine once it takes them; so does a pane. A subscription without the
/// bound shows how many there were.
#[test]
fn a_window_that_falls_behind_catches_up() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    let mut all = deck.h.subscribe();
    let pane = Some(SessionRef::new("local", "s2"));
    let mut windows = [None, pane].map(|s| (deck.h.window_events(s.clone()), s, Value::Null, 0));
    let mut seed = 7_u64;
    let mut next = move |n: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 33) % n
    };
    let take = |w: &mut super::WindowEvents, data: &mut Value, last: &mut u64| {
        let mut n = 0;
        while let Some(e) = w.try_next() {
            n += 1;
            match e {
                Event::Snapshot { rev, data: d, .. } => {
                    assert!(rev >= *last);
                    (*data, *last) = (d, rev);
                }
                Event::Patch { rev, ops, .. } => {
                    assert_eq!(rev, *last + 1);
                    *last = rev;
                    for op in &ops {
                        patch::apply(data, op).unwrap();
                    }
                }
            }
        }
        n
    };
    let (mut most, mut snapshots) = (0, 0);
    for round in 0..6 {
        // Hundreds of rows from five hosts at once, as after a long
        // suspension, then many small changes.
        for i in 0..150 {
            let big = i == 0 && round % 2 == 1;
            let (a, b, c) = (next(40), next(5), next(1000));
            deck.h.with(move |e| {
                let mut rows: Vec<Arc<SessionInfo>> = e.list.sessions.to_vec();
                let n = if big { 100 } else { 1 };
                for k in 0..n {
                    for h in 0..if big { 5 } else { 1 } {
                        let id = format!("r{}", if big { k } else { a });
                        let host = format!("ts://w{}", if big { h } else { b });
                        rows.retain(|r| big || r.id != id || r.host != host);
                        if big || c % 4 != 0 {
                            rows.push(Arc::new(
                                SessionInfo::from_value(json!({"id": id, "host": host,
                                    "state": "running", "title": format!("t{c}"),
                                    "started_at": "2020-01-01T00:00:00Z", "cmd": ["sh"]}))
                                .unwrap(),
                            ));
                        }
                    }
                }
                if !big && c % 50 == 0 {
                    rows.truncate(60);
                }
                let mut seen = HashSet::new();
                rows.retain(|r| seen.insert((r.host.clone(), r.id.clone())));
                e.set_sessions(rows, true, &std::collections::BTreeSet::new());
                e.publish();
            });
        }
        for (w, session, data, last) in &mut windows {
            let waited = take(w, data, last);
            most = most.max(waited);
            wait_for("the window to catch up", || {
                snapshots += take(w, data, last);
                let now = futures::executor::block_on(deck.h.call(Method::State {
                    uses: None,
                    min_rev: None,
                    session: session.clone(),
                }));
                *data == now.unwrap()["value"]
            });
        }
    }
    let mut unbounded = 0;
    while all.try_recv().is_ok() {
        unbounded += 1;
    }
    eprintln!("waiting: {most} at most, {unbounded} without the bound");
    assert!(unbounded > 600, "{unbounded}");
    assert!(most <= super::events::MAX_EVENTS + 1, "{most}");
    assert!(snapshots > 0);
}

/// Every event carries the header of its revision: clients learn the open
/// session from it, not from `$`.
#[test]
fn events_carry_the_session_header() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    let mut rx = deck.h.subscribe();
    let mut header = None;
    wait_for("the snapshot", || {
        last_header(&mut rx, &mut header);
        header.is_some()
    });
    let h = header.clone().unwrap();
    assert_eq!(h.session, None);
    assert_eq!(h.status, super::Status::None);
    assert!(h.list_loaded, "Deck::new waits for the list");
    deck.open("local", "s1");
    wait_for("the open session", || {
        last_header(&mut rx, &mut header);
        header.as_ref().unwrap().session == Some(SessionRef::new("local", "s1"))
    });
    let h = header.clone().unwrap();
    assert_eq!(h.status, super::Status::Connecting);
    assert!(!h.status.settled());
    // Readiness (`ui render --live` waits for it) is typed too.
    deck.inject(vec![Update::Synced]);
    wait_for("the live session", || {
        last_header(&mut rx, &mut header);
        header.as_ref().unwrap().status == super::Status::Live
    });
    assert!(header.unwrap().status.settled());
    // (Every publish checks the header against `$`: see `publish`.)
}

/// The window's keys of `$` are never built by the engine.
#[test]
fn the_engine_builds_no_window_key() {
    let mut keys: Vec<&str> = super::data::DATA_KEYS.to_vec();
    for k in crate::ui::WINDOW_ROOTS {
        assert!(!keys.contains(k), "{k}");
    }
    keys.extend(crate::ui::WINDOW_ROOTS);
    keys.sort_unstable();
    let mut roots = crate::ui::DATA_ROOTS.to_vec();
    roots.sort_unstable();
    assert_eq!(keys, roots);
}

#[test]
fn subscribers_get_a_snapshot_then_coalesced_patches() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    let mut rx = deck.h.subscribe();
    let (mut data, mut rev, mut patches) = (Value::Null, 0, 0);
    wait_for("the snapshot", || {
        drain(&mut rx, &mut data, &mut rev, &mut patches);
        !data.is_null()
    });
    assert_eq!(patches, 0);
    let mut state = deck.data();
    state.as_object_mut().unwrap().remove("input");
    assert_eq!(data, state);

    // An action's reply names the revision that shows it.
    let r = deck
        .act(json!({"name": "toggle_host", "host": "local"}))
        .unwrap();
    let shown = r["rev"].as_u64().unwrap();
    assert!(shown > rev);
    drain(&mut rx, &mut data, &mut rev, &mut patches);
    assert!(rev >= shown, "the patch is sent before the reply");
    assert_eq!(
        data["sessions"][0]["collapsed"], true,
        "{:#}",
        data["sessions"][0]
    );

    // A burst of updates: fewer patches than updates, same end state.
    deck.open("local", "s1");
    deck.inject(vec![Update::Synced]);
    let before = patches;
    for i in 0..200 {
        deck.inject(vec![Update::Notice {
            level: NoticeLevel::Info,
            text: format!("m{i}"),
        }]);
    }
    let mut state = deck.data();
    state.as_object_mut().unwrap().remove("input");
    wait_for("the patches to catch up", || {
        drain(&mut rx, &mut data, &mut rev, &mut patches);
        data == state
    });
    assert!(patches - before < 100, "{} patches", patches - before);
}

const SESSION_FIXTURES: [(&str, &[u8]); 2] = [
    (
        "pi-session",
        include_bytes!("../../tests/fixtures/pi-session.jsonl"),
    ),
    (
        "pi-session-tools",
        include_bytes!("../../tests/fixtures/pi-session-tools.jsonl"),
    ),
];

/// Runs `f` on the engine and publishes. The patch the subscriber `rx`
/// gets equals the diff of the data model rebuilt whole before and after;
/// `client` (the subscriber's copy) follows it.
fn step(
    deck: &Deck,
    rx: &mut futures::channel::mpsc::UnboundedReceiver<Event>,
    client: &mut Value,
    f: impl FnOnce(&mut Engine) + Send + 'static,
) {
    // Patches published before (e.g. by the actions of `deck.open`).
    while let Ok(ev) = rx.try_recv() {
        if let Event::Patch { ops, .. } = ev {
            for op in &ops {
                patch::apply(client, op).unwrap();
            }
        }
    }
    let id = deck.h.client_id();
    let (before, after) = deck.h.with(move |e| {
        let before = e.data_with(e.client_uses(id));
        f(e);
        e.mark();
        e.publish();
        let uses = e.client_uses(id);
        assert_eq!(
            e.publishing.published(uses),
            Some(&e.data_with(uses)),
            "published data model"
        );
        (before, e.data_with(uses))
    });
    let expected = patch::diff(&before, &after);
    let mut got = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        match ev {
            Event::Patch { ops, .. } => {
                for op in &ops {
                    patch::apply(client, op).unwrap();
                }
                got.push(ops);
            }
            Event::Snapshot { .. } => panic!("a second snapshot"),
        }
    }
    match &got[..] {
        [] => assert!(expected.is_empty(), "no patch for {expected:#?}"),
        [ops] => patch::assert_same(&before, ops, &after),
        more => panic!("{} patches for one step", more.len()),
    }
    assert_eq!(client, &after);
}

/// A list of `n` sessions, every third a pi session, on three hosts.
fn many_rows(n: usize) -> Vec<Arc<SessionInfo>> {
    (0..n).map(|i| many_row(i, 0)).collect()
}

/// Row `i` of [`many_rows`], changed for the `version`th time.
fn many_row(i: usize, version: usize) -> Arc<SessionInfo> {
    let host = ["local", "ts://h1", "ts://h2"][i % 3];
    let pi = i.is_multiple_of(3);
    let running = (i + version).is_multiple_of(4);
    let row = json!({
        "id": format!("r{i}"),
        "host": host,
        "state": if running { "running" } else { "exited" },
        "title": (version % 3 == 1).then(|| format!("Title {}", (i * 7 + version) % 50)),
        "started_at": format!("2026-01-01T00:{:02}:{:02}Z", i / 60 % 60, i % 60),
        "cmd": if pi { json!(["pi", "--mode", "rpc"]) } else { json!(["sleep", "9"]) },
    });
    Arc::new(SessionInfo::from_value(row).unwrap())
}

/// `$.all_sessions` built from its changes is what it is built whole,
/// whatever changes and in whatever order (each publish compares them in
/// tests), and so is what a client patches.
#[test]
fn all_sessions_follow_any_change() {
    let fake = Fake::all_kinds();
    let deck = Deck::new(&fake);
    deck.show_all();
    let mut rx = deck.h.subscribe();
    let mut client = Value::Null;
    let (mut rev, mut n) = (0, 0);
    wait_for("the snapshot", || {
        drain(&mut rx, &mut client, &mut rev, &mut n);
        !client.is_null()
    });
    let mut rows = many_rows(60);
    let mut next = rows.len();
    // xorshift: the same changes at each run.
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut random = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    for turn in 0..600 {
        let (what, a, b) = (random(16), random(1000), random(1000));
        match what {
            0..=2 => {
                for _ in 0..=a % 3 {
                    rows.insert(b % (rows.len() + 1), many_row(next, a));
                    next += 1;
                }
            }
            3 | 4 if rows.len() > 20 => {
                rows.remove(a % rows.len());
                rows.remove(b % rows.len());
            }
            // Rows change, some far apart.
            5..=7 => {
                for at in [a % rows.len(), b % rows.len()] {
                    let i = rows[at].id[1..].parse().unwrap();
                    rows[at] = many_row(i, turn);
                }
            }
            8 => {
                let (a, b) = (a % rows.len(), b % rows.len());
                rows.swap(a, b);
            }
            // A stream that reconnects: every row read again.
            9 => rows = rows.iter().map(|r| Arc::new((**r).clone())).collect(),
            _ => {}
        }
        let (list, session) = (rows.clone(), rows[a % rows.len()].clone());
        let session = SessionRef::new(session.host.clone(), session.id.clone());
        let change = move |e: &mut Engine| {
            use crate::sessions::{GroupBy, SortBy, UserSection};
            if what < 10 {
                return e.set_sessions(list, true, &std::collections::BTreeSet::new());
            }
            let l = &mut e.list;
            match what {
                10 => {
                    l.filter.running_only = a % 2 == 0;
                    l.filter.query = ["", "r1", "title"][b % 3].into();
                }
                11 => {
                    l.group_by = [GroupBy::Host, GroupBy::Kind, GroupBy::Parent][a % 3];
                    l.sort_by = [SortBy::Recent, SortBy::Label][b % 2];
                }
                12 => {
                    for u in &mut l.user_sections {
                        u.sessions.retain(|s| *s != session);
                    }
                    if a % 4 == 0 || l.user_sections.is_empty() {
                        l.user_sections.push(UserSection {
                            id: format!("s{turn}"),
                            name: format!("Section {turn}"),
                            collapsed: false,
                            sessions: vec![session],
                        });
                    } else if a % 4 == 1 {
                        l.user_sections.remove(0);
                    } else {
                        l.user_sections[0].sessions.push(session);
                    }
                }
                13 => {
                    l.host_labels.set("ts://h1", (a % 2 == 0).then_some("One"));
                }
                14 => {
                    e.pending_stop =
                        (a % 2 == 0).then(|| super::actions::PendingStop::new(session.clone()));
                    if b % 2 == 0 {
                        e.waiting.insert(session, Vec::new());
                    } else {
                        e.waiting.clear();
                    }
                }
                _ => {
                    e.open_session(session);
                    e.close_shown();
                }
            }
        };
        // Publishing compares them; the client follows its patches.
        let (now, rev_now) = deck.h.with(move |e| {
            e.publish();
            change(e);
            e.mark();
            e.publish();
            (e.data()["all_sessions"].clone(), e.publishing.rev)
        });
        drain(&mut rx, &mut client, &mut rev, &mut n);
        if rev == rev_now {
            assert_eq!(client["all_sessions"], now, "turn {turn}");
        }
    }
}

/// What a switch and a changed row cost does not grow with the list.
#[test]
fn a_switch_builds_only_the_rows_it_changes() {
    let fake = Fake::all_kinds();
    let deck = Deck::new(&fake);
    deck.show_all();
    let work = |f: Box<dyn FnOnce(&mut Engine) + Send>| {
        deck.h.with(move |e| {
            let uses = crate::ui::DataUses::ALL;
            e.publish();
            let before = e.publishing.all_sessions_work(uses);
            f(e);
            e.mark();
            e.publish();
            let after = e.publishing.all_sessions_work(uses);
            (after.0 - before.0, after.1 - before.1)
        })
    };
    let of = |i: usize| {
        let r = many_row(i, 0);
        SessionRef::new(r.host.clone(), r.id.clone())
    };
    let mut seen = Vec::new();
    for n in [30, 900] {
        work(Box::new(move |e| {
            e.set_sessions(many_rows(n), true, &std::collections::BTreeSet::new());
        }));
        let open = |i: usize| -> Box<dyn FnOnce(&mut Engine) + Send> {
            let s = of(i);
            Box::new(move |e| {
                e.open_session(s);
                e.close_shown();
            })
        };
        work(open(0));
        let switch = work(open(n - 3));
        // Two rows far apart.
        let change = work(Box::new(move |e| {
            let mut rows = e.list.sessions.clone();
            rows[1] = many_row(1, 4);
            rows[n - 1] = many_row(n - 1, 4);
            e.set_sessions(rows, true, &std::collections::BTreeSet::new());
        }));
        seen.push((switch, change));
    }
    assert_eq!(seen[0], ((2, 0), (2, 2)), "(built, classified)");
    assert_eq!(seen[1], seen[0], "the same with 30 times the sessions");
}

/// Published patches are the full diff's, while recorded sessions stream
/// into a read-only transcript, the fields in use change, earlier output is
/// loaded, and the list and filter change. The transcript rebuilt from the
/// raw lines equals the one built from parsed lines.
#[test]
fn patches_equal_the_full_diff_on_recorded_sessions() {
    use crate::framing::Framer;
    use crate::pi::reducer::apply;
    use crate::transcript::Transcript;
    use crate::ui::DataUses;
    for (name, fixture) in SESSION_FIXTURES {
        let fake = Fake::all_kinds();
        let deck = Deck::new(&fake);
        deck.show_all();
        let mut rx = deck.h.subscribe();
        let mut client = Value::Null;
        let (mut rev, mut n) = (0, 0);
        wait_for("the snapshot", || {
            drain(&mut rx, &mut client, &mut rev, &mut n);
            !client.is_null()
        });
        let sub = row_by_kind(&deck.data(), "subagent", true);
        deck.open(sub["host"].as_str().unwrap(), sub["id"].as_str().unwrap());
        let frames = Framer::new(0).push(fixture);
        let (early, late) = frames.split_at(frames.len() / 2);
        let start = late[0].start;
        // None of the optional fields (the built-in UI reads only
        // `result`, for images).
        futures::executor::block_on(deck.h.call(Method::Uses(DataUses::NONE))).unwrap();
        step(&deck, &mut rx, &mut client, move |e| {
            e.apply_shown(vec![Update::Tail {
                start,
                output_bytes: start,
            }])
        });
        for f in late {
            let (bytes, start, end) = (f.bytes.clone(), f.start, f.end);
            step(&deck, &mut rx, &mut client, move |e| {
                e.apply_shown(vec![Update::Frame { bytes, start, end }])
            });
        }
        // The subscriber's copy: its client reads none of them.
        let d = client.clone();
        let items = d["current"]["items"].as_array().unwrap();
        assert_eq!(items[0]["kind"], "earlier", "{name}");
        assert!(items.iter().all(|i| i.get("result").is_none()));
        assert!(sessions(&d).iter().all(|r| r.get("raw").is_none()));
        // No optional field, then every field again: every
        // row is built again.
        step(&deck, &mut rx, &mut client, |e| {
            e.clients.insert(0, DataUses::NONE);
        });
        step(&deck, &mut rx, &mut client, |e| {
            e.clients.insert(0, DataUses::ALL);
        });
        let d = deck.data();
        assert!(sessions(&d).iter().all(|r| r.get("raw").is_some()));
        assert!(
            d["current"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i.get("result").is_some_and(|r| !r.is_null())),
            "{name}"
        );
        // Load earlier: rebuilt from the raw lines, as from parsed lines.
        let earlier = early.to_vec();
        step(&deck, &mut rx, &mut client, move |e| {
            e.prepend_shown(earlier, 0)
        });
        // The records a transcript omits change nothing, not even the key
        // source: the history does not keep them.
        let mut parsed = Transcript::new();
        for f in frames
            .iter()
            .filter(|f| !crate::pi::omitted(&Line::parse(&f.bytes)))
        {
            Update::Frame {
                bytes: f.bytes.clone(),
                start: f.start,
                end: f.end,
            }
            .apply_to(&mut parsed);
        }
        // The same items as applying the parsed lines plainly (only the
        // keys differ).
        let mut plain = Transcript::new();
        for f in &frames {
            apply(&mut plain, &Line::parse(&f.bytes));
        }
        let shown = |t: &Transcript| {
            t.items
                .iter()
                .map(|i| {
                    let mut v = i.to_value();
                    v.as_object_mut().unwrap().remove("key");
                    v
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(shown(&parsed), shown(&plain));
        let all_bytes: Vec<u8> = frames
            .iter()
            .flat_map(|f| f.bytes.iter().copied().chain(*b"\n"))
            .collect();
        assert!(deck.h.with(move |e| {
            let open = e.shown_conn().unwrap();
            // The history keeps what a rebuild needs, no more.
            open.transcript == parsed
                && open
                    .replay()
                    .is_some_and(|r| r.history.bytes.len() <= all_bytes.len())
        }));
        // Items change in place (settle), the filter and the list change.
        step(&deck, &mut rx, &mut client, |e| {
            e.shown_conn_mut().unwrap().transcript.settle()
        });
        // The open session's row gets a title; a row Stop waits for its
        // confirmation, then is dropped.
        let open = SessionRef::new(sub["host"].as_str().unwrap(), sub["id"].as_str().unwrap());
        let o = open.clone();
        step(&deck, &mut rx, &mut client, move |e| {
            let mut rows = e.list.sessions.clone();
            let i = rows
                .iter()
                .position(|r| r.host == o.host && r.id == o.id)
                .unwrap();
            let mut row = (*rows[i]).clone();
            row.title = Some("Renamed".into());
            rows[i] = Arc::new(row);
            e.set_sessions(rows, true, &Default::default());
        });
        assert_eq!(deck.data()["session"]["label"], "Renamed", "{name}");
        step(&deck, &mut rx, &mut client, move |e| {
            e.pending_stop = Some(PendingStop::new(open))
        });
        step(&deck, &mut rx, &mut client, |e| e.pending_stop = None);
        step(&deck, &mut rx, &mut client, |e| {
            e.change_filter(|f| f.set(crate::filter::FilterField::Query, "rpc"))
                .unwrap()
        });
        step(&deck, &mut rx, &mut client, |e| {
            let mut rows = e.list.sessions.clone();
            rows.pop();
            e.set_sessions(rows, true, &Default::default());
        });
        step(&deck, &mut rx, &mut client, |e| {
            e.list.collapsed_hosts.push("local".into())
        });
        step(&deck, &mut rx, &mut client, |e| {
            e.clients.insert(0, DataUses::NONE);
        });
        step(&deck, &mut rx, &mut client, |e| e.close_shown());
    }
}

/// Published patches are the full diff's for what the other test does not
/// change: a process's Log and Screen views (while its backlog is read and
/// after), notices, the busy state, hosts, list errors and a pending Stop,
/// and the open session changing kind (process, read-only transcript,
/// deck), each kind leaving `$.log`, `$.screen` and `$.current` as the
/// next one has them.
#[test]
fn patches_equal_the_full_diff_across_kinds_and_actions() {
    use crate::framing::Framer;
    let fake = Fake::all_kinds();
    let deck = Deck::new(&fake);
    deck.show_all();
    let mut rx = deck.h.subscribe();
    let mut client = Value::Null;
    let (mut rev, mut n) = (0, 0);
    wait_for("the snapshot", || {
        drain(&mut rx, &mut client, &mut rev, &mut n);
        !client.is_null()
    });
    // Sessions open without a driver (closed before it runs): only the
    // steps change the engine.
    let open = |row: &Value, client: &mut Value, rx: &mut _| {
        let session = item_ref(row);
        step(&deck, rx, client, move |e| {
            e.open_session(session);
            e.close_shown();
        });
    };

    // A process: its backlog, then its Log and Screen views.
    let process = row_by_kind(&deck.data(), "process", true);
    open(&process, &mut client, &mut rx);
    step(&deck, &mut rx, &mut client, |e| {
        e.apply_shown(vec![
            Update::Tail {
                start: 0,
                output_bytes: 8,
            },
            Update::LogLine {
                text: "one".into(),
                start: 0,
            },
            Update::Offset(4),
        ])
    });
    assert_eq!(deck.data()["log"]["lines"], json!([]), "still reading");
    step(&deck, &mut rx, &mut client, |e| {
        e.apply_shown(vec![
            Update::LogLine {
                text: "two".into(),
                start: 4,
            },
            Update::Offset(8),
        ])
    });
    assert_eq!(deck.data()["log"]["count"], 2);
    step(&deck, &mut rx, &mut client, |e| {
        let s = e.shown.clone().unwrap();
        e.set_view(&s, View::Screen).unwrap()
    });
    let screenshot = parse_screenshot(
        br#"{"cols":4,"rows":1,"screen_seq":1,"cells":[{"char":"$","col":0,"row":0}]}"#,
    )
    .unwrap();
    step(&deck, &mut rx, &mut client, move |e| {
        if let Some(Body::Process(p)) = e.shown_conn_mut().map(|o| &mut o.body) {
            p.screen = Some(screenshot);
        }
    });
    assert_eq!(deck.data()["screen"]["loaded"], true);
    step(&deck, &mut rx, &mut client, |e| {
        if let Some(Body::Process(p)) = e.shown_conn_mut().map(|o| &mut o.body) {
            p.screen_error = Some("screenshot failed".into());
        }
    });
    step(&deck, &mut rx, &mut client, |e| {
        let s = e.shown.clone().unwrap();
        e.set_view(&s, View::Log).unwrap()
    });
    step(&deck, &mut rx, &mut client, |e| {
        e.apply_shown(vec![Update::State(ConnState::Exited(SessionStatus {
            state: SessionState::Stopped("exited".into()),
            output_bytes: 8,
            exit_code: Some(0),
        }))])
    });

    // Notices, the busy state, hosts, list errors, a pending Stop.
    step(&deck, &mut rx, &mut client, |e| {
        e.notify(NoticeLevel::Info, "started")
    });
    step(&deck, &mut rx, &mut client, |e| {
        let _ = e.fail("it failed");
    });
    step(&deck, &mut rx, &mut client, |e| {
        e.busy = Some("stopping…".into())
    });
    step(&deck, &mut rx, &mut client, |e| e.busy = None);
    step(&deck, &mut rx, &mut client, |e| {
        e.list.hosts.push("ts://new".into())
    });
    step(&deck, &mut rx, &mut client, |e| {
        e.list.list_error = Some("new: unreachable".into())
    });
    let pending = item_ref(&process);
    step(&deck, &mut rx, &mut client, move |e| {
        e.pending_stop = Some(PendingStop::new(pending))
    });
    assert_eq!(deck.data()["deck"]["confirm_stop"]["kind"], "process");
    step(&deck, &mut rx, &mut client, |e| e.cancel_pending_stop());

    // A read-only transcript replaces the process: no log, no screen.
    let sub = row_by_kind(&deck.data(), "subagent", true);
    open(&sub, &mut client, &mut rx);
    let d = deck.data();
    assert_eq!(d["log"]["count"], 0);
    assert_eq!(d["screen"]["loaded"], false);
    let frames = Framer::new(0).push(SESSION_FIXTURES[0].1);
    let start = frames[frames.len() / 2].start;
    step(&deck, &mut rx, &mut client, move |e| {
        e.apply_shown(vec![Update::Tail {
            start,
            output_bytes: start,
        }])
    });
    for f in frames.iter().skip(frames.len() / 2).take(20) {
        let (bytes, start, end) = (f.bytes.clone(), f.start, f.end);
        step(&deck, &mut rx, &mut client, move |e| {
            e.apply_shown(vec![Update::Frame { bytes, start, end }])
        });
    }
    assert_eq!(deck.data()["current"]["items"][0]["kind"], "earlier");

    // A deck session (just started, as New opens it): no `earlier` row,
    // the transcript starts again.
    step(&deck, &mut rx, &mut client, |e| {
        e.open_session_as(
            SessionRef::new("local", "started"),
            crate::agent::SessionClass::Agent {
                agent: crate::agent::AgentId::Pi,
                access: crate::agent::Access::Control,
                child: false,
            },
        );
        e.close_shown();
    });
    step(&deck, &mut rx, &mut client, |e| {
        e.apply_shown(vec![Update::Synced, line(json!({"type": "agent_start"}))])
    });
    assert_eq!(deck.data()["session"]["connected"], true);
    step(&deck, &mut rx, &mut client, |e| e.close_shown());
}

/// A transport with `babysit events`: the test feeds each host's stream,
/// and `babysit hosts` answers once released.
#[derive(Clone, Default)]
struct Events {
    streams: Arc<
        Mutex<std::collections::HashMap<String, futures::channel::mpsc::UnboundedSender<Vec<u8>>>>,
    >,
    hosts_released: Arc<std::sync::atomic::AtomicBool>,
    /// The hosts `babysit hosts` reports offline (the others online).
    offline: Arc<Mutex<Vec<String>>>,
    /// `list` calls (none while each stream starts with `hello`, unless
    /// ended rows are needed).
    lists: Arc<AtomicUsize>,
    /// What `list` answers by host (it fails for other hosts), and the
    /// hosts and scopes it was called with.
    ended: Arc<Mutex<std::collections::HashMap<String, Vec<Value>>>>,
    listed: Arc<Mutex<Vec<(String, crate::transport::SessionScope)>>>,
}

impl Events {
    /// Sends a line on `host`'s stream, once it is open.
    fn send(&self, host: &str, line: Value) {
        wait_for(&format!("the stream of {host}"), || {
            self.streams.lock().unwrap().contains_key(host)
        });
        let mut bytes = line.to_string().into_bytes();
        bytes.push(b'\n');
        let _ = self.streams.lock().unwrap()[host].unbounded_send(bytes);
    }
    /// Ends `host`'s stream.
    fn end(&self, host: &str) {
        wait_for(&format!("the stream of {host}"), || {
            self.streams.lock().unwrap().remove(host).is_some()
        });
    }
}

impl Transport for Events {
    async fn status(&self, _: &SessionRef) -> Result<SessionStatus> {
        anyhow::bail!("not here")
    }
    fn attach(&self, _: &SessionRef, _: u64) -> Result<Attachment> {
        anyhow::bail!("not here")
    }
    fn log(&self, _: &SessionRef, _: u64, _: bool) -> Result<LogStream> {
        anyhow::bail!("not here")
    }
    async fn screenshot(&self, _: &SessionRef) -> Result<Screen> {
        anyhow::bail!("not here")
    }
    fn events(&self, host: &str, _: crate::transport::SessionScope) -> Result<LogStream> {
        use futures::{StreamExt as _, TryStreamExt as _};
        let (tx, rx) = futures::channel::mpsc::unbounded::<Vec<u8>>();
        self.streams.lock().unwrap().insert(host.to_owned(), tx);
        Ok(LogStream {
            reader: Box::pin(rx.map(Ok::<_, std::io::Error>).into_async_read()),
            guard: Box::new(()),
        })
    }
    async fn list(
        &self,
        host: &str,
        scope: crate::transport::SessionScope,
    ) -> Result<Vec<SessionInfo>> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        self.listed.lock().unwrap().push((host.to_owned(), scope));
        let rows = self.ended.lock().unwrap().get(host).cloned();
        let Some(rows) = rows else {
            anyhow::bail!("events instead")
        };
        Ok(rows
            .into_iter()
            .map(|mut r| {
                r["host"] = json!(host);
                SessionInfo::from_value(r).unwrap()
            })
            .collect())
    }
    async fn hosts(&self, _known: &[String]) -> Result<Vec<RemoteHost>> {
        while !self.hosts_released.load(Ordering::SeqCst) {
            async_io::Timer::after(Duration::from_millis(5)).await;
        }
        Ok(reported(
            &["ts://h1".into(), "ts://h2".into()],
            &self.offline,
        ))
    }
    async fn run(&self, _: &RunSpec) -> Result<SessionRef> {
        anyhow::bail!("not here")
    }
    async fn kill(&self, _: &SessionRef) -> Result<()> {
        anyhow::bail!("not here")
    }
}

/// The local list shows before `babysit hosts` answers; each host's first
/// list shows at once; the list is loaded once every known host reported
/// (a list or an error); later changes are gathered.
#[test]
fn host_lists_show_at_once_and_load_when_every_host_reported() {
    let t = Events::default();
    let h = Engine::spawn(SharedTransport::new(t.clone()), None);
    let data = || futures::executor::block_on(h.state()).unwrap();
    let wait = |what: &str, f: &dyn Fn(&Value) -> bool| {
        let end = Instant::now() + TIMEOUT;
        loop {
            let d = data();
            if f(&d) {
                return d;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}: {d:#}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let row = |id: &str, state: &str| {
        json!({"id": id, "state": state,
            "started_at": "2020-01-01T00:00:00Z", "cmd": ["pi", "--mode", "rpc"]})
    };
    let listed = |d: &Value, id: &str| sessions(d).iter().any(|r| r["id"] == id);

    let sent = Instant::now();
    t.send("local", json!({"type": "hello", "protocol": 1}));
    t.send(
        "local",
        json!({"type": "snapshot", "sessions": [row("a", "running")]}),
    );
    let d = wait("the local list", &|d| listed(d, "a"));
    assert!(
        sent.elapsed() < super::list::LIST_COALESCE / 2,
        "a host's first list is not held back ({:?})",
        sent.elapsed()
    );
    assert_eq!(
        d["hosts"],
        json!(["local"]),
        "`babysit hosts` has not answered"
    );
    assert_eq!(d["deck"]["list_loaded"], false);

    t.hosts_released.store(true, Ordering::SeqCst);
    t.send("ts://h1", json!({"type": "hello", "protocol": 1}));
    t.send(
        "ts://h1",
        json!({"type": "snapshot", "sessions": [row("b", "running")]}),
    );
    let d = wait("the list of h1", &|d| listed(d, "b"));
    assert_eq!(d["deck"]["list_loaded"], false, "h2 has not reported");
    // Hosts with events are never polled.
    assert_eq!(t.lists.load(Ordering::SeqCst), 0);
    // A stream that ends before `hello`: the host is tried with `babysit
    // list` (which fails here, so it is down).
    t.end("ts://h2");
    let d = wait("every host", &|d| d["deck"]["list_loaded"] == true);
    assert!(
        d["deck"]["list_error"]
            .as_str()
            .is_some_and(|e| e.contains("event stream ended")),
        "{d:#}"
    );
    assert!(listed(&d, "a") && listed(&d, "b"));

    // A later change is applied after the others it may come with.
    let sent = Instant::now();
    t.send(
        "local",
        json!({"type": "changed", "session": row("a", "exited")}),
    );
    wait("the change", &|d| !listed(d, "a"));
    assert!(sent.elapsed() >= super::list::LIST_COALESCE / 2);
}

/// Sessions that start and end all day do not pile up: with Running Only
/// on, an ended one goes unless something needs it, and with it off, the
/// ones that ended before the list's window go. Each is seen ended first.
#[test]
fn ended_sessions_do_not_pile_up() {
    let t = Events::default();
    let h = Engine::spawn(SharedTransport::new(t.clone()), None);
    let call = |m: Method| futures::executor::block_on(h.call(m)).unwrap();
    let rows = || -> Vec<(String, bool)> {
        let d = call(Method::State {
            uses: None,
            min_rev: None,
            session: None,
        });
        let all = d["value"]["all_sessions"].as_array().cloned();
        all.unwrap_or_default()
            .iter()
            .map(|r| (r["id"].as_str().unwrap().into(), r["running"] == true))
            .collect()
    };
    let row = |id: &str, state: &str, changed: &str| {
        json!({"id": id, "state": state, "last_change": changed,
            "started_at": "2020-01-01T00:00:00Z", "cmd": ["pi", "--mode", "rpc"]})
    };
    let (old, new) = ("2020-01-01T00:00:00Z", "2999-01-01T00:00:00Z");
    t.send("local", json!({"type": "hello", "protocol": 1}));
    let first = [row("stays", "running", old), row("kept", "running", old)];
    t.send("local", json!({"type": "snapshot", "sessions": first}));
    wait_for("the list", || rows().len() == 2);
    call(Method::Action(Action::CreateSection {
        label: "Kept".into(),
        host: Some("local".into()),
        id: Some("kept".into()),
    }));
    let change = |id: &str, state: &str, at: &str| {
        t.send(
            "local",
            json!({"type": "changed", "session": row(id, state, at)}),
        );
    };
    let run = |name: &str, at: &str| {
        for i in 0..500 {
            change(&format!("{name}{i}"), "running", at);
            change(&format!("{name}{i}"), "exited", at);
        }
    };
    change("kept", "exited", old);
    let left = |want: &[(&str, bool)]| {
        let want: Vec<(String, bool)> = want.iter().map(|(id, r)| ((*id).into(), *r)).collect();
        move || {
            let mut rows = rows();
            rows.sort();
            rows == want
        }
    };
    for round in 0..3 {
        run(&format!("a{round}-"), new);
        wait_for("the ended sessions", || rows().len() > 2);
        wait_for("them gone", left(&[("kept", false), ("stays", true)]));
    }

    call(Method::Action(Action::SetFilter {
        field: crate::filter::FilterField::RunningOnly,
        value: "false".into(),
    }));
    run("b", old);
    change("recent", "running", new);
    change("recent", "exited", new);
    wait_for("the ended sessions", || rows().len() > 3);
    let want = [("kept", false), ("recent", false), ("stays", true)];
    wait_for("the old ones gone", left(&want));
}

/// A session's `activity` reaches its `$.sessions` row as the events
/// stream reports it: `busy` while it is busy, not when it is idle or
/// cleared. (Rows of every kind carry it: see `crate::sessions`.)
#[test]
fn session_rows_follow_the_reported_activity() {
    let t = Events::default();
    let h = Engine::spawn(SharedTransport::new(t.clone()), None);
    let call = |m: Method| futures::executor::block_on(h.call(m)).unwrap();
    let row = |activity: Value| {
        let mut r = json!({"id": "p", "state": "running",
            "started_at": "2020-01-01T00:00:00Z", "cmd": ["pi", "--mode", "rpc"]});
        if !activity.is_null() {
            r["activity"] = activity;
        }
        r
    };
    let shown = |d: &Value| {
        sessions(d)
            .iter()
            .find(|r| r["id"] == "p")
            .map(|r| (r["activity"].clone(), r["busy"].clone()))
    };
    t.send("local", json!({"type": "hello", "protocol": 1}));
    t.send(
        "local",
        json!({"type": "snapshot", "sessions": [row(json!("busy"))]}),
    );
    wait_for("the busy row", || {
        shown(
            &call(Method::State {
                uses: None,
                min_rev: None,
                session: None,
            })["value"],
        ) == Some((json!("busy"), json!(true)))
    });
    for (activity, want) in [
        (json!("idle"), (json!("idle"), json!(false))),
        (json!("busy"), (json!("busy"), json!(true))),
        // Cleared.
        (Value::Null, (Value::Null, json!(false))),
    ] {
        t.send(
            "local",
            json!({"type": "changed", "session": row(activity.clone())}),
        );
        wait_for(&format!("activity {activity}"), || {
            shown(
                &call(Method::State {
                    uses: None,
                    min_rev: None,
                    session: None,
                })["value"],
            ) == Some(want.clone())
        });
    }
}

/// A host's ended rows that were read for one session, and went as nothing
/// needed them, are read again once the filter shows ended sessions, each
/// time it does.
#[test]
fn ended_rows_that_went_are_read_again() {
    let t = Events::default();
    let row = |id: &str, state: &str| {
        json!({"id": id, "state": state, "last_change": "2999-01-01T00:00:00Z",
            "started_at": "2020-01-01T00:00:00Z", "cmd": ["pi", "--mode", "rpc"]})
    };
    let ended = vec![row("linked", "exited"), row("other", "exited")];
    t.ended.lock().unwrap().insert("local".into(), ended);
    t.hosts_released.store(true, Ordering::SeqCst);
    let h = Engine::spawn(SharedTransport::new(t.clone()), None);
    let call = |m: Method| futures::executor::block_on(h.call(m)).unwrap();
    let has = |id: &str| {
        let d = call(Method::State {
            uses: None,
            min_rev: None,
            session: None,
        });
        let all = d["value"]["all_sessions"].as_array().cloned();
        all.unwrap_or_default().iter().any(|r| r["id"] == id)
    };
    let running_only = |on: bool| {
        call(Method::Action(Action::SetFilter {
            field: crate::filter::FilterField::RunningOnly,
            value: on.to_string(),
        }));
    };
    for host in ["local", "ts://h1", "ts://h2"] {
        t.send(host, json!({"type": "hello", "protocol": 1}));
        t.send(host, json!({"type": "snapshot", "sessions": []}));
    }
    call(Method::Action(Action::OpenLink {
        host: "local".into(),
        id: "linked".into(),
        from: None,
    }));
    wait_for("the linked session", || has("linked"));
    wait_for("the other one gone", || !has("other"));
    for _ in 0..2 {
        running_only(false);
        wait_for("the other one again", || has("other"));
        std::thread::sleep(crate::watch::ENDED_GRACE * 2);
        assert!(has("other"), "the filter shows it");
        running_only(true);
        wait_for("the other one gone again", || !has("other"));
        assert!(has("linked"), "it is open");
    }
}

/// The hosts' streams hold the sessions that run: the ended ones are read
/// (once per host, with `babysit list`) only when needed: for a link to a
/// session the stream does not have (found, or not found once they are
/// in), and for every host once the filter shows ended sessions.
#[test]
fn ended_rows_are_read_once_when_needed() {
    let t = Events::default();
    let row = |id: &str, state: &str| {
        json!({"id": id, "state": state,
            "started_at": "2020-01-01T00:00:00Z", "cmd": ["pi", "--mode", "rpc"]})
    };
    {
        let mut ended = t.ended.lock().unwrap();
        ended.insert("local".into(), vec![row("old", "exited")]);
        ended.insert("ts://h1".into(), vec![row("gone", "exited")]);
        ended.insert("ts://h2".into(), vec![]);
    }
    t.hosts_released.store(true, Ordering::SeqCst);
    let h = Engine::spawn(SharedTransport::new(t.clone()), None);
    let data = || futures::executor::block_on(h.state()).unwrap();
    let act = |a: Action| futures::executor::block_on(h.call(Method::Action(a))).unwrap();
    let wait = |what: &str, f: &dyn Fn(&Value) -> bool| {
        let end = Instant::now() + TIMEOUT;
        loop {
            let d = data();
            if f(&d) {
                return d;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}: {d:#}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    for host in ["local", "ts://h1", "ts://h2"] {
        t.send(host, json!({"type": "hello", "protocol": 1}));
        t.send(
            host,
            json!({"type": "snapshot", "sessions": [row(&format!("{host}-run"), "running")]}),
        );
    }
    wait("every host", &|d| d["deck"]["list_loaded"] == true);
    assert_eq!(t.lists.load(Ordering::SeqCst), 0, "nothing needs them");
    assert_eq!(data()["deck"]["ended_loading"], false);

    // A link to a session that ended before h1's stream started.
    act(Action::OpenLink {
        host: "ts://h1".into(),
        id: "gone".into(),
        from: None,
    });
    wait("the linked session", &|d| d["session"]["id"] == "gone");
    let scope = crate::transport::SessionScope::RECENT.cmd_max(Some(crate::watch::CMD_MAX));
    assert_eq!(*t.listed.lock().unwrap(), [("ts://h1".to_owned(), scope)]);
    // h1's ended rows are in: a session it does not list is looked up in
    // its full list, which does not have it either: not found.
    act(Action::OpenLink {
        host: "ts://h1".into(),
        id: "nope".into(),
        from: None,
    });
    wait("not found", &|d| {
        d["deck"]["notices"].as_array().is_some_and(|n| {
            n.iter().any(|n| {
                n["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("session nope not found"))
            })
        })
    });
    assert_eq!(
        *t.listed.lock().unwrap(),
        [
            ("ts://h1".to_owned(), scope),
            ("ts://h1".to_owned(), crate::transport::SessionScope::ALL)
        ]
    );

    // The filter shows ended sessions: the other hosts' are read.
    act(Action::SetFilter {
        field: crate::filter::FilterField::RunningOnly,
        value: "false".into(),
    });
    let d = wait("the ended rows", &|d| {
        d["deck"]["ended_loading"] == false && sessions(d).iter().any(|r| r["id"] == "old")
    });
    assert!(sessions(&d).iter().any(|r| r["id"] == "gone"));
    assert!(sessions(&d).iter().any(|r| r["id"] == "local-run"));
    std::thread::sleep(super::list::LIST_COALESCE / 4);
    let mut hosts: Vec<String> = t
        .listed
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, s)| *s == scope)
        .map(|(h, _)| h.clone())
        .collect();
    hosts.sort();
    assert_eq!(hosts, ["local", "ts://h1", "ts://h2"], "once per host");
}

/// At start, the hosts of the stored `babysit hosts` answer are followed
/// at once, not after `babysit hosts` answers again (on iOS that call
/// alone took about a second before any host's list was asked for).
#[test]
fn stored_hosts_are_followed_before_babysit_hosts_answers() {
    let dir = scratch_store("hosts-at-once");
    let spawn = |t: &Events| {
        Engine::spawn_with(
            SharedTransport::new(t.clone()),
            super::Options {
                state: Some(StateFile::read_write(dir.with_extension("json"))),
                store: Some(dir.clone()),
                observe_only: false,
                ..Default::default()
            },
        )
    };
    let t = Events::default();
    t.hosts_released.store(true, Ordering::SeqCst);
    let h = spawn(&t);
    for host in ["local", "ts://h1", "ts://h2"] {
        t.send(host, json!({"type": "hello", "protocol": 1}));
        t.send(host, json!({"type": "snapshot", "sessions": []}));
    }
    wait_for("every host", || {
        let d = futures::executor::block_on(h.state()).unwrap();
        d["deck"]["list_loaded"] == true
    });
    futures::executor::block_on(h.call(Method::Action(Action::Flush))).unwrap();
    drop(h);
    wait_for("the store's lock", || {
        std::fs::File::open(dir.join("lock")).is_ok_and(|f| f.try_lock().is_ok())
    });

    // `babysit hosts` does not answer: the stored hosts' streams start.
    let t = Events::default();
    let h = spawn(&t);
    wait_for("the stored hosts' streams", || {
        let streams = t.streams.lock().unwrap();
        streams.contains_key("ts://h1") && streams.contains_key("ts://h2")
    });
    assert!(!t.hosts_released.load(Ordering::SeqCst));
    drop(h);
    clean(&dir);
}

/// The host item of `host` in the sidebar, if it shows.
fn host_item(d: &Value, host: &str) -> Option<Value> {
    d["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "host" && i["host"] == host)
        .cloned()
}

/// A host item's state: connected, connecting, offline.
fn host_state(item: &Value) -> [bool; 3] {
    ["connected", "connecting", "offline"].map(|k| item[k].as_bool().unwrap())
}

/// A host `babysit hosts` reports offline (a node that was terminated but
/// is still registered) is not dialed: it fails at once, `offline`, and
/// counts as reported for the list to be loaded. Reported online again,
/// it is followed (connecting, then connected); reported offline again,
/// its watcher goes and its rows stay.
#[test]
fn hosts_reported_offline_are_not_dialed() {
    let t = Events::default();
    t.offline.lock().unwrap().push("ts://h2".into());
    t.hosts_released.store(true, Ordering::SeqCst);
    let h = Engine::spawn(SharedTransport::new(t.clone()), None);
    let data = || futures::executor::block_on(h.state()).unwrap();
    let wait = |what: &str, f: &dyn Fn(&Value) -> bool| {
        let end = Instant::now() + TIMEOUT;
        loop {
            let d = data();
            if f(&d) {
                return d;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}: {d:#}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let row = |id: &str| {
        json!({"id": id, "state": "running",
            "started_at": "2020-01-01T00:00:00Z", "cmd": ["pi", "--mode", "rpc"]})
    };
    for host in ["local", "ts://h1"] {
        t.send(host, json!({"type": "hello", "protocol": 1}));
        t.send(host, json!({"type": "snapshot", "sessions": []}));
    }
    let d = wait("every host", &|d| d["deck"]["list_loaded"] == true);
    let h2 = host_item(&d, "ts://h2").expect("an offline host shows");
    assert_eq!(host_state(&h2), [false, false, true]);
    assert_eq!(h2["error"], crate::watch::OFFLINE);
    assert_eq!(d["hosts"], json!(["local", "ts://h1", "ts://h2"]));
    assert!(!t.streams.lock().unwrap().contains_key("ts://h2"));

    // Online again: followed.
    t.offline.lock().unwrap().clear();
    wait_for("h2's stream", || {
        t.streams.lock().unwrap().contains_key("ts://h2")
    });
    let d = wait("h2 connecting", &|d| {
        host_item(d, "ts://h2").is_some_and(|i| i["offline"] == false)
    });
    assert_eq!(
        host_state(&host_item(&d, "ts://h2").unwrap()),
        [false, true, false]
    );
    t.send("ts://h2", json!({"type": "hello", "protocol": 1}));
    t.send(
        "ts://h2",
        json!({"type": "snapshot", "sessions": [row("x")]}),
    );
    let d = wait("h2 connected", &|d| {
        host_item(d, "ts://h2").is_some_and(|i| i["connected"] == true)
            && sessions(d).iter().any(|r| r["id"] == "x")
    });
    assert_eq!(
        host_state(&host_item(&d, "ts://h2").unwrap()),
        [true, false, false]
    );

    // Offline again: not followed, its rows kept.
    t.offline.lock().unwrap().push("ts://h2".into());
    let d = wait("h2 offline", &|d| {
        host_item(d, "ts://h2").is_some_and(|i| i["offline"] == true)
    });
    assert_eq!(host_item(&d, "ts://h2").unwrap()["error"], "offline");
    assert!(sessions(&d).iter().any(|r| r["id"] == "x"), "rows stay");
    // Its stream was dropped: what it says now is not taken.
    t.send(
        "ts://h2",
        json!({"type": "changed", "session": row("late")}),
    );
    std::thread::sleep(super::list::LIST_COALESCE / 4);
    assert!(!sessions(&data()).iter().any(|r| r["id"] == "late"));
}

/// A fixed host (one the user added) is followed whatever `babysit hosts`
/// says of it; a host it found is not while reported offline.
#[test]
fn fixed_hosts_are_followed_even_when_reported_offline() {
    let t = NoLocal::default();
    t.offline
        .lock()
        .unwrap()
        .extend(["ts://a".to_owned(), "ts://b".to_owned()]);
    let deck = Deck {
        fake: Fake::new(),
        h: Engine::spawn(SharedTransport::new(t.clone()), None),
    };
    deck.act(json!({"name": "add_host", "host": "a"})).unwrap();
    let d = deck.wait_data("b offline", |d| {
        host_item(d, "ts://b").is_some_and(|i| i["error"] == "offline")
    });
    deck.wait_data("a's list", |d| session_ids(d) == ["a-s"]);
    assert_eq!(host_item(&d, "ts://a").unwrap()["offline"], false);
}

/// The hosts `babysit hosts` last reported offline are kept in the store
/// (`offline_hosts`, beside `hosts`): at the next start they fail at once
/// and are not dialed, before `babysit hosts` answers.
#[test]
fn stored_offline_hosts_are_not_dialed_at_start() {
    let dir = scratch_store("offline-hosts");
    let spawn = |t: &Events| {
        Engine::spawn_with(
            SharedTransport::new(t.clone()),
            super::Options {
                state: Some(StateFile::read_write(dir.with_extension("json"))),
                store: Some(dir.clone()),
                observe_only: false,
                ..Default::default()
            },
        )
    };
    let t = Events::default();
    t.offline.lock().unwrap().push("ts://h2".into());
    t.hosts_released.store(true, Ordering::SeqCst);
    let h = spawn(&t);
    for host in ["local", "ts://h1"] {
        t.send(host, json!({"type": "hello", "protocol": 1}));
        t.send(host, json!({"type": "snapshot", "sessions": []}));
    }
    wait_for("every host", || {
        let d = futures::executor::block_on(h.state()).unwrap();
        d["deck"]["list_loaded"] == true
    });
    futures::executor::block_on(h.call(Method::Action(Action::Flush))).unwrap();
    drop(h);
    wait_for("the store's lock", || {
        std::fs::File::open(dir.join("lock")).is_ok_and(|f| f.try_lock().is_ok())
    });
    let list = read_json(&dir.join("list.json"));
    assert_eq!(list["hosts"], json!(["ts://h1", "ts://h2"]));
    assert_eq!(list["offline_hosts"], json!(["ts://h2"]));

    // `babysit hosts` does not answer: h1's stream starts, h2 fails at
    // once.
    let t = Events::default();
    let h = spawn(&t);
    wait_for("h2 offline", || {
        let d = futures::executor::block_on(h.state()).unwrap();
        host_item(&d, "ts://h2").is_some_and(|i| i["error"] == "offline")
    });
    wait_for("h1's stream", || {
        t.streams.lock().unwrap().contains_key("ts://h1")
    });
    assert!(!t.streams.lock().unwrap().contains_key("ts://h2"));
    assert!(!t.hosts_released.load(Ordering::SeqCst));
    drop(h);
    clean(&dir);
}

/// A session opened from its stored row that this run's stream does not
/// have (it ended before the stream started) opens read-only, and its
/// host's ended rows are read: its row comes back, ended.
#[test]
fn a_restored_session_missing_from_the_stream_gets_its_ended_row() {
    let dir = scratch_store("restored-ended");
    let spawn = |t: &Events| {
        Engine::spawn_with(
            SharedTransport::new(t.clone()),
            super::Options {
                state: Some(StateFile::read_write(dir.with_extension("json"))),
                store: Some(dir.clone()),
                observe_only: false,
                ..Default::default()
            },
        )
    };
    let row = |state: &str| {
        json!({"id": "s", "state": state,
            "started_at": "2020-01-01T00:00:00Z", "cmd": ["pi", "--mode", "rpc"]})
    };
    let call = |h: &EngineHandle, m: Method| futures::executor::block_on(h.call(m)).unwrap();
    let t = Events::default();
    let h = spawn(&t);
    t.send("local", json!({"type": "hello", "protocol": 1}));
    t.send(
        "local",
        json!({"type": "snapshot", "sessions": [row("running")]}),
    );
    wait_for("the row", || {
        sessions(
            &call(
                &h,
                Method::State {
                    uses: None,
                    min_rev: None,
                    session: None,
                },
            )["value"],
        )
        .len()
            == 1
    });
    call(
        &h,
        Method::Action(Action::OpenSession {
            host: "local".into(),
            id: "s".into(),
        }),
    );
    call(&h, Method::Action(Action::Flush));
    drop(h);
    wait_for("the store's lock", || {
        std::fs::File::open(dir.join("lock")).is_ok_and(|f| f.try_lock().is_ok())
    });

    // Started again: the session ended long ago.
    let t = Events::default();
    t.ended
        .lock()
        .unwrap()
        .insert("local".into(), vec![row("exited")]);
    let h = spawn(&t);
    call(&h, Method::Action(Action::RestoreSession));
    assert_eq!(
        call(
            &h,
            Method::State {
                uses: None,
                min_rev: None,
                session: None,
            }
        )["value"]["session"]["id"],
        "s"
    );
    t.send("local", json!({"type": "hello", "protocol": 1}));
    t.send("local", json!({"type": "snapshot", "sessions": []}));
    wait_for("its ended row", || {
        h.with(|e| {
            e.list
                .row(&SessionRef::new("local", "s"))
                .is_some_and(|r| r.state == "exited")
        })
    });
    assert_eq!(t.listed.lock().unwrap().len(), 1);
    assert_eq!(
        call(
            &h,
            Method::State {
                uses: None,
                min_rev: None,
                session: None,
            }
        )["value"]["session"]["id"],
        "s"
    );
    drop(h);
    clean(&dir);
}

// -- Correctness fixes --------------------------------------------------------

/// One pi RPC record as an output line.
fn rec(v: Value) -> Vec<u8> {
    let mut b = v.to_string().into_bytes();
    b.push(b'\n');
    b
}

fn user_rec(text: &str) -> Vec<u8> {
    rec(json!({"type": "message_end", "message": {"role": "user",
        "content": [{"type": "text", "text": text}]}}))
}

fn assistant_rec(text: &str) -> Vec<u8> {
    rec(
        json!({"type": "message_end", "message": {"role": "assistant",
        "content": [{"type": "text", "text": text}], "stopReason": "stop"}}),
    )
}

/// A tool call that starts and never ends.
fn running_tool_recs(id: &str) -> Vec<u8> {
    let mut b = rec(
        json!({"type": "message_end", "message": {"role": "assistant",
        "content": [{"type": "toolCall", "id": id, "name": "bash",
            "arguments": {"command": "sleep 100"}}], "stopReason": "toolUse"}}),
    );
    b.extend(rec(
        json!({"type": "tool_execution_start", "toolCallId": id,
        "toolName": "bash", "args": {"command": "sleep 100"}}),
    ));
    b
}

/// A row of `host/id`: its `parent` session (none: top-level), `cmd`,
/// babysit `state` and `status`.
fn row_json(id: &str, parent: Option<&str>, cmd: &[&str], state: &str, status: &str) -> Value {
    json!({"id": id, "host": "local", "parent": parent, "cmd": cmd,
        "state": state, "status": status, "started_at": "2020-01-01T00:00:00Z"})
}

const PI: &[&str] = &["pi", "--mode", "rpc"];
/// pi behind a shell: the app only reads it (its stdin may not be pi's).
const READ_ONLY_PI: &[&str] = &["sh", "-c", "exec pi --mode rpc"];

fn items(d: &Value) -> Vec<Value> {
    d["current"]["items"].as_array().unwrap().clone()
}

fn has_text(d: &Value, text: &str) -> bool {
    items(d).iter().any(|i| i["text"] == text)
}

/// Runs an action, giving up after [`TIMEOUT`] (it must not hang).
fn act_within(deck: &Deck, action: Value) -> Result<Value, String> {
    let action: Action = serde_json::from_value(action).unwrap();
    let reply = Box::pin(deck.h.action(action));
    let timer = async_io::Timer::after(TIMEOUT);
    match futures::executor::block_on(futures::future::select(reply, timer)) {
        futures::future::Either::Left((r, _)) => r,
        futures::future::Either::Right(_) => panic!("the action did not answer"),
    }
}

/// A deck session whose owner died: babysit's `status` says running, its
/// row says dead. It is replayed to the end of its output, never followed
/// and never attached, and shows as exited and read-only.
#[test]
fn dead_sessions_are_replayed_not_followed() {
    let fake = Fake::new();
    fake.put_row(row_json("dead1", None, PI, "running", "dead"));
    let dead = SessionRef::new("local", "dead1");
    let mut out = user_rec("what happened?");
    out.extend(assistant_rec("it died"));
    fake.set_output(&dead, out);
    let deck = Deck::new(&fake);
    deck.act(json!({"name": "open_session", "host": "local", "id": "dead1"}))
        .unwrap();
    let d = deck.wait_data("exited", |d| d["session"]["status"] == "exited");
    // Its window, then the rest after it.
    assert_eq!(fake.log(|l| l.follows.clone()), [false, false]);
    assert_eq!(fake.log(|l| l.attaches.len()), 0);
    assert_eq!(d["session"]["kind"], "agent");
    assert_eq!(d["session"]["exit_state"], "dead");
    assert_eq!(d["session"]["running"], false);
    // The app's kind, but ended: no composer (a note instead), never
    // connected, and not one of the read-only kinds.
    assert_composer(&d, false);
    assert_eq!(d["session"]["read_only"], false);
    assert!(has_text(&d, "what happened?") && has_text(&d, "it died"));
    assert_eq!(d["session"]["show_transcript"], true);
    // A prompt is refused as to a read-only session; the live commands
    // first because its row says it ended.
    for (a, refusal) in [
        (
            json!({"name": "send_prompt", "text": "hello"}),
            "read-only session",
        ),
        (json!({"name": "abort"}), "the session ended"),
        (json!({"name": "dequeue"}), "the session ended"),
    ] {
        let e = deck.act(a.clone()).unwrap_err();
        assert!(e.starts_with(refusal), "{a}: {e}");
    }
    assert!(fake.log(|l| l.writes.is_empty()));
}

/// An exited deck session opens with its transcript (replayed read-only),
/// not empty.
#[test]
fn exited_deck_sessions_replay_their_transcript() {
    let fake = Fake::new();
    fake.put_row(row_json("done1", None, PI, "exited", "exited"));
    let done = SessionRef::new("local", "done1");
    let mut out = user_rec("hello");
    out.extend(assistant_rec("hi there"));
    fake.set_output(&done, out);
    let deck = Deck::new(&fake);
    deck.act(json!({"name": "open_session", "host": "local", "id": "done1"}))
        .unwrap();
    let d = deck.wait_data("exited", |d| d["session"]["status"] == "exited");
    assert!(has_text(&d, "hello") && has_text(&d, "hi there"), "{d:#}");
    assert_eq!(d["session"]["connected"], false);
    assert_eq!(d["session"]["show_transcript"], true);
    assert_composer(&d, false);
    assert_eq!(fake.log(|l| l.attaches.len()), 0);
}

/// A session followed while it runs is read to its end and shown as exited
/// once its row says it died, read-only or controlled.
#[test]
fn a_session_whose_row_dies_stops_being_followed() {
    let fake = Fake::new();
    fake.put_row(row_json(
        "sub",
        Some("lead"),
        READ_ONLY_PI,
        "running",
        "running",
    ));
    let sub = SessionRef::new("local", "sub");
    fake.set_output(&sub, user_rec("working"));
    let deck = Deck::new(&fake);
    deck.open("local", "sub");
    deck.wait_data("the transcript", |d| has_text(d, "working"));
    // Its window, then following after it.
    assert_eq!(fake.log(|l| l.follows.clone()), [false, true]);
    // Its owner dies; `babysit status` still says running.
    fake.put_row(row_json(
        "sub",
        Some("lead"),
        READ_ONLY_PI,
        "running",
        "dead",
    ));
    let d = deck.wait_data("exited", |d| d["session"]["status"] == "exited");
    assert_eq!(d["session"]["exit_state"], "dead");
    // The rest is read without following.
    assert_eq!(fake.log(|l| l.follows.clone()), [false, true, false]);

    // A controlled deck session: its driver ends too.
    deck.open("local", "s1");
    deck.inject(vec![Update::Synced]);
    assert_eq!(deck.data()["session"]["connected"], true);
    fake.put_row(row_json("s1", None, PI, "running", "dead"));
    let d = deck.wait_data("s1 exited", |d| d["session"]["status"] == "exited");
    assert_composer(&d, false);
    wait_for("the attachment to end", || fake.open() == 0);
}

/// The app controls `pi --mode rpc` run directly, top-level (`deck`, in any
/// namespace, the app's old `pi-rpc` one too) or a child of another session
/// (`pi_rpc`, e.g. a pi-babysit subagent). Anything else, pi behind a
/// wrapper in particular, is opened read-only and never written to.
#[test]
fn pi_run_directly_is_controlled_with_or_without_a_parent() {
    let fake = Fake::new();
    fake.put_row(row_json(
        "sleeper",
        None,
        &["sleep", "100"],
        "running",
        "running",
    ));
    let mut child = row_json("child", Some("lead"), READ_ONLY_PI, "running", "running");
    child["namespace"] = json!("pi-rpc");
    fake.put_row(child);
    let child = SessionRef::new("local", "child");
    fake.set_output(&child, user_rec("working"));
    let deck = Deck::new(&fake);
    deck.open("local", "sleeper");
    let d = deck.data();
    assert_eq!(d["session"]["kind"], "process");
    assert_eq!(d["session"]["writable"], false);
    deck.open("local", "child");
    let d = deck.wait_data("the transcript", |d| has_text(d, "working"));
    assert_eq!(d["session"]["kind"], "subagent");
    assert_eq!(d["session"]["writable"], false);
    assert_composer(&d, false);
    let _ = deck.act(json!({"name": "send_prompt", "host": "local", "id": "child", "text": "hi"}));
    let _ = deck.act(json!({"name": "abort", "host": "local", "id": "child"}));
    assert_eq!(fake.log(|l| l.attaches.len()), 0);
    assert!(fake.log(|l| l.writes.is_empty()));
    assert!(fake.keyed.lock().unwrap().calls.is_empty());

    // pi run directly without a parent, in the app's old namespace or any
    // other, is a top-level agent: controlled.
    for (id, ns) in [
        ("top1", Some("pi-rpc")),
        ("top2", Some("pi/0001")),
        ("top3", None),
    ] {
        let mut row = row_json(id, None, PI, "running", "running");
        if let Some(ns) = ns {
            row["namespace"] = json!(ns);
        }
        fake.put_row(row);
        deck.open("local", id);
        let d = deck.data();
        assert_eq!(d["session"]["kind"], "agent", "{id}");
        assert_eq!(d["session"]["read_only"], false, "{id}");
    }

    // With a parent (a subagent), it is a child, and controlled too: the
    // user's prompt is written to it.
    fake.put_row(row_json("sub", Some("lead"), PI, "running", "running"));
    deck.open("local", "sub");
    let d = deck.data();
    assert_eq!(d["session"]["kind"], "subagent");
    assert_eq!(d["session"]["read_only"], false);
    assert_eq!(d["actions"]["send_prompt"]["enabled"], true);
    assert_composer(&d, true);
    deck.act(json!({"name": "send_prompt", "text": "hello"}))
        .unwrap();
    deck.wait("the prompt", |f| writes_of(f, "prompt").len() == 1);
    assert_eq!(writes_of(&fake, "prompt")[0]["message"], "hello");
    assert_eq!(
        fake.keyed_calls()[0].0,
        writes_of(&fake, "prompt")[0]["id"].as_str().unwrap()
    );
    // Stopping it warns that its parent may still need it.
    let r = deck
        .act(json!({"name": "stop_session", "host": "local", "id": "sub"}))
        .unwrap();
    assert_eq!(r["confirm"], true);
    let d = deck.data();
    assert_eq!(d["deck"]["confirm_stop"]["read_only"], false);
    assert_eq!(d["deck"]["confirm_stop"]["owned_elsewhere"], true);
}

/// Actions on the open session name it; one that names another session is
/// refused (the window may not know yet that another one was opened),
/// without a notice: it belongs to a session that is no longer shown.
/// (`send_prompt` is not one: any session takes it, see
/// `a_prompt_goes_to_a_session_that_is_not_open`.)
#[test]
fn session_actions_must_name_the_open_session() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.inject(vec![Update::Synced, line(json!({"type": "agent_start"}))]);
    // Only the display's actions; the others run against the session they
    // name (see `background_connections_take_session_actions`).
    for a in [
        json!({"name": "set_view", "host": "local", "id": "s2", "view": "transcript"}),
        json!({"name": "go_back", "host": "local", "id": "s2"}),
        json!({"name": "go_forward", "host": "local", "id": "s2"}),
        json!({"name": "load_earlier", "host": "ts://h1", "id": "s1"}),
    ] {
        let e = deck.act(a.clone()).unwrap_err();
        assert!(e.contains("is not the open session"), "{a}: {e}");
        assert_eq!(deck.data()["deck"]["notices"][0], Value::Null, "{a}");
    }
    assert!(writes_of(&fake, "abort").is_empty());
    assert!(writes_of(&fake, "prompt").is_empty());
    deck.act(json!({"name": "abort", "host": "local", "id": "s1"}))
        .unwrap();
    assert_eq!(writes_of(&fake, "abort").len(), 1);
}

/// A session whose worker predates `send --key` has its outbox entries
/// written over the attachment: a failed write fails the entry (never
/// written again on its own; it can be cancelled), and the driver attaches
/// again, sending the status commands again while no attachment has
/// worked.
#[test]
fn failed_writes_are_reported_and_the_driver_attaches_again() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.inject(vec![Update::Synced]);
    fake.script(&[SendHow::Unsupported]);
    fake.fail_writes.store(true, Ordering::SeqCst);
    deck.act(json!({"name": "send_prompt", "text": "lost?"}))
        .unwrap();
    let d = deck.wait_data("the failed entry", |d| {
        d["session"]["outbox"][0]["failed"] == true
    });
    let item = &d["session"]["outbox"][0];
    assert!(
        item["state_text"].as_str().unwrap().starts_with("not sent"),
        "{item}"
    );
    assert_eq!(item["can_cancel"], true);
    assert!(writes_of(&fake, "prompt").is_empty());
    // No title from a prompt that was not written.
    assert!(fake.log(|l| l.titles.is_empty()));
    fake.fail_writes.store(false, Ordering::SeqCst);
    deck.wait("a second attach", |f| f.log(|l| l.attaches.len()) == 2);
    deck.wait("the status commands again", |f| {
        writes_of(f, "get_session_stats").len() == 2
    });
    assert!(writes_of(&fake, "prompt").is_empty());
    assert_eq!(fake.keyed_calls().len(), 1);
}

/// `ui render --live`: an engine that only observes opens a running deck
/// session read-only and refuses everything that would write to or change
/// a session.
#[test]
fn an_observing_engine_never_writes() {
    let fake = Fake::new();
    let h = Engine::spawn_with(
        SharedTransport::new(fake.clone()),
        super::Options {
            state: None,
            store: None,
            observe_only: true,
            ..Default::default()
        },
    );
    let deck = Deck {
        fake: fake.clone(),
        h,
    };
    let hosts = json!(fake.host_options());
    deck.wait_data("the list", |d| {
        d["deck"]["list_loaded"] == true && d["hosts"] == hosts
    });
    deck.open("local", "s1");
    let d = deck.data();
    assert_eq!(d["session"]["kind"], "agent");
    assert_eq!(d["session"]["connected"], false);
    assert!(disabled(&d, "input"));
    // It runs: the composer shows (disabled), as in the window.
    assert_composer(&d, true);
    assert_eq!(fake.log(|l| l.follows.clone()), [true]);
    for a in [
        json!({"name": "send_prompt", "text": "hi"}),
        json!({"name": "abort"}),
        json!({"name": "send_rpc", "rpc": {"type": "get_state"}}),
        json!({"name": "new_session", "host": "local"}),
        json!({"name": "stop_session", "host": "local", "id": "s1"}),
        json!({"name": "rename_session", "host": "local", "id": "s1", "title": "x"}),
    ] {
        let e = deck.act(a.clone()).unwrap_err();
        assert!(e.contains("only observes"), "{a}: {e}");
    }
    fake.log(|l| {
        assert!(l.attaches.is_empty() && l.writes.is_empty());
        assert!(l.runs.is_empty() && l.kills.is_empty() && l.titles.is_empty());
    });
}

/// A session opened before its row arrives opens as a process after the
/// wait (one timer however often it is asked), and reopens as a deck
/// session once its row says so.
#[test]
fn a_pending_open_reopens_when_its_row_arrives() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    for _ in 0..3 {
        deck.act(json!({"name": "open_session", "host": "local", "id": "late"}))
            .unwrap();
    }
    // A list change while it waits starts no other timer.
    fake.put_row(row_json("other", None, PI, "running", "running"));
    deck.wait_data("the other row", |d| {
        d["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == "other")
    });
    assert_eq!(deck.h.with(|e| e.pending_open_seq), 1);
    let d = deck.wait_data("the fallback", |d| d["session"]["id"] == "late");
    assert_eq!(d["session"]["kind"], "process");
    deck.wait("the log", |f| f.log(|l| l.logs.len()) == 1);
    // The row arrives: a running deck session.
    fake.put_row(row_json("late", None, PI, "running", "running"));
    deck.wait_data("reopened", |d| d["session"]["kind"] == "agent");
    deck.wait("the attach", |f| {
        f.log(|l| l.attaches.clone()) == [SessionRef::new("local", "late")]
    });
}

/// New Session replaces a pending open: the session waiting for its row
/// does not open over the new one later, neither when its row arrives nor
/// when the wait ends.
#[test]
fn new_session_cancels_a_pending_open() {
    for row_arrives in [false, true] {
        let fake = Fake::new();
        let deck = Deck::new(&fake);
        deck.act(json!({"name": "open_session", "host": "local", "id": "late"}))
            .unwrap();
        assert!(deck.h.with(|e| e.pending_open.is_some()));
        deck.act(json!({"name": "new_session", "host": "local"}))
            .unwrap();
        let id = fake.log(|l| l.runs[0].id.clone().unwrap());
        let new = SessionRef::new("local", id);
        assert_eq!(deck.driver_session(), Some(new.clone()));
        if row_arrives {
            fake.put_row(row_json("late", None, PI, "running", "running"));
            deck.wait_data("the late row", |d| {
                sessions(d).iter().any(|r| r["id"] == "late")
            });
        } else {
            // Past the wait for the row (short in tests).
            std::thread::sleep(Duration::from_millis(500));
        }
        assert_eq!(
            deck.driver_session(),
            Some(new),
            "row arrives: {row_arrives}"
        );
    }
}

/// `ts://h1/r1` and `ts://h1/r2` (running deck sessions) besides the
/// default rows; this machine is `ts://me` on the tailnet.
fn link_fake() -> Fake {
    let fake = Fake::new();
    for id in ["r1", "r2"] {
        let mut r = row_json(id, None, PI, "running", "running");
        r["host"] = json!("ts://h1");
        fake.put_row(r);
    }
    *fake.this_host.lock().unwrap() = Some("ts://me".into());
    fake
}

fn open_link(deck: &Deck, host: &str, id: &str, from: Option<&str>) {
    deck.act(json!({"name": "open_link", "host": host, "id": id, "from": from}))
        .unwrap();
}

/// The data once `host/id` is open.
fn wait_open(deck: &Deck, host: &str, id: &str) -> Value {
    deck.wait_data(&format!("{host}/{id} open"), |d| {
        d["session"]["host"] == host && d["session"]["id"] == id
    })
}

/// A link's `local` is the host of the session whose view shows it; from
/// outside a session's view it is this machine.
#[test]
fn a_links_local_host_is_the_host_of_the_session_showing_it() {
    let fake = link_fake();
    let deck = Deck::new(&fake);
    deck.open("ts://h1", "r1");
    open_link(&deck, "local", "r2", Some("ts://h1"));
    let d = wait_open(&deck, "ts://h1", "r2");
    assert_eq!(d["session"]["kind"], "agent");
    // In the view of a session on this machine, local is this machine.
    open_link(&deck, "local", "s1", Some("local"));
    wait_open(&deck, "local", "s1");
    // From the URL handler as well.
    open_link(&deck, "local", "s2", None);
    wait_open(&deck, "local", "s2");
    // An explicit host is that host, wherever the link is shown.
    open_link(&deck, "ts://h1", "r1", Some("local"));
    wait_open(&deck, "ts://h1", "r1");
    assert_eq!(deck.data()["deck"]["notices"][0], Value::Null);
}

/// A link naming this machine's tailnet host opens the local session, also
/// when babysit tells that host only after the link was opened.
#[test]
fn this_machines_tailnet_host_is_local() {
    let fake = link_fake();
    let deck = Deck::new(&fake);
    wait_for("this machine's host", || {
        deck.h.with(|e| e.list.this_host.is_some())
    });
    open_link(&deck, "ts://me", "s1", Some("ts://h1"));
    wait_open(&deck, "local", "s1");

    let fake = link_fake();
    *fake.this_host.lock().unwrap() = None;
    let deck = Deck::new(&fake);
    // In one go: the wait for a row of `ts://me/s2` would end in time.
    deck.h.with(|e| {
        e.open_link(SessionRef::new("ts://me", "s2"), None);
        assert!(e.shown_conn().is_none(), "waits for the row");
        e.set_this_host("ts://me".into());
    });
    wait_open(&deck, "local", "s2");
}

/// A link opens its session though the filter or a closed host section
/// hides its row, as a sidebar click on it would.
#[test]
fn a_link_opens_a_hidden_session() {
    let fake = link_fake();
    let deck = Deck::new(&fake);
    deck.act(json!({"name": "set_filter", "field": "query", "value": "nothing matches"}))
        .unwrap();
    deck.act(json!({"name": "toggle_host", "host": "ts://h1"}))
        .unwrap();
    let d = deck.wait_data("hidden", |d| sessions(d).is_empty());
    assert!(d["sessions"].to_string().contains("ts://h1"));
    open_link(&deck, "local", "r2", Some("ts://h1"));
    let d = wait_open(&deck, "ts://h1", "r2");
    assert_eq!(d["session"]["kind"], "agent");
}

/// Notices stack newest first, three at most, each until dismissed by
/// id (which cancels no pending Stop); the header has them too.
#[test]
fn notices_stack_until_dismissed() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.h.with(|e| {
        e.notify(NoticeLevel::Error, "one");
        e.notify(NoticeLevel::Info, "two");
        e.notify(NoticeLevel::Warning, "three");
    });
    let d = deck.wait_data("three", |d| {
        d["deck"]["notices"]
            .as_array()
            .is_some_and(|n| n.len() == 3)
    });
    let texts = |d: &Value| {
        d["deck"]["notices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["text"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(texts(&d), ["three", "two", "one"]);
    assert_eq!(d["deck"]["notices"][2]["error"], true);
    assert_eq!(d["deck"]["notices"][0]["warning"], true);
    assert_eq!(
        d["deck"]["notices"][0]["key"],
        format!("notice-{}", d["deck"]["notices"][0]["id"])
    );
    // A fourth pushes the oldest out.
    deck.h.with(|e| e.notify(NoticeLevel::Info, "four"));
    let d = deck.wait_data("four", |d| d["deck"]["notices"][0]["text"] == "four");
    assert_eq!(texts(&d), ["four", "three", "two"]);
    let header = deck.h.with(|e| e.header());
    assert_eq!(
        header
            .notices
            .iter()
            .map(|n| n.text.as_str())
            .collect::<Vec<_>>(),
        ["four", "three", "two"]
    );
    // Dismissed by id; an unknown id is no error.
    let id = d["deck"]["notices"][1]["id"].as_u64().unwrap();
    deck.act(json!({"name": "dismiss_notice", "id": id}))
        .unwrap();
    deck.act(json!({"name": "dismiss_notice", "id": 999}))
        .unwrap();
    let d = deck.wait_data("dismissed", |d| {
        d["deck"]["notices"]
            .as_array()
            .is_some_and(|n| n.len() == 2)
    });
    assert_eq!(texts(&d), ["four", "two"]);
    // Starting an action leaves them (they are not the last outcome only).
    deck.act(json!({"name": "set_filter", "field": "query", "value": "x"}))
        .unwrap();
    assert_eq!(texts(&deck.data()), ["four", "two"]);
}

/// A link to a session its host does not list is not opened: a notice
/// says it was not found. One whose row arrives while it waits opens.
#[test]
fn a_link_to_a_missing_session_says_so() {
    let fake = link_fake();
    let deck = Deck::new(&fake);
    deck.open("ts://h1", "r1");
    open_link(&deck, "local", "gone", Some("ts://h1"));
    let d = deck.wait_data("the notice", |d| d["deck"]["notices"][0] != Value::Null);
    assert_eq!(
        d["deck"]["notices"][0]["text"],
        "session gone not found on h1"
    );
    assert_eq!(d["deck"]["notices"][0]["level"], "error");
    assert_eq!(d["session"]["id"], "r1", "the open session stays");
    assert_eq!(deck.fake.log(|l| l.logs.len()), 0, "nothing read");

    open_link(&deck, "local", "gone", None);
    let d = deck.wait_data("the local notice", |d| {
        d["deck"]["notices"][0]["text"] == "session gone not found on This Mac"
    });
    assert_eq!(d["session"]["id"], "r1");

    // Looked up in the host's full list, which does not have it either.
    assert!(deck.fake.log(|l| l.full_lists) >= 2);

    // A row that arrives while the link waits opens it.
    open_link(&deck, "ts://h1", "late", None);
    let mut r = row_json("late", None, PI, "running", "running");
    r["host"] = json!("ts://h1");
    let late = Arc::new(SessionInfo::from_value(r).unwrap());
    deck.h.with(move |e| {
        let mut rows = e.list.sessions.clone();
        rows.push(late);
        e.set_sessions(rows, true, &Default::default());
    });
    let d = wait_open(&deck, "ts://h1", "late");
    assert_eq!(d["session"]["kind"], "agent");
}

/// `ts://h1/old`: a deck session killed before the `--recent` window, in
/// the host's full list only.
fn old_session_fake() -> Fake {
    let fake = link_fake();
    let mut r = row_json("old", None, PI, "killed", "killed");
    r["host"] = json!("ts://h1");
    r["title"] = json!("an old task");
    let row = SessionInfo::from_value(r).unwrap();
    fake.old_rows.lock().unwrap().push(row);
    fake
}

/// A link to a session that ended before its host's list window opens it:
/// the host's full list has its row, so an ended deck session opens
/// read-only (its transcript replayed from `babysit log`) with its title,
/// without a row in the sidebar. Opening another session drops that row.
#[test]
fn a_link_opens_a_session_that_ended_before_the_list_window() {
    let fake = old_session_fake();
    let deck = Deck::new(&fake);
    deck.show_all();
    deck.open("ts://h1", "r1");
    open_link(&deck, "local", "old", Some("ts://h1"));
    let d = wait_open(&deck, "ts://h1", "old");
    assert_eq!(d["session"]["kind"], "agent");
    assert_eq!(d["session"]["writable"], false);
    assert!(
        deck.h
            .with(|e| e.shown_conn().is_some_and(|o| !o.conn.control))
    );
    assert_eq!(d["session"]["title"], "an old task");
    assert_eq!(d["deck"]["notices"][0], Value::Null);
    let old = SessionRef::new("ts://h1", "old");
    assert!(fake.log(|l| l.logs.iter().any(|(s, _)| *s == old)));
    assert!(!fake.log(|l| l.attaches.contains(&old)), "never attached");
    assert!(!sessions(&d).iter().any(|r| r["id"] == "old"));
    assert!(!deck.h.with(|e| e.header().listed).contains(&old));

    // Its looked-up row serves it while it is connected, and goes with
    // its connection.
    deck.open("ts://h1", "r1");
    assert!(deck.h.with(move |e| e.list.looked_up.contains_key(&old)));
    wait_for("the idle connection to go", || {
        deck.h.with(|e| e.list.looked_up.is_empty())
    });
}

/// A link to such a session whose host's full list cannot be read is not
/// opened: a notice says why.
#[test]
fn a_link_says_when_the_full_list_cannot_be_read() {
    let fake = old_session_fake();
    fake.fail_full_lists.store(true, Ordering::SeqCst);
    let deck = Deck::new(&fake);
    deck.open("ts://h1", "r1");
    open_link(&deck, "local", "old", Some("ts://h1"));
    let d = deck.wait_data("the notice", |d| d["deck"]["notices"][0] != Value::Null);
    assert_eq!(
        d["deck"]["notices"][0]["text"],
        "cannot look up session old on h1: ts://h1 unreachable"
    );
    assert_eq!(d["deck"]["notices"][0]["level"], "error");
    assert_eq!(d["session"]["id"], "r1", "the open session stays");
}

/// Opening such a session other than by a link (`open_session`) opens it
/// as its row in the host's full list says, not as a process.
#[test]
fn opening_a_session_that_ended_before_the_list_window_reads_its_row() {
    let fake = old_session_fake();
    let deck = Deck::new(&fake);
    wait_for("h1 listed", || {
        deck.h.with(|e| e.list.healthy_hosts.contains("ts://h1"))
    });
    deck.act(json!({"name": "open_session", "host": "ts://h1", "id": "old"}))
        .unwrap();
    let d = wait_open(&deck, "ts://h1", "old");
    assert_eq!(d["session"]["kind"], "agent");
    assert_eq!(d["session"]["writable"], false);
}

/// A link to a host the app does not know (any web page can open one) is
/// refused with a notice: babysit is never asked to connect to it, neither
/// at once nor once the wait for a row would have ended.
#[test]
fn a_link_to_an_unknown_host_is_refused() {
    let fake = link_fake();
    let deck = Deck::new(&fake);
    wait_for("this machine's host", || {
        deck.h.with(|e| e.list.this_host.is_some())
    });
    deck.open("ts://h1", "r1");
    let calls = || {
        fake.log(|l| {
            let mut hosts: Vec<String> = l.attaches.iter().map(|s| s.host.clone()).collect();
            hosts.extend(l.logs.iter().map(|(s, _)| s.host.clone()));
            hosts.extend(l.screenshots.iter().map(|s| s.host.clone()));
            hosts
        })
    };
    for host in ["attacker.example", "ts://elsewhere"] {
        open_link(&deck, host, "x", None);
        let d = deck.wait_data("the notice", |d| {
            d["deck"]["notices"][0]["text"] == format!("unknown host {host}: session x not opened")
        });
        assert_eq!(d["deck"]["notices"][0]["level"], "error");
        assert_eq!(d["session"]["id"], "r1", "the open session stays");
    }
    // Past the wait for a row (short in tests).
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(deck.data()["session"]["id"], "r1");
    assert!(calls().iter().all(|h| h == "ts://h1"), "{:?}", calls());
    // Before `babysit hosts` has answered, a link waits for its row; a host
    // still unknown when the wait ends is refused too.
    deck.h.with(|e| {
        e.list.hosts_read = false;
        e.open_link(SessionRef::new("attacker.example", "z"), None);
        assert!(e.pending_open.is_some(), "waits for the host set");
    });
    deck.wait_data("the notice after the wait", |d| {
        d["deck"]["notices"][0]["text"] == "unknown host attacker.example: session z not opened"
    });
    assert_eq!(deck.data()["session"]["id"], "r1");
    assert!(calls().iter().all(|h| h == "ts://h1"), "{:?}", calls());
    // A host `babysit hosts` names (without rows) is known: the link waits
    // for its row.
    open_link(&deck, "ts://h2", "y", None);
    assert!(
        deck.h.with(|e| e.pending_open.is_some()),
        "waits for the row"
    );
}

/// Load earlier rebuilds the transcript with the earlier lines in front:
/// items keep their keys, notices and the session's end stay, and
/// `$.current.prepended` is exactly how far the shown items moved.
#[test]
fn load_earlier_keeps_keys_notices_and_the_end() {
    let fake = Fake::new();
    fake.put_row(row_json(
        "sub",
        Some("lead"),
        READ_ONLY_PI,
        "running",
        "running",
    ));
    let sub = SessionRef::new("local", "sub");
    let mut out = Vec::new();
    let pad = "x".repeat(200);
    let mut n = 0;
    while out.len() < (crate::tail::TRANSCRIPT_STEP_BYTES as usize) * 3 / 2 {
        out.extend(user_rec(&format!("early {n} {pad}")));
        n += 1;
    }
    out.extend(user_rec("late question"));
    out.extend(running_tool_recs("t1"));
    fake.set_output(&sub, out);
    let deck = Deck::new(&fake);
    deck.open("local", "sub");
    deck.wait_data("the tail", |d| {
        d["session"]["status"] == "live" && has_text(d, "late question")
    });
    deck.inject(vec![
        Update::Notice {
            level: NoticeLevel::Info,
            text: "a notice".into(),
        },
        Update::State(ConnState::Exited(SessionStatus {
            state: SessionState::Stopped("killed".into()),
            output_bytes: 0,
            exit_code: None,
        })),
    ]);
    let before = deck.data();
    let old = items(&before);
    assert_eq!(old[0]["kind"], "earlier");
    let tool = |d: &Value| {
        items(d)
            .into_iter()
            .find(|i| i["kind"] == "tool")
            .expect("tool item")
    };
    assert_eq!(tool(&before)["interrupted"], true);
    assert_eq!(before["current"]["prepended"], 0);
    // The header tells clients the same without reading `$`.
    let header = deck.h.with(|e| e.header());
    assert_eq!(header.session, Some(sub.clone()));
    assert!(header.can_load_earlier);
    assert_eq!(header.prepended, 0);

    deck.act(json!({"name": "load_earlier"})).unwrap();
    let after = deck.data();
    let header = deck.h.with(|e| e.header());
    assert!(!header.can_load_earlier, "everything was read");
    assert_eq!(json!(header.prepended), after["current"]["prepended"]);
    let new = items(&after);
    // Everything was read (from 0): no `earlier` row any more.
    assert_ne!(new[0]["kind"], "earlier");
    assert!(new.len() > old.len());
    assert!(new.iter().any(|i| {
        i["text"]
            .as_str()
            .is_some_and(|t| t.starts_with("early 0 "))
    }));
    // The shown items keep their keys (and so their expanded state).
    for o in &old[1..] {
        let same = new
            .iter()
            .find(|i| i["key"] == o["key"])
            .unwrap_or_else(|| panic!("{} lost its key", o["key"]));
        assert_eq!(same["kind"], o["kind"]);
        assert_eq!(same["text"], o["text"]);
    }
    assert!(has_text(&after, "a notice"));
    assert!(has_text(&after, "session killed"));
    assert_eq!(tool(&after)["interrupted"], true, "still ended");
    assert_eq!(after["current"]["streaming"], false);
    // The first shown item was row 1 (after `earlier`).
    let first = new.iter().position(|i| i["key"] == old[1]["key"]).unwrap();
    assert_eq!(after["current"]["prepended"], json!(first as i64 - 1));
}

/// Live lines that take a transcript's history past its bound go from the
/// transcript shown at once, not later with a jump: it starts at the first
/// line kept (an `earlier` row first), and `$.current.prepended` moves by
/// exactly how far the items still shown moved.
#[test]
fn live_lines_past_the_bound_keep_the_view_where_it_was() {
    let fake = Fake::new();
    fake.put_row(row_json(
        "sub",
        Some("lead"),
        READ_ONLY_PI,
        "running",
        "running",
    ));
    let sub = SessionRef::new("local", "sub");
    let out = user_rec("first question");
    let mut start = out.len() as u64;
    fake.set_output(&sub, out);
    let deck = Deck::new(&fake);
    deck.open("local", "sub");
    deck.wait_data("the tail", |d| {
        d["session"]["status"] == "live" && has_text(d, "first question")
    });
    let pad = "x".repeat(100 * 1024);
    let mut lines = |range: std::ops::Range<usize>| -> Vec<Update> {
        range
            .map(|i| {
                let mut bytes = user_rec(&format!("live {i} {pad}"));
                bytes.pop();
                let u = Update::Frame {
                    start,
                    end: start + bytes.len() as u64 + 1,
                    bytes: bytes.clone(),
                };
                start += bytes.len() as u64 + 1;
                u
            })
            .collect()
    };
    let rows = |d: &Value| -> std::collections::HashMap<u64, i64> {
        items(d)
            .iter()
            .enumerate()
            .filter_map(|(row, i)| Some((i["key"].as_u64()?, row as i64)))
            .collect()
    };
    // Within the bound.
    deck.inject(lines(0..30));
    let before = deck.data();
    assert_ne!(items(&before)[0]["kind"], "earlier");
    assert!(has_text(&before, "first question"));
    // Past it: the oldest lines go.
    deck.inject(lines(30..45));
    let after = deck.data();
    let shown = items(&after);
    assert_eq!(shown[0]["kind"], "earlier");
    assert!(!has_text(&after, "first question"));
    let (old, new) = (rows(&before), rows(&after));
    assert_eq!(new.len(), shown.len() - 1, "unique keys");
    let moved = after["current"]["prepended"].as_i64().unwrap()
        - before["current"]["prepended"].as_i64().unwrap();
    let kept: Vec<_> = old
        .iter()
        .filter_map(|(k, row)| Some((*row, *new.get(k)?)))
        .collect();
    assert!(!kept.is_empty() && kept.len() < old.len());
    for (old_row, new_row) in kept {
        assert_eq!(new_row - old_row, moved);
    }
    assert!(deck.h.with(|e| {
        let r = e.shown_conn().unwrap().replay().unwrap();
        r.history.bytes.len() <= super::open::HISTORY_MAX_BYTES && r.from.is_some()
    }));
}

/// Loading earlier output keeps when the app saw a dialog: one that timed
/// out (by the app's clock, pi writing nothing while it waits) stays timed
/// out instead of waiting again with a fresh timeout.
#[test]
fn load_earlier_keeps_dialog_expiries() {
    let fake = Fake::new();
    fake.put_row(row_json(
        "sub",
        Some("lead"),
        READ_ONLY_PI,
        "running",
        "running",
    ));
    let sub = SessionRef::new("local", "sub");
    let mut out = Vec::new();
    let mut n = 0;
    while out.len() < (crate::tail::TRANSCRIPT_STEP_BYTES as usize) * 3 / 2 {
        out.extend(user_rec(&format!("early {n} {}", "x".repeat(200))));
        n += 1;
    }
    out.extend(rec(json!({"type": "agent_start"})));
    out.extend(rec(json!({"type": "extension_ui_request", "id": "q",
        "method": "confirm", "title": "Go?", "timeout": 300})));
    fake.set_output(&sub, out);
    let deck = Deck::new(&fake);
    deck.open("local", "sub");
    let d = deck.wait_data("the dialog", |d| {
        d["session"]["status"] == "live" && items(d).iter().any(|i| i["kind"] == "request")
    });
    assert_eq!(dialog_item(&d, "q")["pending"], true);
    let d = deck.wait_data("the timeout", |d| dialog_item(d, "q")["pending"] == false);
    assert_eq!(dialog_item(&d, "q")["response"], "timed out");
    assert_eq!(items(&d)[0]["kind"], "earlier");

    deck.act(json!({"name": "load_earlier"})).unwrap();
    let d = deck.data();
    assert_ne!(items(&d)[0]["kind"], "earlier", "rebuilt");
    assert_eq!(dialog_item(&d, "q")["response"], "timed out");
}

/// A replay that starts inside a run (its `agent_start` before what is
/// read) closes the run's dialog when the run settles, the same as once
/// earlier output with the `agent_start` is loaded.
#[test]
fn a_replay_from_inside_a_run_closes_its_dialogs() {
    let fake = Fake::new();
    fake.put_row(row_json(
        "sub",
        Some("lead"),
        READ_ONLY_PI,
        "running",
        "running",
    ));
    let sub = SessionRef::new("local", "sub");
    let mut out = rec(json!({"type": "agent_start"}));
    let mut n = 0;
    while out.len() < (crate::tail::TRANSCRIPT_STEP_BYTES as usize) * 3 / 2 {
        out.extend(user_rec(&format!("early {n} {}", "x".repeat(200))));
        n += 1;
    }
    out.extend(rec(json!({"type": "extension_ui_request", "id": "q",
        "method": "confirm", "title": "Go?"})));
    out.extend(rec(json!({"type": "agent_settled", "aborted": false})));
    fake.set_output(&sub, out);
    let deck = Deck::new(&fake);
    deck.open("local", "sub");
    let d = deck.wait_data("the dialog", |d| {
        d["session"]["status"] == "live" && items(d).iter().any(|i| i["kind"] == "request")
    });
    assert_eq!(items(&d)[0]["kind"], "earlier");
    assert_eq!(dialog_item(&d, "q")["response"], "closed");
    deck.act(json!({"name": "load_earlier"})).unwrap();
    let d = deck.data();
    assert_ne!(items(&d)[0]["kind"], "earlier", "rebuilt");
    assert_eq!(dialog_item(&d, "q")["response"], "closed");
}

/// The window of a running session whose last line is longer than a step
/// reads earlier until a line starts: the long line shows whole, and
/// loading earlier output goes on before it.
#[test]
fn load_earlier_ends_without_a_later_line() {
    let fake = Fake::new();
    fake.put_row(row_json(
        "sub",
        Some("lead"),
        READ_ONLY_PI,
        "running",
        "running",
    ));
    let sub = SessionRef::new("local", "sub");
    let step = crate::tail::TRANSCRIPT_STEP_BYTES as usize;
    let mut out = Vec::new();
    let mut n = 0;
    while out.len() < step * 2 {
        out.extend(user_rec(&format!("early {n} {}", "y".repeat(200))));
        n += 1;
    }
    // One last line longer than the first read: what is shown starts in it.
    out.extend(assistant_rec(&format!("big {}", "z".repeat(step + 1000))));
    fake.set_output(&sub, out);
    let deck = Deck::new(&fake);
    deck.open("local", "sub");
    let big = |d: &Value| {
        items(d)
            .iter()
            .any(|i| i["text"].as_str().is_some_and(|t| t.starts_with("big ")))
    };
    let d = deck.wait_data("the tail", |d| {
        d["session"]["status"] == "live" && items(d).first().is_some_and(|i| i["kind"] == "earlier")
    });
    assert!(big(&d), "the long line is shown");
    let shown = items(&d).len();
    act_within(
        &deck,
        json!({"name": "load_earlier", "host": "local", "id": "sub"}),
    )
    .unwrap();
    let d = deck.data();
    assert!(big(&d));
    assert!(items(&d).len() > shown, "earlier lines are put in front");
    // The earlier output was read to its end, not followed.
    assert_eq!(fake.log(|l| l.follows.last().copied()), Some(false));
}

/// Loading earlier output belongs to the session it was asked for: after
/// another session is opened, neither the load in flight nor a request
/// that names the old session (the old transcript's `earlier` row drawn
/// before the window saw the switch) shows an error or changes the open
/// session's transcript.
#[test]
fn load_earlier_of_a_session_no_longer_open_is_dropped_silently() {
    let fake = Fake::new();
    fake.put_row(row_json(
        "long",
        Some("lead"),
        READ_ONLY_PI,
        "running",
        "running",
    ));
    fake.put_row(row_json(
        "short",
        Some("lead"),
        READ_ONLY_PI,
        "running",
        "running",
    ));
    let long = SessionRef::new("local", "long");
    let step = crate::tail::TRANSCRIPT_STEP_BYTES as usize;
    let mut out = Vec::new();
    let mut n = 0;
    while out.len() < step * 3 {
        out.extend(user_rec(&format!("early {n} {}", "x".repeat(200))));
        n += 1;
    }
    out.extend(user_rec("late question"));
    fake.set_output(&long, out);
    fake.set_output(
        &SessionRef::new("local", "short"),
        user_rec("short question"),
    );
    let deck = Deck::new(&fake);
    deck.open("local", "long");
    deck.wait_data("the tail of long", |d| {
        has_text(d, "late question")
            && items(d)
                .first()
                .is_some_and(|i| i["kind"] == "earlier" && i["loading"] == false)
    });
    let load_long = || -> Action {
        serde_json::from_value(json!({"name": "load_earlier", "host": "local", "id": "long"}))
            .unwrap()
    };

    // A load in flight when another session opens.
    fake.hold_reads.store(true, Ordering::SeqCst);
    let reads = || fake.log(|l| l.follows.iter().filter(|f| !**f).count());
    let windows = reads();
    let in_flight = deck.h.action(load_long());
    deck.wait("the earlier read", |_| reads() == windows + 1);
    // Short's window reads.
    fake.hold_reads.store(false, Ordering::SeqCst);
    deck.open("local", "short");
    let before = deck.wait_data("the tail of short", |d| has_text(d, "short question"));
    assert_eq!(before["session"]["id"], "short");
    let read = reads();
    // Its answer, if any, is not an error notice.
    let _ = futures::executor::block_on(in_flight);
    assert_eq!(deck.data()["deck"]["notices"][0], Value::Null);

    // A request for the old session that arrives after the switch.
    let e = futures::executor::block_on(deck.h.action(load_long())).unwrap_err();
    assert!(e.contains("is not the open session"), "{e}");
    let after = deck.data();
    assert_eq!(
        after["deck"]["notices"][0],
        Value::Null,
        "no error is shown"
    );
    assert_eq!(after["current"], before["current"], "short is unchanged");
    assert_eq!(after["session"], before["session"]);
    assert_eq!(reads(), read, "nothing more was read");
}

/// A host whose `babysit events` ends before `hello` (an older babysit) has
/// its list polled.
#[test]
fn hosts_without_events_are_polled() {
    let fake = Fake::new();
    fake.events_eof.store(true, Ordering::SeqCst);
    let deck = Deck::new(&fake);
    assert!(sessions(&deck.data()).iter().any(|r| r["id"] == "s1"));
    let lists = fake.log(|l| l.lists);
    deck.wait("more polls", |f| f.log(|l| l.lists) > lists);
    // Polled rows change the list.
    fake.put_row(row_json("polled", None, PI, "running", "running"));
    deck.wait_data("the polled row", |d| {
        sessions(d).iter().any(|r| r["id"] == "polled")
    });
}

/// The list watcher owns the host set: `$.hosts`, the watchers and the
/// rows follow `babysit hosts` as hosts come and go.
#[test]
fn the_host_set_follows_babysit_hosts() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.show_all();
    assert!(
        sessions(&deck.data())
            .iter()
            .any(|r| r["host"] == "ts://yusuke-t4-3")
    );
    // A host goes, another comes with a session.
    fake.hosts
        .lock()
        .unwrap()
        .retain(|h| h != "ts://yusuke-t4-3");
    let mut row = row_json("remote1", None, PI, "running", "running");
    row["host"] = json!("ts://h3");
    fake.put_row(row);
    fake.hosts.lock().unwrap().push("ts://h3".into());
    deck.wait_data("the new host set", |d| {
        d["hosts"] == json!(["local", "ts://h1", "ts://h2", "ts://h3"])
    });
    deck.wait_data("the rows of the new host set", |d| {
        sessions(d).iter().any(|r| r["host"] == "ts://h3")
            && !sessions(d).iter().any(|r| r["host"] == "ts://yusuke-t4-3")
    });
}

// -- Switching back to a session ----------------------------------------------

/// The commands written to `session` from the `from`th write on.
fn types_since(fake: &Fake, session: &SessionRef, from: usize) -> Vec<String> {
    fake.log(|l| {
        l.writes[from..]
            .iter()
            .filter(|(s, _)| s == session)
            .map(|(_, v)| v["type"].as_str().unwrap().to_owned())
            .collect()
    })
}

fn output_len(fake: &Fake, session: &SessionRef) -> u64 {
    fake.outputs
        .lock()
        .unwrap()
        .get(session)
        .map_or(0, |o| o.len() as u64)
}

/// Opens `local/s1` with output `before`, synced with one user message
/// `from A` at its end and its dialogs reported
/// (none), then switches to `local/s2`.
fn sync_s1_then_open_s2(deck: &Deck, before: Vec<u8>) -> u64 {
    let a = SessionRef::new("local", "s1");
    deck.fake.set_output(&a, before);
    deck.open("local", "s1");
    let offset = output_len(&deck.fake, &a);
    deck.inject(vec![
        Update::Synced,
        message(json!({"role": "user", "content": "from A"})),
        scanned(vec![], &[], false),
        Update::Offset(offset),
    ]);
    deck.open("local", "s2");
    offset
}

/// A deck session switched away from shows its transcript again at once
/// when reopened, attaches from where it stopped, applies what came since
/// and reads no window.
#[test]
fn switching_back_shows_the_kept_transcript_and_resumes_it() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    // About a connection that went while not shown (its dialogs, kept
    // transcript or mirror come back): a session switched away from goes
    // at once, as after its idle time, without the test waiting it out.
    deck.drop_left();
    let a = SessionRef::new("local", "s1");
    let offset = sync_s1_then_open_s2(&deck, user_rec("before"));
    // The session goes on while another one is shown.
    let mut out = user_rec("before");
    out.extend(assistant_rec("while away"));
    fake.set_output(&a, out);
    let writes = fake.log(|l| l.writes.len());

    deck.act(json!({"name": "open_session", "host": "local", "id": "s1"}))
        .unwrap();
    // At once: the transcript as it was, not an empty one connecting.
    let d = deck.data();
    assert!(has_text(&d, "from A"), "{:#}", d["current"]);
    assert_ne!(d["session"]["status"], "connecting");
    assert_eq!(d["session"]["show_transcript"], true);
    let d = deck.wait_data("the output since", |d| {
        has_text(d, "while away") && d["session"]["status"] == "live"
    });
    assert_eq!(d["session"]["connected"], true);
    assert_eq!(fake.log(|l| *l.attach_since.last().unwrap()), offset);
    // The state and the stats (the status line), and the stats again
    // after the assistant message read since; nothing asks for pi's
    // conversation.
    let types = types_since(&fake, &a, writes);
    assert_eq!(types[..2], ["get_state", "get_session_stats"]);
    assert!(!types.contains(&"get_messages".to_owned()), "{types:?}");
    // Nothing doubled, and no "connecting to" notice (the header says
    // it connects).
    let texts: Vec<Value> = items(&d).iter().map(|i| i["text"].clone()).collect();
    assert_eq!(texts.iter().filter(|t| *t == "from A").count(), 1);
    let connecting = texts
        .iter()
        .filter(|t| t.as_str().is_some_and(|t| t.starts_with("connecting to")))
        .count();
    assert_eq!(connecting, 0, "{texts:?}");
    assert_eq!(fake.open(), 1);

    // B was synced too (by the time A opened again it was kept): back to B
    // resumes as well, and A is kept again.
    deck.open("local", "s2");
    assert!(!has_text(&deck.data(), "from A"));
    deck.act(json!({"name": "open_session", "host": "local", "id": "s1"}))
        .unwrap();
    assert!(has_text(&deck.data(), "while away"));
}

/// A session that started again since it was kept, or whose output is too
/// far ahead of the kept transcript or shorter than its offset, starts over
/// from the end of its output (a window) as a first open does.
#[test]
fn switching_back_starts_over_when_the_kept_transcript_cannot_resume() {
    let a = SessionRef::new("local", "s1");
    let restarted = |fake: &Fake| {
        fake.put_row(json!({"id": "s1", "host": "local",
            "state": "running", "started_at": "2021-01-01T00:00:00Z",
            "cmd": ["pi", "--mode", "rpc"]}));
        fake.set_output(&SessionRef::new("local", "s1"), user_rec("new run"));
    };
    let far_ahead = |fake: &Fake| {
        let mut out = user_rec("before");
        let line = assistant_rec(&"x".repeat(64 * 1024));
        while (out.len() as u64) < crate::pi::sync::MAX_CATCH_UP + 1024 * 1024 {
            out.extend_from_slice(&line);
        }
        fake.set_output(&SessionRef::new("local", "s1"), out);
    };
    let shorter = |fake: &Fake| fake.set_output(&SessionRef::new("local", "s1"), b"{}\n".to_vec());
    type Change<'a> = &'a dyn Fn(&Fake);
    let cases: [(&str, Change); 3] = [
        ("restarted", &restarted),
        ("too far ahead", &far_ahead),
        ("shorter", &shorter),
    ];
    for (case, change) in cases {
        let fake = Fake::new();
        let deck = Deck::new(&fake);
        // About a connection that went while not shown (its dialogs, kept
        // transcript or mirror come back): a session switched away from goes
        // at once, as after its idle time, without the test waiting it out.
        deck.drop_left();
        sync_s1_then_open_s2(&deck, user_rec("before"));
        change(&fake);
        // The engine has the row as it is now.
        let want = fake
            .rows
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.id == "s1")
            .and_then(|r| r.started_at.clone());
        wait_for("the row", || {
            deck.h.with(|e| {
                e.list
                    .row(&SessionRef::new("local", "s1"))
                    .and_then(|r| r.started_at.clone())
            }) == want
        });
        let writes = fake.log(|l| l.writes.len());
        let attaches = fake.log(|l| l.attaches.len());
        deck.act(json!({"name": "open_session", "host": "local", "id": "s1"}))
            .unwrap();
        let end = output_len(&fake, &a);
        // Attached a byte before the end.
        deck.wait(case, |f| {
            f.log(|l| *l.attach_since.last().unwrap()) == end - 1
        });
        // The window at the end replaces the transcript.
        let d = deck.wait_data(case, |d| !has_text(d, "from A"));
        if case == "restarted" {
            assert!(has_text(&d, "new run"), "{case}");
        }
        assert_eq!(d["session"]["status"], "connecting", "{case}");
        assert_eq!(d["session"]["connected"], false, "{case}");
        assert!(fake.log(|l| l.attaches.len()) > attaches, "{case}");
        assert!(
            types_since(&fake, &a, writes).contains(&"get_session_stats".to_owned()),
            "{case}"
        );
        deck.inject(vec![Update::Synced]);
        assert_eq!(deck.data()["session"]["status"], "live", "{case}");
    }
}

/// Every node id of the built-in window drawn with `data`.
fn window_ids(data: &Value) -> Vec<String> {
    fn walk(n: &Node, out: &mut Vec<String>) {
        out.push(n.id.clone());
        for c in &n.children {
            walk(c, out);
        }
    }
    let mut out = Vec::new();
    walk(&window(data), &mut out);
    out
}

fn stats_rec(input: u64, percent: f64) -> Vec<u8> {
    rec(
        json!({"type": "response", "command": "get_session_stats", "id": "parent-9",
        "success": true, "data": {"tokens": {"input": input, "output": 0, "cacheRead": 0,
            "cacheWrite": 0}, "cost": 0, "contextUsage": {"contextWindow": 200_000,
            "percent": percent}}}),
    )
}

fn usage_rec(text: &str, tokens: u64) -> Vec<u8> {
    rec(
        json!({"type": "message_end", "message": {"role": "assistant",
        "content": [{"type": "text", "text": text}], "stopReason": "stop",
        "model": "claude-x", "provider": "anthropic",
        "usage": {"input": 1, "output": 1, "cacheRead": tokens - 2, "cacheWrite": 0}}}),
    )
}

/// A read-only pi session (a subagent) and a deck session with the same
/// transcript have the same header and footer data, and the built-in
/// layout shows the same nodes for them except the composer, which the
/// read-only one has a note instead of.
#[test]
fn a_read_only_session_has_the_data_of_a_deck_session() {
    let records = [
        json!({"type": "message_end", "message": {"role": "user",
            "content": [{"type": "text", "text": "hello"}]}}),
        json!({"type": "message_end", "message": {"role": "assistant",
            "content": [{"type": "text", "text": "hi"}], "stopReason": "stop",
            "model": "claude-x", "provider": "anthropic",
            "usage": {"input": 5, "output": 5, "cacheRead": 990, "cacheWrite": 0}}}),
        json!({"type": "extension_ui_request", "id": "w1", "method": "setWidget",
            "widgetKey": "a", "widgetLines": ["above"]}),
        json!({"type": "extension_ui_request", "id": "w2", "method": "setWidget",
            "widgetKey": "b", "widgetLines": ["below 1", "below 2"],
            "widgetPlacement": "belowEditor"}),
        json!({"type": "extension_ui_request", "id": "w3", "method": "setStatus",
            "statusKey": "s", "statusText": "status"}),
        json!({"type": "queue_update", "steering": ["steer me"], "followUp": []}),
        json!({"type": "extension_ui_request", "id": "req-1", "method": "confirm",
            "title": "Proceed?"}),
        json!({"type": "response", "command": "get_state", "id": "x-1", "success": true,
            "data": {"model": {"id": "claude-x", "provider": "anthropic", "reasoning": true,
                "contextWindow": 200_000}, "thinkingLevel": "high", "isStreaming": false}}),
        json!({"type": "response", "command": "get_session_stats", "id": "x-2",
            "success": true, "data": {"tokens": {"input": 5, "output": 5, "cacheRead": 990,
                "cacheWrite": 0}, "cost": 0.01,
                "contextUsage": {"contextWindow": 200_000, "percent": 0.5}}}),
    ];
    let fake = Fake::new();
    fake.put_row(row_json(
        "sub",
        Some("lead"),
        READ_ONLY_PI,
        "running",
        "running",
    ));
    fake.set_output(
        &SessionRef::new("local", "sub"),
        records.iter().flat_map(|r| rec(r.clone())).collect(),
    );
    let deck = Deck::new(&fake);

    deck.open("local", "s1");
    deck.inject(
        std::iter::once(Update::Synced)
            .chain(records.iter().map(|r| line(r.clone())))
            .collect(),
    );
    let controlled = deck.data();
    assert_eq!(controlled["session"]["status_text"], "live");

    deck.open("local", "sub");
    let read_only = deck.wait_data("the subagent's transcript", |d| {
        d["session"]["status"] == "live" && items(d).len() == items(&controlled).len()
    });
    assert_eq!(read_only["session"]["kind"], "subagent");

    for key in [
        "open",
        "host_label",
        "kind_label",
        "show_transcript",
        "running",
        "live",
        "status",
        "status_text",
        "loading",
        "exited",
        "is_process",
        "view",
        "can_stop",
        "stop_label",
    ] {
        assert_eq!(
            controlled["session"][key], read_only["session"][key],
            "$.session.{key}"
        );
    }
    assert_eq!(read_only["session"]["kind_label"], "pi");
    for key in [
        "stats",
        "footer",
        "extension",
        "pi-queue",
        "streaming",
        "state",
    ] {
        assert_eq!(
            controlled["current"][key], read_only["current"][key],
            "$.current.{key}"
        );
    }
    assert_eq!(read_only["current"]["stats"]["available"], true);
    // The same items (their keys come from where their lines are).
    let unkeyed = |d: &Value| {
        items(d)
            .into_iter()
            .map(|mut i| {
                i.as_object_mut().unwrap().remove("key");
                i
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(unkeyed(&controlled), unkeyed(&read_only));

    // Only the composer's nodes and the note's differ.
    let mut ids = window_ids(&controlled);
    for id in window_ids(&read_only) {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    let differ: Vec<String> = ids
        .into_iter()
        .filter(|id| shown(&controlled, id) != shown(&read_only, id))
        .collect();
    assert_eq!(
        differ,
        [
            "queue-hint",
            "composer",
            "input",
            "read-only-note",
            "pi-read-only",
        ]
    );
    assert_composer(&controlled, true);
    assert_composer(&read_only, false);
    for id in [
        "header",
        "header-subtitle",
        "transcript",
        "pi-widgets-above",
        "pi-widgets-below",
        "status-line",
        "status-spans",
        "status-model",
        "queue-text",
    ] {
        assert!(shown(&read_only, id), "{id}");
    }
}

/// A read-only session's status line shows the latest `get_session_stats`
/// answer its output holds (asked by its parent), in what was read first
/// and in what loading earlier output added; before any, the context usage
/// and the model of the latest assistant message.
#[test]
fn read_only_stats_come_from_the_latest_answer_read() {
    let step = crate::tail::TRANSCRIPT_STEP_BYTES as usize;
    let pad = |out: &mut Vec<u8>, until: usize| {
        let mut n = 0;
        while out.len() < until {
            out.extend(user_rec(&format!("filler {n} {}", "x".repeat(200))));
            n += 1;
        }
    };
    let text = |d: &Value| d["current"]["stats"]["text"].clone();
    let model = |d: &Value| d["current"]["stats"]["model_text"].clone();

    // An answer in the earlier output only: what the transcript tells
    // first, the answer once the earlier output is loaded.
    let fake = Fake::new();
    fake.put_row(row_json(
        "sub",
        Some("lead"),
        READ_ONLY_PI,
        "running",
        "running",
    ));
    let mut out = usage_rec("early", 20_000);
    out.extend(stats_rec(3_000, 10.0));
    pad(&mut out, step * 3 / 2);
    out.extend(usage_rec("late", 30_000));
    fake.set_output(&SessionRef::new("local", "sub"), out);
    let deck = Deck::new(&fake);
    deck.open("local", "sub");
    let d = deck.wait_data("the tail", |d| {
        d["session"]["status"] == "live" && has_text(d, "late")
    });
    assert!(!has_text(&d, "early"));
    assert_eq!(text(&d), "30k context (auto)");
    assert_eq!(model(&d), "anthropic/claude-x");
    assert_eq!(d["current"]["footer"]["text"], "30k context (auto)");
    deck.act(json!({"name": "load_earlier"})).unwrap();
    let d = deck.data();
    assert!(has_text(&d, "early"));
    assert_eq!(text(&d), "10.0%/200k (auto)");

    // Answers in both parts: the later one, before and after loading.
    let fake = Fake::new();
    fake.put_row(row_json(
        "sub",
        Some("lead"),
        READ_ONLY_PI,
        "running",
        "running",
    ));
    let mut out = usage_rec("early", 20_000);
    out.extend(stats_rec(3_000, 10.0));
    pad(&mut out, step * 3 / 2);
    out.extend(usage_rec("late", 30_000));
    out.extend(stats_rec(4_000, 15.0));
    out.extend(user_rec("after the answer"));
    fake.set_output(&SessionRef::new("local", "sub"), out);
    let deck = Deck::new(&fake);
    deck.open("local", "sub");
    let d = deck.wait_data("the tail", |d| {
        d["session"]["status"] == "live" && has_text(d, "after the answer")
    });
    assert_eq!(text(&d), "15.0%/200k (auto)");
    deck.act(json!({"name": "load_earlier"})).unwrap();
    let d = deck.data();
    assert!(has_text(&d, "early"));
    assert_eq!(text(&d), "15.0%/200k (auto)");
}

// -- Hosts the user adds ------------------------------------------------------

/// A transport like `TailnetTransport`: no `local`; `babysit hosts` names
/// the tailnet hosts it is asked, and `ts://a` also names `ts://b`; each
/// host lists one running session, `<name>-s`, except `ts://nope`, which
/// does not answer.
#[derive(Clone, Default)]
struct NoLocal {
    /// The hosts each `babysit hosts` call was given.
    asked: Arc<Mutex<Vec<Vec<String>>>>,
    /// The hosts `babysit hosts` reports offline (the others online).
    offline: Arc<Mutex<Vec<String>>>,
}

impl Transport for NoLocal {
    fn base_hosts(&self) -> Vec<String> {
        Vec::new()
    }
    async fn hosts(&self, known: &[String]) -> Result<Vec<RemoteHost>> {
        self.asked.lock().unwrap().push(known.to_vec());
        let mut out: Vec<String> = known
            .iter()
            .filter(|h| h.starts_with("ts://"))
            .cloned()
            .collect();
        if out.iter().any(|h| h == "ts://a") && !out.iter().any(|h| h == "ts://b") {
            out.push("ts://b".into());
        }
        Ok(reported(&out, &self.offline))
    }
    async fn list(
        &self,
        host: &str,
        _: crate::transport::SessionScope,
    ) -> Result<Vec<SessionInfo>> {
        if host == "ts://nope" {
            anyhow::bail!("no route to host");
        }
        let id = format!("{}-s", host.trim_start_matches("ts://"));
        Ok(vec![SessionInfo::from_value(
            json!({"id": id, "host": host,
            "state": "running",
            "started_at": "2020-01-01T00:00:00Z", "cmd": ["pi", "--mode", "rpc"]}),
        )?])
    }
    async fn status(&self, _: &SessionRef) -> Result<SessionStatus> {
        anyhow::bail!("not here")
    }
    fn attach(&self, _: &SessionRef, _: u64) -> Result<Attachment> {
        anyhow::bail!("not here")
    }
    fn log(&self, _: &SessionRef, _: u64, _: bool) -> Result<LogStream> {
        anyhow::bail!("not here")
    }
    async fn screenshot(&self, _: &SessionRef) -> Result<Screen> {
        anyhow::bail!("not here")
    }
    async fn run(&self, _: &RunSpec) -> Result<SessionRef> {
        anyhow::bail!("not here")
    }
    async fn kill(&self, _: &SessionRef) -> Result<()> {
        anyhow::bail!("not here")
    }
}

fn session_ids(d: &Value) -> Vec<String> {
    let mut ids: Vec<String> = sessions(d)
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    ids
}

/// Without `local`, the host set is the hosts the user added and what
/// they report: empty at first, followed as soon as one that answers is
/// added (one that does not is refused and not saved), saved, and followed
/// from the start of the next run.
#[test]
fn without_local_the_added_hosts_make_the_host_set() {
    let path = scratch_state("added-hosts");
    let t = NoLocal::default();
    let spawn = || Deck {
        fake: Fake::new(),
        h: Engine::spawn(
            SharedTransport::new(t.clone()),
            Some(StateFile::read_write(path.clone())),
        ),
    };
    let deck = spawn();
    let d = deck.wait_data("the empty list", |d| d["deck"]["list_loaded"] == true);
    assert_eq!(d["hosts"], json!([]));
    assert!(sessions(&d).is_empty());

    for bad in ["", "  ", "ssh://x", "ts://", "ts://a b"] {
        let e = deck
            .act(json!({"name": "add_host", "host": bad}))
            .unwrap_err();
        assert!(e.starts_with("add_host:"), "{bad:?}: {e}");
    }
    // A host that does not answer is refused, and nothing is kept.
    let e = deck
        .act(json!({"name": "add_host", "host": "nope"}))
        .unwrap_err();
    assert!(e.contains("cannot reach ts://nope"), "{e}");
    let d = deck.data();
    assert_eq!(d["hosts"], json!([]));
    assert_eq!(d["deck"]["busy"], Value::Null);
    assert!(
        !path.exists()
            || serde_json::from_str::<Value>(&std::fs::read_to_string(&path).unwrap()).unwrap()
                ["hosts"]
                .is_null(),
        "the host was saved"
    );
    // A bare name is a tailnet host.
    deck.act(json!({"name": "add_host", "host": " a "}))
        .unwrap();
    deck.wait_data("the added host and the host it reports", |d| {
        d["hosts"] == json!(["ts://a", "ts://b"]) && session_ids(d) == ["a-s", "b-s"]
    });
    assert!(
        t.asked.lock().unwrap().iter().any(|k| k == &["ts://a"]),
        "`babysit hosts` asks the added host"
    );
    // Adding it again changes nothing.
    deck.act(json!({"name": "add_host", "host": "ts://a"}))
        .unwrap();
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["hosts"], json!(["ts://a"]));
    drop(deck);

    let deck = spawn();
    deck.wait_data("the saved host, followed from the start", |d| {
        d["hosts"] == json!(["ts://a", "ts://b"]) && session_ids(d) == ["a-s", "b-s"]
    });
}

/// With `local` (the Mac), an added host is taken as it is written (an SSH
/// host, say) and follows `local`.
#[test]
fn with_local_an_added_host_follows_local() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.act(json!({"name": "add_host", "host": " devbox "}))
        .unwrap();
    let mut hosts = vec!["local".to_owned(), "devbox".to_owned()];
    hosts.extend(fake.hosts.lock().unwrap().iter().cloned());
    deck.wait_data("the added host", |d| d["hosts"] == json!(hosts));
}

#[test]
fn added_hosts_are_normalized_by_the_transport_kind() {
    use super::list::normalize_host;
    let local = ["local".to_owned()];
    assert_eq!(normalize_host(" devbox ", &local).unwrap(), "devbox");
    assert_eq!(normalize_host("ts://h", &local).unwrap(), "ts://h");
    assert!(normalize_host(" ", &local).is_err());
    assert_eq!(normalize_host("h", &[]).unwrap(), "ts://h");
    assert_eq!(normalize_host("ts://h", &[]).unwrap(), "ts://h");
    assert!(normalize_host("ssh://h", &[]).is_err());
    assert!(normalize_host("ts://h/x", &[]).is_err());
}

/// `reconnect` starts the list watchers and the open session's driver
/// again at once.
#[test]
fn reconnect_restarts_the_list_and_the_open_session() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    let attaches = fake.log(|l| l.attaches.len());
    let lists = fake.log(|l| l.lists);
    deck.act(json!({"name": "reconnect"})).unwrap();
    deck.wait("a new attachment", |f| {
        f.log(|l| l.attaches.len()) > attaches
    });
    deck.wait("the lists read again", |f| f.log(|l| l.lists) > lists);
    assert_eq!(
        deck.data()["session"]["id"],
        "s1",
        "the same session stays open"
    );
}

/// `network_changed` wakes the pauses before trying again (see
/// [`crate::wake`]) and drops no connection, unlike `reconnect`.
#[test]
fn network_changed_wakes_retries_without_reconnecting() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    let (attaches, open) = (fake.log(|l| l.attaches.len()), fake.open());
    let woken = deck.h.with(|e| e.wake.listen());
    deck.act(json!({"name": "network_changed"})).unwrap();
    futures::executor::block_on(woken);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(fake.log(|l| l.attaches.len()), attaches);
    assert_eq!(fake.open(), open, "no connection dropped");
    assert_eq!(deck.driver_session(), Some(SessionRef::new("local", "s1")));
}

/// While the open session's connection does not work after it worked,
/// `$.session.stale_text` says how old the transcript is, published again
/// only when the text changes; it goes once the connection works again
/// (which wakes the other retries) and once the session exited.
#[test]
fn the_stale_text_tells_how_old_a_disconnected_transcript_is() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    let stale = |d: &Value| d["session"]["stale_text"].clone();
    // Connecting for the first time: nothing shown is old.
    assert_eq!(deck.data()["session"]["status"], "connecting");
    assert_eq!(stale(&deck.data()), "");
    deck.inject(synced());
    assert_eq!(deck.data()["session"]["status"], "live");
    assert_eq!(stale(&deck.data()), "");
    deck.inject(vec![Update::State(ConnState::Reconnecting { offset: 0 })]);
    let d = deck.data();
    // Under a minute old: current enough to say nothing.
    assert_eq!(stale(&d), "");
    assert!(shown(&d, "header-link-waiting"));
    // The clock publishes it again only when it reads differently.
    let (texts, patches) = deck.h.with(|e| {
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        e.subscribe(0, tx, None, None);
        let now = e.clock;
        e.shown_conn_mut().unwrap().seen.set_at(now - 58);
        e.mark();
        e.publish();
        while rx.try_recv().is_ok() {}
        let mut texts = Vec::new();
        let mut patches = Vec::new();
        for t in [now, now + 1, now + 2, now + 3, now + 62] {
            e.tick(t);
            e.publish();
            texts.push(
                e.publishing.published(crate::ui::DataUses::ALL).unwrap()["session"]["stale_text"]
                    .clone(),
            );
            let mut n = 0;
            while rx.try_recv().is_ok() {
                n += 1;
            }
            patches.push(n);
        }
        // Back to the real time.
        e.tick(now);
        (texts, patches)
    });
    assert_eq!(
        texts,
        [
            "",
            "",
            "updated 1 min ago",
            "updated 1 min ago",
            "updated 2 min ago"
        ]
    );
    assert_eq!(patches, [0, 0, 1, 0, 1]);
    // Live again: gone, and the other retries are woken.
    let woken = deck.h.with(|e| e.wake.listen());
    deck.inject(vec![Update::State(ConnState::Live)]);
    futures::executor::block_on(woken);
    assert_eq!(stale(&deck.data()), "");
    // Not once the session exited.
    deck.inject(vec![Update::State(ConnState::Reconnecting { offset: 0 })]);
    deck.h.with(|e| {
        let at = e.clock - 120;
        e.shown_conn_mut().unwrap().seen.set_at(at);
    });
    assert_eq!(stale(&deck.data()), "updated 2 min ago");
    deck.inject(vec![Update::State(ConnState::Exited(SessionStatus {
        state: SessionState::Stopped("exited".into()),
        output_bytes: 0,
        exit_code: Some(0),
    }))]);
    let d = deck.data();
    assert_eq!(stale(&d), "");
    assert!(shown(&d, "header-link-ended"));
}

/// A deck transcript kept when switched away from is as old as when it
/// was left while it shows again reconnecting.
#[test]
fn a_kept_transcript_is_as_old_as_when_it_was_left() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    // About a connection that went while not shown (its dialogs, kept
    // transcript or mirror come back): a session switched away from goes
    // at once, as after its idle time, without the test waiting it out.
    deck.drop_left();
    deck.open("local", "s1");
    deck.inject(vec![
        Update::Window {
            frames: Vec::new(),
            from: 0,
        },
        Update::Synced,
        Update::Dialogs(RequestScan::default()),
    ]);
    let left = deck.h.with(|e| {
        let at = e.clock - 600;
        e.shown_conn_mut().unwrap().seen.set_at(at);
        at
    });
    deck.open("local", "s2");
    deck.act(json!({"name": "open_session", "host": "local", "id": "s1"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["session"]["status"], "reconnecting");
    assert_eq!(
        deck.h.with(|e| e.shown_conn().unwrap().seen.at()),
        Some(left)
    );
    assert_eq!(d["session"]["stale_text"], "updated 10 min ago");
}

/// While no host's list can be read, a list with rows says how old they
/// are (`$.deck.list_stale_text`); once a host lists again, it goes.
#[test]
fn the_list_says_how_old_it_is_while_offline() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    assert_eq!(deck.data()["deck"]["list_stale_text"], "");
    fake.fail_lists.store(true, Ordering::SeqCst);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while deck.h.with(|e| e.list.up) {
        assert!(std::time::Instant::now() < deadline, "the list offline");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Under a minute old: current enough to say nothing.
    let d = deck.data();
    assert!(!sessions(&d).is_empty(), "the rows stay");
    assert_eq!(d["deck"]["list_stale_text"], "");
    assert!(!shown(&d, "list-stale"));
    deck.h.with(|e| {
        let at = e.clock - 3 * 60;
        e.list.seen.set_at(at);
    });
    let d = deck.data();
    assert_eq!(d["deck"]["list_stale_text"], "list updated 3 min ago");
    assert!(shown(&d, "list-stale"));
    fake.fail_lists.store(false, Ordering::SeqCst);
    let d = deck.wait_data("the list back", |d| d["deck"]["list_stale_text"] == "");
    assert!(!shown(&d, "list-stale"));
}

#[test]
fn children_are_the_running_sessions_started_from_the_open_one() {
    let fake = Fake::new();
    let child = |host: &str, id: &str, parent: &str, state: &str, cmd: Value, extra: Value| {
        let mut row = json!({"id": id, "host": host, "state": state, "parent": parent,
            "started_at": "2020-01-01T00:00:00Z", "cmd": cmd});
        row.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        fake.put_row(row);
    };
    child(
        "local",
        "p1",
        "s1",
        "running",
        json!(["sleep", "9"]),
        json!({"title": "Wait a bit"}),
    );
    child(
        "ts://h1",
        "a1",
        "s1",
        "running",
        json!(["pi", "--mode", "rpc"]),
        json!({}),
    );
    child("local", "done", "s1", "exited", json!(["true"]), json!({}));
    child(
        "local",
        "other",
        "s2",
        "running",
        json!(["sleep", "9"]),
        json!({}),
    );
    let deck = Deck::new(&fake);
    assert_eq!(deck.data()["children"], json!([]));

    deck.open("local", "s1");
    let d = deck.data();
    let rows = d["children"].as_array().unwrap();
    let keys: Vec<&str> = rows.iter().map(|r| r["key"].as_str().unwrap()).collect();
    assert_eq!(keys, ["local/p1", "ts://h1/a1"]);
    // The host and id as the list keys them: what `open_session` takes.
    assert_eq!(
        (&rows[0]["host"], &rows[0]["id"]),
        (&json!("local"), &json!("p1"))
    );
    assert_eq!(
        (&rows[1]["host"], &rows[1]["id"]),
        (&json!("ts://h1"), &json!("a1"))
    );
    assert_eq!(rows[0]["label"], "Wait a bit");
    assert_eq!(rows[0]["process"], true);
    assert_eq!(rows[0]["host_label"], Value::Null);
    assert_eq!(rows[1]["label"], "pi --mode rpc");
    assert_eq!(rows[1]["subagent"], true);
    assert_eq!(rows[1]["host_label"], "h1");
    assert!(rows[0]["duration"].as_str().unwrap().ends_with('m'));
    // The host as the app names it.
    deck.act(json!({"name": "rename_host", "host": "ts://h1", "label": "Build box"}))
        .unwrap();
    assert_eq!(deck.data()["children"][1]["host_label"], "Build box");
    deck.act(json!({"name": "rename_host", "host": "ts://h1"}))
        .unwrap();
    assert_eq!(deck.data()["children"][1]["host_label"], "h1");

    deck.open("local", "s2");
    let keys: Vec<Value> = deck.data()["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["key"].clone())
        .collect();
    assert_eq!(keys, [json!("local/other")]);
}

/// A deck session that runs opens from the end of its output, as a
/// read-only transcript does: the window shows with an `earlier` row, the
/// session is live once pi answers on the attach, and nothing asks pi for
/// its conversation. Scrolling up loads the output before the window and
/// rebuilds the transcript with it, keeping the lines read since, notices
/// and the dialogs the app answered. Switched away from and back, it shows
/// the same transcript and still loads earlier output.
#[test]
fn a_deck_session_opens_from_the_end_of_its_output_and_loads_earlier() {
    let fake = Fake::new();
    let s1 = SessionRef::new("local", "s1");
    let mut output = Vec::new();
    for i in 0..3000 {
        let l = json!({"type": "message_end", "message": {"role": "user",
            "content": [{"type": "text", "text": format!("line {i:04} {}", "x".repeat(60))}]}});
        output.extend(l.to_string().into_bytes());
        output.push(b'\n');
    }
    let dialog = json!({"type": "extension_ui_request", "id": "d1", "method": "confirm",
        "title": "?"});
    output.extend(dialog.to_string().into_bytes());
    output.push(b'\n');
    let o = output.len() as u64;
    let step = crate::tail::TRANSCRIPT_STEP_BYTES;
    assert!(o > step && o < 2 * step);
    fake.set_output(&s1, output);
    fake.answer_sync.store(true, Ordering::SeqCst);
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    let d = deck.wait_data("live", |d| d["session"]["status"] == "live");
    let items = d["current"]["items"].as_array().unwrap();
    assert_eq!(items[0]["kind"], "earlier", "{:#?}", &items[..2]);
    let text = d["current"]["items"].to_string();
    assert!(text.contains("line 2999") && !text.contains("line 0000"));
    assert_eq!(
        fake.log(|l| l.attach_since.clone()),
        [o - 1],
        "a byte early"
    );
    // The window, then the dialogs before it (none: nothing asked there).
    assert!(
        fake.log(|l| l.logs.iter().all(|(s, since)| *s == s1 && *since < o)),
        "only the output before the attach is read"
    );
    let written: Vec<Value> =
        fake.log(|l| l.writes.iter().map(|(_, v)| v["type"].clone()).collect());
    // The status line; once pi answered, the models it offers, and the
    // thinking levels of the model `get_state` named.
    assert_eq!(
        written,
        [
            json!("get_state"),
            json!("get_session_stats"),
            json!("get_available_models"),
            json!("get_available_thinking_levels")
        ]
    );

    // A line read since, a notice and an answered dialog.
    deck.inject(vec![message(
        json!({"role": "user", "content": "live line"}),
    )]);
    deck.act(json!({"name": "answer_dialog", "host": "local", "id": "s1",
        "request_id": "d1", "answer": {"confirmed": true}}))
        .unwrap();
    let answered = |d: &Value| dialog_item(d, "d1")["pending"] == false;
    deck.wait_data("answered", answered);
    deck.inject(vec![Update::Notice {
        level: NoticeLevel::Info,
        text: "a notice".into(),
    }]);

    deck.act(json!({"name": "load_earlier"})).unwrap();
    let d = deck.wait_data("earlier output", |d| {
        d["current"]["items"].to_string().contains("line 0000")
    });
    let items = d["current"]["items"].as_array().unwrap();
    assert_ne!(items[0]["kind"], "earlier", "the output's start");
    assert!(d["current"]["prepended"].as_i64().unwrap() > 0);
    let text = d["current"]["items"].to_string();
    for s in ["line 2999", "live line", "a notice"] {
        assert!(text.contains(s), "{s}");
    }
    assert!(answered(&d), "{:#}", dialog_item(&d, "d1"));
    // The keys of the items shown before stay: one item per line.
    let keys: HashSet<String> = items.iter().map(|i| i["key"].to_string()).collect();
    assert_eq!(keys.len(), items.len());

    // Switched away until its connection went, and back: the kept
    // transcript, from where it starts.
    deck.open("local", "s2");
    deck.wait_gone("local", "s1");
    deck.open("local", "s1");
    let d = deck.wait_data("resumed", |d| d["session"]["status"] == "live");
    assert!(d["current"]["items"].to_string().contains("line 0000"));
    assert_eq!(fake.log(|l| l.attach_since.len()), 3);
    let written: Vec<Value> =
        fake.log(|l| l.writes.iter().map(|(_, v)| v["type"].clone()).collect());
    assert!(!written.contains(&json!("get_messages")), "{written:?}");
}

/// A kept transcript resumed from the cache still loads earlier output.
#[test]
fn a_resumed_deck_transcript_loads_earlier_output() {
    let fake = Fake::new();
    let s1 = SessionRef::new("local", "s1");
    let mut output = Vec::new();
    for i in 0..3000 {
        let l = json!({"type": "message_end", "message": {"role": "user",
            "content": [{"type": "text", "text": format!("line {i:04} {}", "x".repeat(60))}]}});
        output.extend(l.to_string().into_bytes());
        output.push(b'\n');
    }
    fake.set_output(&s1, output);
    fake.answer_sync.store(true, Ordering::SeqCst);
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.wait_data("dialogs reported", |d| d["session"]["status"] == "live");
    deck.wait("the dialogs", |_| {
        deck.h.with(|e| {
            e.shown_conn().is_some_and(|o| {
                matches!(
                    o.body,
                    Body::Deck {
                        dialogs_reported: true,
                        ..
                    }
                )
            })
        })
    });
    deck.open("local", "s2");
    deck.open("local", "s1");
    let d = deck.wait_data("resumed", |d| d["session"]["status"] == "live");
    assert_eq!(d["current"]["items"][0]["kind"], "earlier");
    deck.act(json!({"name": "load_earlier"})).unwrap();
    deck.wait_data("earlier output", |d| {
        d["current"]["items"].to_string().contains("line 0000")
    });
}

/// A deck session that starts over (it restarted, or a kept transcript was
/// too far behind) gets a new window: it replaces the transcript, keeping
/// its notices; the dialogs pending in it are kept apart and restored with
/// the ones the scan reports.
#[test]
fn a_new_window_replaces_the_deck_transcript() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.inject(vec![
        Update::Synced,
        message(json!({"role": "user", "content": "before the restart"})),
        dialog_request("old", "confirm", json!({})),
        Update::Dialogs(RequestScan::default()),
    ]);
    let frame = |v: Value, start: u64| {
        let bytes = v.to_string().into_bytes();
        crate::framing::Frame {
            start,
            end: start + bytes.len() as u64 + 1,
            bytes,
            marker: false,
        }
    };
    deck.inject(vec![
        Update::State(ConnState::Connecting),
        Update::Notice {
            level: NoticeLevel::Info,
            text: "it restarted: loading the transcript again".into(),
        },
        Update::Window {
            frames: vec![frame(
                json!({"type": "message_end", "message": {"role": "user", "content": "after"}}),
                0,
            )],
            from: 0,
        },
    ]);
    let d = deck.data();
    let text = d["current"]["items"].to_string();
    assert!(!text.contains("before the restart"), "{text}");
    assert!(text.contains("after") && text.contains("loading the transcript again"));
    assert_eq!(d["current"]["items"][0]["kind"], "notice", "notices first");
    assert_eq!(d["session"]["status"], "connecting");
    deck.inject(vec![
        Update::Synced,
        Update::Dialogs(RequestScan::default()),
    ]);
    let d = deck.data();
    assert_eq!(d["session"]["status"], "live");
    assert_eq!(dialog_item(&d, "old")["pending"], true, "kept and restored");
}

/// A process's Log view reads the end of its output and loads earlier
/// output on scrolling up, as a transcript does: a `log_earlier` row first,
/// the header says its list is the log's and can load earlier, and the
/// lines shown keep their keys (where they start) while `$.log.prepended`
/// says how far they moved. New lines past the log's bound push the first
/// ones out, which brings the row back, saying the log keeps all it can.
#[test]
fn a_process_log_loads_earlier_output_and_keeps_its_end() {
    let fake = Fake::all_kinds();
    let deck = Deck::new(&fake);
    deck.show_all();
    let proc_row = row_by_kind(&deck.data(), "process", true);
    let s = item_ref(&proc_row);
    let mut output = Vec::new();
    let mut i = 0;
    while (output.len() as u64) < crate::tail::LOG_STEP_BYTES * 3 / 2 {
        output.extend(format!("\x1b[1mline {i:05}\x1b[0m {}\n", "y".repeat(50)).into_bytes());
        i += 1;
    }
    let last = i - 1;
    fake.set_output(&s, output);
    deck.open(&s.host, &s.id);
    let d = deck.wait_data("the end of the log", |d| {
        d["log"]["lines"]
            .to_string()
            .contains(&format!("line {last:05}"))
    });
    let lines = d["log"]["lines"].as_array().unwrap();
    assert_eq!(lines[0]["kind"], "log_earlier", "{:#}", lines[0]);
    assert_eq!(lines[0]["more"], true);
    assert!(!d["log"]["lines"].to_string().contains("line 00000"));
    let header = deck.h.with(|e| e.header());
    assert!(header.log_view && header.can_load_earlier);
    assert_eq!(header.items(), "$.log.lines");
    let first_key = lines[1]["key"].clone();

    deck.act(json!({"name": "load_earlier"})).unwrap();
    let d = deck.wait_data("earlier output", |d| {
        d["log"]["lines"].to_string().contains("line 00000")
    });
    let lines = d["log"]["lines"].as_array().unwrap();
    assert_eq!(lines[0]["text"], format!("line 00000 {}", "y".repeat(50)));
    let moved = d["log"]["prepended"].as_i64().unwrap();
    let at = lines.iter().position(|l| l["key"] == first_key).unwrap();
    assert_eq!(
        at as i64,
        1 + moved,
        "the line shown first moved by `prepended`"
    );
    let keys: HashSet<String> = lines.iter().map(|l| l["key"].to_string()).collect();
    assert_eq!(keys.len(), lines.len());
    let header = deck.h.with(|e| e.header());
    assert!(!header.can_load_earlier, "the output's start");
    assert_eq!(header.prepended, moved);

    // Past the bound: the first lines go, and the row comes back.
    let count = lines.len();
    deck.h.with(|e| {
        let p = match &mut e.shown_conn_mut().unwrap().body {
            Body::Process(p) => p,
            _ => unreachable!(),
        };
        // Two lines of 40 characters.
        let mut small = crate::tail::LogBuffer::new(2 * (40 + crate::tail::LOG_LINE_OVERHEAD));
        small.push("a".repeat(40), 0);
        small.push("b".repeat(40), 41);
        p.log = small;
        p.log_prepended = 0;
        e.mark();
    });
    deck.inject(vec![Update::LogLine {
        text: "c".repeat(40),
        start: 82,
    }]);
    let d = deck.data();
    let lines = d["log"]["lines"].as_array().unwrap();
    assert_eq!(lines[0]["kind"], "log_earlier");
    assert_eq!(lines[0]["kept_all"], true);
    assert_eq!(lines[1]["key"], 41);
    // One line went, the row came: the others stay where they were.
    assert_eq!(d["log"]["prepended"], 0);
    assert!(!deck.h.with(|e| e.header()).can_load_earlier);
    assert!(count > 3);
}

/// A new window (the session restarted) drops earlier output still being
/// read for the old one, and answers its request first.
#[test]
fn a_new_window_answers_a_load_earlier_in_flight() {
    let fake = Fake::new();
    let s1 = SessionRef::new("local", "s1");
    let mut output = Vec::new();
    for i in 0..3000 {
        let l = json!({"type": "message_end", "message": {"role": "user",
            "content": [{"type": "text", "text": format!("line {i:04} {}", "x".repeat(60))}]}});
        output.extend(l.to_string().into_bytes());
        output.push(b'\n');
    }
    fake.set_output(&s1, output);
    fake.answer_sync.store(true, Ordering::SeqCst);
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.wait_data("live", |d| d["session"]["status"] == "live");
    fake.hold_reads.store(true, Ordering::SeqCst);
    let reads = || fake.log(|l| l.follows.iter().filter(|f| !**f).count());
    let before = reads();
    let action: Action =
        serde_json::from_value(json!({"name": "load_earlier", "host": "local", "id": "s1"}))
            .unwrap();
    let in_flight = deck.h.action(action);
    deck.wait("the earlier read", |_| reads() > before);
    deck.h.with(|e| {
        e.apply_shown(vec![Update::Window {
            frames: Vec::new(),
            from: 10,
        }])
    });
    assert!(futures::executor::block_on(in_flight).is_ok());
    assert!(
        deck.h
            .with(|e| e.shown_conn().unwrap().replay().unwrap().loading.is_none())
    );
}

// -- The outbox --------------------------------------------------------

/// The open session's outbox entries (`$.session.outbox`).
fn outbox(d: &Value) -> Vec<Value> {
    d["session"]["outbox"].as_array().unwrap().clone()
}

/// The messages of the prompts written to sessions, in order.
fn prompt_texts(fake: &Fake) -> Vec<String> {
    writes_of(fake, "prompt")
        .iter()
        .map(|p| p["message"].as_str().unwrap().to_owned())
        .collect()
}

impl Deck {
    /// Runs `name` (`cancel_outbox`) on entry `key` of the
    /// open session.
    fn act_on_entry(&self, name: &str, key: &Value) -> Result<Value, String> {
        let d = self.data();
        self.act(json!({"name": name, "host": d["session"]["host"],
            "id": d["session"]["id"], "key": key}))
    }
}

/// Queued while the host cannot be reached (calls without an answer, and
/// `written: "none"`), the prompt is sent again with the same key until it
/// goes, and written exactly once; a lost answer is repeated with the same
/// key too, which babysit does not write again. Sent while the session is
/// not even connected.
#[test]
fn outbox_entries_are_written_exactly_once() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    fake.script(&[
        SendHow::NoAnswer,
        SendHow::Unwritten,
        SendHow::NoAnswer,
        SendHow::LoseAnswer,
    ]);
    deck.act(json!({"name": "send_prompt", "text": "one"}))
        .unwrap();
    let d = deck.wait_data("the written entry", |d| {
        outbox(d).first().is_some_and(|e| e["sent"] == true)
    });
    assert_eq!(d["session"]["status"], "connecting");
    let calls = fake.keyed_calls();
    assert_eq!(calls.len(), 5, "{calls:?}");
    assert!(calls.iter().all(|c| c == &calls[0]), "{calls:?}");
    assert_eq!(prompt_texts(&fake), ["one"]);
}

/// Entries of a session go in order, one at a time: the second waits until
/// the first is written.
#[test]
fn outbox_entries_keep_their_order() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    fake.script(&[SendHow::Unwritten, SendHow::Unwritten, SendHow::Unwritten]);
    deck.act(json!({"name": "send_prompt", "text": "first"}))
        .unwrap();
    deck.act(json!({"name": "send_prompt", "text": "second"}))
        .unwrap();
    let d = deck.wait_data("both written", |d| {
        outbox(d).len() == 2 && outbox(d).iter().all(|e| e["sent"] == true)
    });
    assert_eq!(outbox(&d)[0]["text"], "first");
    assert_eq!(prompt_texts(&fake), ["first", "second"]);
    let keys: Vec<String> = fake.keyed_calls().into_iter().map(|c| c.0).collect();
    assert_eq!(keys.len(), 5);
    assert!(keys[..4].iter().all(|k| *k == keys[0]));
    assert_ne!(keys[4], keys[0]);
}

/// The driver forgets the ids it was given when it starts over at the end
/// of the output (their answers may be in what it skips); the outbox gives
/// it those of its prompts still on their way again, so their answers are
/// still taken as the session's own.
#[test]
fn outbox_prompts_are_expected_again_when_the_driver_starts_over() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    fake.script(&[SendHow::Unwritten; 50]);
    deck.act(json!({"name": "send_prompt", "text": "queued"}))
        .unwrap();
    let d = deck.wait_data("the entry", |d| !outbox(d).is_empty());
    let key = outbox(&d)[0]["key"].as_str().unwrap().to_owned();
    let (forgot, expected) = deck.h.with(move |e| {
        let Some(Body::Deck { controller, .. }) = e.shown_conn().map(|o| &o.body) else {
            panic!("a deck session")
        };
        let crate::agent::Controller::Pi(sync) = controller.clone();
        // What the driver does when it starts over, then reports.
        sync.borrow_mut().resync();
        let forgot = !sync.borrow().is_ours(&key);
        e.apply_shown(vec![Update::State(ConnState::Connecting)]);
        let expected = sync.borrow().is_ours(&key);
        (forgot, expected)
    });
    assert!(forgot, "forgotten on starting over");
    assert!(expected, "expected again");
    fake.keyed.lock().unwrap().script.clear();
}

/// Cancel: a queued entry at once, its text back for the composer; one
/// being sent only when that send writes nothing (and it is not tried
/// again), otherwise it is sent and the cancel says it could not be.
#[test]
fn outbox_entries_are_cancelled() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");

    // Queued (nothing written yet, waiting to try again).
    fake.script(&[SendHow::Unwritten; 50]);
    deck.act(json!({"name": "send_prompt", "text": "queued"}))
        .unwrap();
    let d = deck.wait_data("a retry", |d| {
        outbox(d)
            .first()
            .is_some_and(|e| e["state_text"].as_str().unwrap().contains("last try"))
    });
    let key = outbox(&d)[0]["key"].clone();
    assert_eq!(outbox(&d)[0]["can_cancel"], true);
    let r = deck.act_on_entry("cancel_outbox", &key).unwrap();
    assert_eq!(r["text"], "queued");
    assert_eq!(outbox(&deck.data()), Vec::<Value>::new());
    fake.keyed.lock().unwrap().script.clear();
    let calls = fake.keyed_calls().len();
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(fake.keyed_calls().len(), calls, "sent after its cancel");
    assert!(prompt_texts(&fake).is_empty());

    // Sending, and the send writes nothing: cancelled, not tried again.
    fake.hold_sends(true);
    fake.script(&[SendHow::Unwritten]);
    deck.act(json!({"name": "send_prompt", "text": "racing"}))
        .unwrap();
    let d = deck.wait_data("sending", |d| {
        outbox(d).first().is_some_and(|e| e["sending"] == true)
    });
    let key = outbox(&d)[0]["key"].clone();
    let reply = {
        let d = deck.data();
        let action: Action = serde_json::from_value(json!({"name": "cancel_outbox",
            "host": d["session"]["host"], "id": d["session"]["id"], "key": key}))
        .unwrap();
        deck.h.action(action)
    };
    let d = deck.wait_data("the cancel request", |d| {
        outbox(d).first().is_some_and(|e| e["can_cancel"] == false)
    });
    assert_eq!(outbox(&d)[0]["state_text"], "sending… (cancel requested)");
    fake.hold_sends(false);
    let r = futures::executor::block_on(reply).unwrap();
    assert_eq!(r["text"], "racing");
    assert_eq!(outbox(&deck.data()), Vec::<Value>::new());
    std::thread::sleep(Duration::from_millis(150));
    assert!(prompt_texts(&fake).is_empty());

    // Sending, and the send writes it: it was sent.
    fake.hold_sends(true);
    deck.act(json!({"name": "send_prompt", "text": "too late"}))
        .unwrap();
    let d = deck.wait_data("sending", |d| {
        outbox(d).first().is_some_and(|e| e["sending"] == true)
    });
    let key = outbox(&d)[0]["key"].clone();
    let reply = {
        let d = deck.data();
        let action: Action = serde_json::from_value(json!({"name": "cancel_outbox",
            "host": d["session"]["host"], "id": d["session"]["id"], "key": key}))
        .unwrap();
        deck.h.action(action)
    };
    deck.wait_data("the cancel request", |d| {
        outbox(d).first().is_some_and(|e| e["can_cancel"] == false)
    });
    fake.hold_sends(false);
    let e = futures::executor::block_on(reply).unwrap_err();
    assert!(e.contains("could not be cancelled"), "{e}");
    let d = deck.data();
    assert_eq!(
        outbox(&d)[0]["state_text"],
        "sent: it could not be cancelled"
    );
    assert_eq!(prompt_texts(&fake), ["too late"]);
    // Written: no longer cancelled.
    let e = deck.act_on_entry("cancel_outbox", &key).unwrap_err();
    assert!(e.contains("can no longer be cancelled"), "{e}");
}

/// The warning notices saying that a cancelled entry may have been sent.
fn maybe_sent_warnings(d: &Value) -> usize {
    d["deck"]["notices"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| {
            n["level"] == "warning" && n["text"].as_str().unwrap().contains("may have been sent")
        })
        .count()
}

/// A cancel takes back an entry that may have been written too (a try
/// whose answer was lost, a try without an answer, a partial write, a
/// queued entry whose earlier try had no answer): it leaves, is not sent
/// again, and its text comes back for the composer, with a warning notice
/// that it may have been sent.
#[test]
fn a_cancel_of_what_may_have_been_sent_warns() {
    for how in [SendHow::LoseAnswer, SendHow::NoAnswer, SendHow::Maybe] {
        let fake = Fake::new();
        let deck = Deck::new(&fake);
        deck.open("local", "s1");
        // The cancel waits for the call that is out.
        fake.hold_sends(true);
        fake.script(&[how]);
        deck.act(json!({"name": "send_prompt", "text": "maybe"}))
            .unwrap();
        let d = deck.wait_data("sending", |d| {
            outbox(d).first().is_some_and(|e| e["sending"] == true)
        });
        let key = outbox(&d)[0]["key"].clone();
        let reply = {
            let action: Action = serde_json::from_value(json!({"name": "cancel_outbox",
                "host": d["session"]["host"], "id": d["session"]["id"], "key": key}))
            .unwrap();
            deck.h.action(action)
        };
        deck.wait_data("the cancel request", |d| {
            outbox(d).first().is_some_and(|e| e["can_cancel"] == false)
        });
        fake.hold_sends(false);
        let r = futures::executor::block_on(reply).unwrap();
        assert_eq!(r["text"], "maybe", "{how:?}");
        let d = deck.data();
        assert_eq!(outbox(&d), Vec::<Value>::new(), "{how:?}");
        assert_eq!(maybe_sent_warnings(&d), 1, "{how:?}");
        // Not sent again.
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(fake.keyed_calls().len(), 1, "{how:?}");
    }

    // Queued after a try without an answer.
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    let mut script = vec![SendHow::NoAnswer];
    script.extend([SendHow::Unwritten; 50]);
    fake.script(&script);
    deck.act(json!({"name": "send_prompt", "text": "queued"}))
        .unwrap();
    let d = deck.wait_data("a retry", |d| {
        outbox(d)
            .first()
            .is_some_and(|e| e["queued"] == true && fake.keyed_calls().len() >= 2)
    });
    let key = outbox(&d)[0]["key"].clone();
    let r = deck.act_on_entry("cancel_outbox", &key).unwrap();
    assert_eq!(r["text"], "queued");
    let d = deck.data();
    assert_eq!(outbox(&d), Vec::<Value>::new());
    assert_eq!(maybe_sent_warnings(&d), 1);
    fake.keyed.lock().unwrap().script.clear();
    let calls = fake.keyed_calls().len();
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(fake.keyed_calls().len(), calls, "sent after its cancel");
}

/// What the engine keeps of a session to send to it (its input may be
/// torn, the app titled it) goes once the session ended.
#[test]
fn what_is_kept_of_a_session_goes_when_it_ends() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.open("local", "s1");
    fake.script(&[SendHow::Maybe]);
    deck.act(json!({"name": "send_prompt", "text": "torn"}))
        .unwrap();
    deck.wait_data("the failed entry", |d| {
        outbox(d).first().is_some_and(|e| e["failed"] == true)
    });
    let s1 = SessionRef::new("local", "s1");
    let torn = |deck: &Deck| {
        deck.h
            .with(|e| e.outbox.saved()["torn"].as_array().unwrap().len())
    };
    assert_eq!(torn(&deck), 1);
    {
        let s1 = s1.clone();
        deck.h.with(move |e| e.titled.insert(s1));
    }
    fake.put_row(row_json("s1", None, PI, "exited", "exited"));
    wait_for("s1's state to go", || {
        let s1 = s1.clone();
        torn(&deck) == 0 && deck.h.with(move |e| !e.titled.contains(&s1))
    });
}

/// An entry whose session its host's complete list (the sessions that
/// run, and those that ended) no longer has fails as not found, its text
/// kept, instead of being tried again for good.
#[test]
fn entries_of_a_session_the_list_no_longer_has_fail() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.open("local", "s1");
    fake.script(&[SendHow::Unwritten; 1000]);
    deck.act(json!({"name": "send_prompt", "text": "nobody there"}))
        .unwrap();
    deck.wait_data("queued", |d| !outbox(d).is_empty());
    fake.rows
        .lock()
        .unwrap()
        .retain(|r| !(r.host == "local" && r.id == "s1"));
    let d = deck.wait_data("not found", |d| {
        outbox(d).first().is_some_and(|e| e["failed"] == true)
    });
    let e = &outbox(&d)[0];
    assert_eq!(e["state_text"], "not sent: session not found");
    assert_eq!(e["text"], "nobody there");
    let calls = fake.keyed_calls().len();
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(fake.keyed_calls().len(), calls, "not tried again");
    // Certainly not written: cancelled, its text back.
    let r = deck.act_on_entry("cancel_outbox", &e["key"]).unwrap();
    assert_eq!(r["text"], "nobody there");
}

/// A send that may have been partly written fails and holds the entries
/// after it until it is cancelled (its text back, a warning that it may
/// have been sent); the next send there ends the line first with a lone
/// newline (a key of its own). pi's response to its id would still have
/// accepted it.
#[test]
fn a_partly_written_entry_holds_the_queue_until_cancelled() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    fake.script(&[SendHow::Maybe]);
    deck.act(json!({"name": "send_prompt", "text": "torn"}))
        .unwrap();
    deck.act(json!({"name": "send_prompt", "text": "after"}))
        .unwrap();
    let d = deck.wait_data("the failed entry", |d| {
        outbox(d).first().is_some_and(|e| e["failed"] == true)
    });
    let failed = outbox(&d)[0].clone();
    assert!(
        failed["state_text"]
            .as_str()
            .unwrap()
            .starts_with("may have been partly sent"),
        "{failed}"
    );
    assert_eq!(failed["can_cancel"], true);
    assert_eq!(outbox(&d)[1]["queued"], true);
    std::thread::sleep(Duration::from_millis(100));
    // Held behind it.
    assert_eq!(fake.keyed_calls().len(), 1);
    let r = deck.act_on_entry("cancel_outbox", &failed["key"]).unwrap();
    assert_eq!(r["text"], "torn");
    assert_eq!(maybe_sent_warnings(&deck.data()), 1);
    deck.wait_data("the next written", |d| {
        outbox(d).len() == 1 && outbox(d)[0]["sent"] == true
    });
    let calls = fake.keyed_calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    // The newline (babysit adds it to the empty text), then the next.
    assert_eq!(calls[1].1, "");
    assert_ne!(calls[1].0, failed["key"].as_str().unwrap());
    assert_eq!(prompt_texts(&fake), ["torn", "after"]);

    // pi's response to a partly written entry accepts it.
    fake.script(&[SendHow::Maybe]);
    deck.act(json!({"name": "send_prompt", "text": "whole after all"}))
        .unwrap();
    let d = deck.wait_data("the failed entry", |d| {
        outbox(d).iter().any(|e| e["failed"] == true)
    });
    let key = outbox(&d).iter().find(|e| e["failed"] == true).unwrap()["key"].clone();
    deck.inject(vec![line(
        json!({"type": "response", "id": key, "command": "prompt", "success": true}),
    )]);
    assert!(outbox(&deck.data()).iter().all(|e| e["key"] != key));
}

/// pi refusing a written prompt for good fails it with pi's error, its
/// text kept.
#[test]
fn a_prompt_pi_refuses_fails() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.act(json!({"name": "send_prompt", "text": "no model?"}))
        .unwrap();
    let d = deck.wait_data("sent", |d| {
        outbox(d).first().is_some_and(|e| e["sent"] == true)
    });
    let key = outbox(&d)[0]["key"].clone();
    deck.inject(vec![line(
        json!({"type": "response", "id": key, "command": "prompt",
        "success": false, "error": "No model selected"}),
    )]);
    let e = outbox(&deck.data())[0].clone();
    assert_eq!(e["failed"], true);
    assert_eq!(e["state_text"], "pi refused it: No model selected");
    assert_eq!(e["text"], "no model?");
}

/// A prompt pi refuses while it compacts waits, holding the entries after
/// it, and is sent again with a new key and command id once pi says the
/// compaction ended, even in the same batch as the refusal.
#[test]
fn a_prompt_pi_refuses_while_it_compacts_is_sent_again() {
    const BUSY: &str = "Cannot submit a prompt while compaction is in progress. Wait for \
                        compaction to finish and retry.";
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.act(json!({"name": "send_prompt", "text": "later"}))
        .unwrap();
    let d = deck.wait_data("sent", |d| {
        outbox(d).first().is_some_and(|e| e["sent"] == true)
    });
    let old = outbox(&d)[0]["key"].as_str().unwrap().to_owned();
    deck.inject(vec![line(
        json!({"type": "response", "id": old, "command": "prompt",
        "success": false, "error": BUSY}),
    )]);
    let d = deck.data();
    let e = &outbox(&d)[0];
    assert_eq!(e["queued"], true, "{e}");
    assert_eq!(e["can_cancel"], true);
    assert_eq!(
        e["state_text"],
        format!("waiting to send again (pi refused it: {BUSY})")
    );
    let new = e["key"].as_str().unwrap().to_owned();
    assert_ne!(new, old);
    deck.act(json!({"name": "send_prompt", "text": "behind"}))
        .unwrap();
    std::thread::sleep(Duration::from_millis(150));
    // Neither goes while pi compacts.
    assert_eq!(prompt_texts(&fake), ["later"]);
    deck.inject(vec![line(
        json!({"type": "compaction_end", "reason": "manual", "aborted": false}),
    )]);
    deck.wait("both sent", |f| {
        prompt_texts(f) == ["later", "later", "behind"]
    });
    let calls = fake.keyed_calls();
    let again: Value = serde_json::from_str(&calls[1].1).unwrap();
    assert_eq!(calls[1].0, new);
    assert_eq!(again["id"], new.as_str());

    // Refused and the compaction's end in one batch: sent again.
    let d = deck.wait_data("sent", |d| {
        outbox(d)
            .iter()
            .any(|e| e["text"] == "behind" && e["sent"] == true)
    });
    let key = outbox(&d).iter().find(|e| e["text"] == "behind").unwrap()["key"].clone();
    deck.inject(vec![
        line(json!({"type": "response", "id": key, "command": "prompt",
            "success": false, "error": BUSY})),
        line(json!({"type": "compaction_end", "reason": "manual", "aborted": true})),
    ]);
    deck.wait("sent again", |f| {
        prompt_texts(f) == ["later", "later", "behind", "behind"]
    });
}

/// A host whose babysit has no keyed send (the worker, or the CLI): the
/// session's entries wait for its attachment to be live and are written
/// there, once.
#[test]
fn without_keyed_sends_entries_wait_for_the_attachment() {
    for how in [SendHow::Unsupported, SendHow::UsageError] {
        let fake = Fake::new();
        let deck = Deck::new(&fake);
        deck.open("local", "s1");
        fake.script(&[how]);
        deck.act(json!({"name": "send_prompt", "text": "old host"}))
            .unwrap();
        let d = deck.wait_data("waiting", |d| {
            outbox(d)
                .first()
                .is_some_and(|e| e["state_text"] == "waiting for the connection")
        });
        assert_eq!(d["session"]["status"], "connecting");
        assert!(prompt_texts(&fake).is_empty());
        deck.inject(synced());
        deck.wait("the write", |f| prompt_texts(f) == ["old host"]);
        deck.wait_data("sent", |d| {
            outbox(d).first().is_some_and(|e| e["sent"] == true)
        });
        // One keyed call only; the attachment wrote it.
        assert_eq!(fake.keyed_calls().len(), 1, "{how:?}");
    }
}

/// An entry whose session ended fails (its text kept, no retry), and the
/// written ones leave.
#[test]
fn entries_of_a_session_that_ended_fail() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    fake.script(&[SendHow::Unwritten; 1000]);
    deck.act(json!({"name": "send_prompt", "text": "too late"}))
        .unwrap();
    deck.wait_data("queued", |d| !outbox(d).is_empty());
    fake.put_row(row_json("s1", None, PI, "exited", "exited"));
    let d = deck.wait_data("failed", |d| {
        outbox(d).first().is_some_and(|e| e["failed"] == true)
    });
    let e = &outbox(&d)[0];
    assert!(
        e["state_text"]
            .as_str()
            .unwrap()
            .starts_with("not sent: the session ended"),
        "{e}"
    );
    assert_eq!(e["text"], "too late");
    assert!(prompt_texts(&fake).is_empty());
}

/// A prompt too long for one argument takes the live path (only while
/// connected), and no live-path prompt overtakes unsent entries.
#[test]
fn long_prompts_take_the_live_path() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    let long = "x".repeat(super::outbox::MAX_COMMAND + 1);
    let e = deck
        .act(json!({"name": "send_prompt", "text": long}))
        .unwrap_err();
    assert!(e.starts_with("not connected"), "{e}");
    deck.inject(synced());
    deck.act(json!({"name": "send_prompt", "text": long}))
        .unwrap();
    assert_eq!(prompt_texts(&fake), std::slice::from_ref(&long));
    assert!(fake.keyed_calls().is_empty());

    // Behind an unsent entry: refused.
    fake.script(&[SendHow::Unwritten; 1000]);
    deck.act(json!({"name": "send_prompt", "text": "short"}))
        .unwrap();
    deck.wait_data("queued", |d| !outbox(d).is_empty());
    let e = deck
        .act(json!({"name": "send_prompt", "text": long}))
        .unwrap_err();
    assert_eq!(e, "earlier messages are still being sent: prompt not sent");
    let e = deck
        .act(json!({"name": "send_rpc", "rpc": {"type": "prompt", "message": "hi"}}))
        .unwrap_err();
    assert!(e.starts_with("earlier messages"), "{e}");
    assert_eq!(prompt_texts(&fake).len(), 1);
}

/// A dialog answered through the outbox while the session is not
/// connected is sent, and shows how it was answered; one whose dialog no
/// longer waits when it would be sent fails.
#[test]
fn dialog_answers_go_through_the_outbox() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.inject(vec![
        Update::Window {
            frames: Vec::new(),
            from: 0,
        },
        Update::Synced,
        dialog_request("q", "confirm", json!({})),
        Update::State(ConnState::Reconnecting { offset: 1 }),
    ]);
    let d = deck.data();
    assert_eq!(d["actions"]["send_prompt"]["enabled"], true);
    deck.act(json!({"name": "answer_dialog", "host": "local", "id": "s1",
        "request_id": "q", "answer": {"confirmed": true}}))
        .unwrap();
    deck.wait_data("answered", |d| {
        dialog_item(d, "q")["response"] == "confirmed: true"
    });
    assert_eq!(
        writes_of(&fake, "extension_ui_response"),
        [json!({"type": "extension_ui_response", "id": "q", "confirmed": true})]
    );
    // Written answers leave at once: pi does not answer them.
    assert_eq!(outbox(&deck.data()), Vec::<Value>::new());

    // The dialog closes (its run settles) before the answer goes.
    deck.inject(vec![
        line(json!({"type": "agent_start"})),
        dialog_request("r", "confirm", json!({})),
    ]);
    fake.hold_sends(true);
    fake.script(&[SendHow::Unwritten]);
    deck.act(json!({"name": "answer_dialog", "host": "local", "id": "s1",
        "request_id": "r", "answer": {"confirmed": false}}))
        .unwrap();
    deck.wait_data("sending", |d| {
        outbox(d).first().is_some_and(|e| e["sending"] == true)
    });
    deck.inject(vec![line(json!({"type": "agent_settled"}))]);
    fake.hold_sends(false);
    let d = deck.wait_data("failed", |d| {
        outbox(d).first().is_some_and(|e| e["failed"] == true)
    });
    assert_eq!(
        outbox(&d)[0]["state_text"],
        "not sent: dialog r no longer waits"
    );
    assert_eq!(writes_of(&fake, "extension_ui_response").len(), 1);
}

/// Entries go on being sent when another session is opened; a written
/// prompt of a session whose connection went leaves (its response is not
/// seen).
#[test]
fn delivery_goes_on_in_other_sessions() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    fake.script(&[SendHow::Unwritten, SendHow::Unwritten, SendHow::Unwritten]);
    deck.act(json!({"name": "send_prompt", "text": "for s1"}))
        .unwrap();
    deck.open("local", "s2");
    deck.wait("the write", |f| prompt_texts(f) == ["for s1"]);
    assert_eq!(
        fake.keyed.lock().unwrap().calls[0].0,
        SessionRef::new("local", "s1")
    );
    // s1, connected in the background, waits for its response; once its
    // connection goes, the entry leaves.
    assert_eq!(deck.h.with(|e| e.outbox.entries.len()), 1);
    deck.wait_gone("local", "s1");
    assert!(deck.h.with(|e| e.outbox.entries.is_empty()));
}

// -- The store ----------------------------------------------------------------

/// An empty directory for a test's store (and no state file beside it).
fn scratch_store(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("babysit-app-store-{}-{name}", std::process::id()));
    clean(&dir);
    dir
}

/// An engine on `fake` keeping its store in `dir` and its state in a file
/// beside it, as the app's does. It does not wait for the list: what the
/// store kept shows at once.
fn with_store(fake: &Fake, dir: &std::path::Path) -> Deck {
    let h = Engine::spawn_with(
        SharedTransport::new(fake.clone()),
        super::Options {
            state: Some(StateFile::read_write(dir.with_extension("json"))),
            store: Some(dir.to_owned()),
            observe_only: false,
            ..Default::default()
        },
    );
    Deck {
        fake: fake.clone(),
        h,
    }
}

/// Stops `deck` as the app goes away: `flush` (the store is written), then
/// the engine stops; returns once its lock on the store is free.
fn stop(deck: Deck, dir: &std::path::Path) {
    deck.act(json!({"name": "flush"})).unwrap();
    drop(deck);
    wait_for("the store's lock", || {
        std::fs::File::open(dir.join("lock")).is_ok_and(|f| f.try_lock().is_ok())
    });
}

/// Removes a test's store and the state file beside it.
fn clean(dir: &std::path::Path) {
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_file(dir.with_extension("json"));
}

fn read_json(path: &std::path::Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn notice_text(d: &Value) -> String {
    d["deck"]["notices"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// The list the store kept shows at the next start before any host
/// answers, as old as it was kept (`$.deck.list_stale_text` from the stored
/// time), with the stored hosts; a deck session its row says runs opens
/// without a driver (nothing is written to it) and takes prompts. Each
/// host's list replaces its stored rows when it arrives, and the session
/// opens with its driver then.
#[test]
fn the_stored_list_shows_at_once_until_the_hosts_list() {
    let dir = scratch_store("list");
    let fake = Fake::new();
    let deck = with_store(&fake, &dir);
    let hosts = json!(fake.host_options());
    deck.wait_data("the list", |d| {
        d["deck"]["list_loaded"] == true && d["hosts"] == hosts
    });
    let n = deck.h.with(|e| e.list.sessions.len());
    assert!(n > 2);
    deck.open("local", "s1");
    stop(deck, &dir);
    // As if kept three minutes ago.
    let path = dir.join("list.json");
    let mut list = read_json(&path);
    let ago = super::now_secs() - 3 * 60;
    for l in list["lists"].as_object_mut().unwrap().values_mut() {
        l["seen_at"] = json!(ago);
    }
    std::fs::write(&path, list.to_string()).unwrap();

    // Started again offline: the stored list shows at once.
    fake.fail_lists.store(true, Ordering::SeqCst);
    let deck = with_store(&fake, &dir);
    let d = deck.data();
    assert_eq!(deck.h.with(|e| e.list.sessions.len()), n);
    assert_eq!(d["deck"]["list_stale_text"], "list updated 3 min ago");
    assert_eq!(d["hosts"], hosts);
    assert!(row(&d, "local", "s1")["running"] == true);
    // The session opened last, a deck session its stored row says runs,
    // opens at once: without a driver, and prompts queue.
    let attaches = fake.log(|l| l.attaches.len());
    deck.act(json!({"name": "restore_session"})).unwrap();
    let d = deck.data();
    assert_eq!(d["session"]["kind"], "agent");
    assert_eq!(d["actions"]["send_prompt"]["enabled"], true);
    assert_eq!(d["session"]["connected"], false);
    assert_eq!(d["session"]["stale_text"], "updated 3 min ago");
    assert!(deck.driver_session().is_none());
    deck.act(json!({"name": "send_prompt", "text": "on the train"}))
        .unwrap();
    // Every host failed: still the stored rows, still as old.
    let d = deck.wait_data("every host failed", |d| d["deck"]["list_loaded"] == true);
    assert_eq!(deck.h.with(|e| e.list.sessions.len()), n);
    assert_eq!(d["deck"]["list_stale_text"], "list updated 3 min ago");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(fake.log(|l| l.attaches.len()), attaches);
    assert!(fake.keyed_calls().is_empty(), "nothing sent");
    assert_eq!(outbox(&deck.data())[0]["queued"], true);

    // Online: the lists replace the stored rows (s2 ended meanwhile), the
    // session attaches and the prompt goes.
    fake.put_row(json!({"id": "s2", "host": "local",
        "state": "killed", "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["pi", "--mode", "rpc"]}));
    fake.fail_lists.store(false, Ordering::SeqCst);
    deck.wait_data("this run's list", |d| d["deck"]["list_stale_text"] == "");
    deck.wait("the ended row", |_| {
        deck.h.with(|e| {
            e.list
                .row(&SessionRef::new("local", "s2"))
                .is_some_and(|r| r.ended_status().is_some())
        })
    });
    deck.wait("the attach", |f| f.log(|l| l.attaches.len()) > attaches);
    assert_eq!(deck.driver_session(), Some(SessionRef::new("local", "s1")));
    deck.wait("the prompt", |f| prompt_texts(f) == ["on the train"]);
    clean(&dir);
}

/// Outbox entries survive a restart: one that was being sent (written,
/// its answer lost when the app stopped) is queued again, uncertain, and
/// sent with the same key, which babysit writes once; the next follows in
/// order. A stored row that says the session ended fails nothing and
/// opens it read-only: this run's row says it runs, and it is sent then.
#[test]
fn outbox_entries_survive_a_restart_and_are_written_once() {
    let dir = scratch_store("outbox");
    let fake = Fake::new();
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.open("local", "s1");
    fake.script(&[SendHow::Hang]);
    deck.act(json!({"name": "send_prompt", "text": "hello"}))
        .unwrap();
    deck.act(json!({"name": "send_prompt", "text": "second"}))
        .unwrap();
    let d = deck.wait_data("hello being sent", |d| {
        d["session"]["outbox"][0]["sending"] == true
    });
    let hello = d["session"]["outbox"][0]["key"]
        .as_str()
        .unwrap()
        .to_owned();
    deck.wait("the write", |f| prompt_texts(f) == ["hello"]);
    stop(deck, &dir);
    let saved = read_json(&dir.join("outbox.json"));
    assert_eq!(saved["entries"][0]["state"], "sending");
    assert_eq!(saved["entries"][1]["state"], "queued");
    // The stored row of s1 says it ended.
    let path = dir.join("list.json");
    let mut list = read_json(&path);
    for r in list["lists"]["local"]["rows"].as_array_mut().unwrap() {
        if r["id"] == "s1" {
            r["state"] = json!("killed");
            r["status"] = json!("killed");
        }
    }
    std::fs::write(&path, list.to_string()).unwrap();

    fake.fail_lists.store(true, Ordering::SeqCst);
    let deck = with_store(&fake, &dir);
    deck.act(json!({"name": "open_session", "host": "local", "id": "s1"}))
        .unwrap();
    let d = deck.data();
    // Read-only by its stored row, not told that it ended.
    assert_eq!(d["session"]["writable"], false);
    assert!(
        deck.h
            .with(|e| e.shown_conn().is_some_and(|o| !o.conn.control))
    );
    let items = outbox(&d);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["key"], hello.as_str());
    assert_eq!(items[0]["queued"], true);
    assert_eq!(items[1]["text"], "second");
    deck.wait_data("every host failed", |d| d["deck"]["list_loaded"] == true);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(outbox(&deck.data())[0]["queued"], true, "not failed");
    assert_eq!(fake.keyed_calls().len(), 1, "nothing sent before the list");

    fake.fail_lists.store(false, Ordering::SeqCst);
    deck.wait("both prompts", |f| prompt_texts(f) == ["hello", "second"]);
    let calls = fake.keyed_calls();
    assert_eq!(calls.iter().filter(|(k, _)| *k == hello).count(), 2);
    assert_eq!(calls.len(), 3);
    // This run's row says it runs: opened again with control.
    deck.wait_data("the deck session", |d| {
        d["actions"]["send_prompt"]["enabled"] == true
    });
    assert_eq!(deck.driver_session(), Some(SessionRef::new("local", "s1")));
    clean(&dir);
}

/// The dialogs the app answered and those a session was left with waiting
/// (with their timeouts) survive a restart.
#[test]
fn dialog_state_survives_a_restart() {
    let dir = scratch_store("dialogs");
    let fake = Fake::new();
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.open("local", "s1");
    deck.inject(vec![
        Update::Window {
            frames: Vec::new(),
            from: 0,
        },
        Update::Synced,
        scanned(vec![], &[], false),
        line(json!({"type": "agent_start"})),
        dialog_request("asked", "confirm", json!({})),
        dialog_request("timed", "confirm", json!({"timeout": 600_000})),
    ]);
    deck.act(json!({"name": "answer_dialog", "host": "local", "id": "s1",
        "request_id": "asked", "answer": {"confirmed": true}}))
        .unwrap();
    deck.wait_data("the answer", |d| {
        dialog_item(d, "asked")["response"] != Value::Null
            && dialog_item(d, "asked")["pending"] == false
    });
    deck.open("local", "s2");
    // Its connection went (after its idle time): its dialogs are kept.
    deck.wait_gone("local", "s1");
    let s1 = SessionRef::new("local", "s1");
    let waiting = {
        let s1 = s1.clone();
        deck.h.with(move |e| e.waiting[&s1].clone())
    };
    assert_eq!(waiting.len(), 1);
    assert!(waiting[0].expires_at.is_some());
    stop(deck, &dir);

    let deck = with_store(&fake, &dir);
    {
        let s1 = s1.clone();
        assert_eq!(deck.h.with(move |e| e.waiting[&s1].clone()), waiting);
    }
    let answered = deck
        .h
        .with(|e| e.answered.get_key_value("asked").map(|(_, r)| r.clone()));
    assert_eq!(
        answered,
        Some(json!({"type": "extension_ui_response", "id": "asked", "confirmed": true}))
    );
    let d = deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    assert_eq!(row(&d, "local", "s1")["needs_attention"], true);
    // Opened again, the scan finds the answered one: shown answered.
    deck.open("local", "s1");
    deck.inject(vec![
        Update::Window {
            frames: Vec::new(),
            from: 0,
        },
        Update::Synced,
        scanned(vec![earlier_dialog("asked", true)], &[], false),
    ]);
    let d = deck.data();
    assert_eq!(dialog_item(&d, "asked")["pending"], false);
    assert_eq!(dialog_item(&d, "timed")["pending"], true);
    clean(&dir);
}

/// A part of the store that cannot be read (cut off, not JSON) is left
/// out, and so are elements of one that cannot be; the rest is used, one
/// notice says so, and the next write replaces the file. An entry of
/// another process keeps its key.
#[test]
fn unreadable_parts_of_the_store_are_left_out() {
    let dir = scratch_store("corrupt");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("version"), "1\n").unwrap();
    std::fs::write(
        dir.join("list.json"),
        r#"{"hosts": ["ts://h1"], "lists": {"local": {"seen_at": 1, "rows": [{"id": "s1", "#,
    )
    .unwrap();
    let kept = json!({"key": "old-out-1", "host": "local", "id": "s1",
        "started_at": "2020-01-01T00:00:00Z", "request_id": null,
        "rpc": {"type": "prompt", "id": "old-out-1", "message": "kept",
            "streamingBehavior": "steer"},
        "text": "kept", "state": "queued", "error": null, "maybe": false,
        "uncertain": false, "cancel": false});
    std::fs::write(
        dir.join("outbox.json"),
        json!({"entries": [kept, {"key": "x"}, 3], "torn": []}).to_string(),
    )
    .unwrap();
    std::fs::write(dir.join("dialogs.json"), "{").unwrap();
    std::fs::write(dir.join("list.json.tmp"), "a write cut off").unwrap();

    let fake = Fake::new();
    fake.fail_lists.store(true, Ordering::SeqCst);
    let deck = with_store(&fake, &dir);
    let text = notice_text(&deck.data());
    assert!(text.contains("list.json is unreadable"), "{text}");
    assert!(text.contains("dialogs.json is unreadable"), "{text}");
    assert!(text.contains("2 outbox entries are unreadable"), "{text}");
    assert!(deck.h.with(|e| e.list.sessions.is_empty()));
    assert_eq!(deck.h.with(|e| e.outbox.entries.len()), 1);
    // Sent with its key once the host lists.
    fake.fail_lists.store(false, Ordering::SeqCst);
    deck.wait("the kept prompt", |f| prompt_texts(f) == ["kept"]);
    assert_eq!(fake.keyed_calls()[0].0, "old-out-1");
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    stop(deck, &dir);
    let list = read_json(&dir.join("list.json"));
    assert!(
        !list["lists"]["local"]["rows"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(read_json(&dir.join("dialogs.json"))["answered"].is_array());
    clean(&dir);
}

/// Entries of a host the app no longer follows (`babysit hosts` and the
/// fixed hosts do not name it) fail, saying so, instead of waiting for a
/// list that never comes; the host is no longer unconfirmed, and what was
/// kept of it (when it was last followed, a torn session) goes.
#[test]
fn entries_of_a_host_no_longer_followed_fail() {
    let dir = scratch_store("untracked");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("version"), "1\n").unwrap();
    std::fs::write(
        dir.join("list.json"),
        json!({"hosts": ["ts://gone"], "lists": {"ts://gone": {"seen_at": 1, "rows": []}}})
            .to_string(),
    )
    .unwrap();
    let kept = json!({"key": "old-out-1", "host": "ts://gone", "id": "x1",
        "started_at": "2020-01-01T00:00:00Z", "request_id": null,
        "rpc": {"type": "prompt", "id": "old-out-1", "message": "kept",
            "streamingBehavior": "steer"},
        "text": "kept", "state": "queued", "error": null, "maybe": false,
        "uncertain": false, "cancel": false});
    std::fs::write(
        dir.join("outbox.json"),
        json!({"entries": [kept], "torn": [{"host": "ts://gone", "id": "x1"}]}).to_string(),
    )
    .unwrap();
    let fake = Fake::new();
    let deck = with_store(&fake, &dir);
    assert!(deck.h.with(|e| e.list.unconfirmed.contains("ts://gone")));
    wait_for("the entry failed", || {
        deck.h.with(|e| {
            matches!(
                &e.outbox.entries[0].state,
                super::outbox::EntryState::Failed { error, .. }
                    if error == "not sent: gone is no longer among the hosts"
            )
        })
    });
    deck.h.with(|e| {
        assert!(!e.list.unconfirmed.contains("ts://gone"));
        assert!(!e.list.host_seen.contains_key("ts://gone"));
        assert!(e.outbox.saved()["torn"].as_array().unwrap().is_empty());
    });
    assert!(fake.keyed_calls().is_empty(), "never sent");
    drop(deck);
    clean(&dir);
}

/// A store of another format is emptied, with a notice, and written anew;
/// its outbox (prompts nowhere else) is kept beside it, named for its
/// format.
#[test]
fn a_store_of_another_version_is_dropped() {
    let dir = scratch_store("version");
    std::fs::create_dir_all(dir.join("sessions")).unwrap();
    std::fs::write(dir.join("sessions").join("x"), "old").unwrap();
    std::fs::write(dir.join("version"), "0\n").unwrap();
    std::fs::write(
        dir.join("outbox.json"),
        json!({"entries": [{"key": "k", "host": "local", "id": "s1",
            "rpc": {"type": "prompt"}, "text": "t", "state": "queued"}]})
        .to_string(),
    )
    .unwrap();
    let fake = Fake::new();
    let deck = with_store(&fake, &dir);
    let text = notice_text(&deck.data());
    assert!(
        text.contains("another version of the app: dropped"),
        "{text}"
    );
    assert!(
        text.contains("its unsent messages are kept in outbox.json.v0.bad"),
        "{text}"
    );
    assert!(deck.h.with(|e| e.outbox.entries.is_empty()));
    assert!(!dir.join("sessions").exists());
    stop(deck, &dir);
    assert_eq!(std::fs::read_to_string(dir.join("version")).unwrap(), "1\n");
    assert_eq!(read_json(&dir.join("outbox.json"))["entries"], json!([]));
    let kept = read_json(&dir.join("outbox.json.v0.bad"));
    assert_eq!(kept["entries"][0]["text"], "t");

    // Again (a store without a version file, of an unknown format): kept
    // beside the first.
    std::fs::remove_file(dir.join("version")).unwrap();
    std::fs::write(dir.join("outbox.json"), r#"{"entries": ["second"]}"#).unwrap();
    let deck = with_store(&fake, &dir);
    let text = notice_text(&deck.data());
    assert!(text.contains("outbox.json.vunknown.bad"), "{text}");
    stop(deck, &dir);
    assert_eq!(
        read_json(&dir.join("outbox.json.v0.bad"))["entries"][0]["text"],
        "t"
    );
    assert_eq!(
        read_json(&dir.join("outbox.json.vunknown.bad"))["entries"][0],
        "second"
    );
    clean(&dir);
}

/// An engine that only observes (`ui render --live`) neither reads nor
/// writes the store, even when given one; `flush` writes nothing.
#[test]
fn an_observing_engine_keeps_no_store() {
    let dir = scratch_store("observe");
    let fake = Fake::new();
    let h = Engine::spawn_with(
        SharedTransport::new(fake.clone()),
        super::Options {
            state: None,
            store: Some(dir.clone()),
            observe_only: true,
            ..Default::default()
        },
    );
    let deck = Deck {
        fake: fake.clone(),
        h,
    };
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.act(json!({"name": "flush"})).unwrap();
    drop(deck);
    std::thread::sleep(Duration::from_millis(100));
    assert!(!dir.exists());
}

/// A write that fails tells once; the engine goes on in memory.
#[test]
fn a_failing_store_tells_once_and_goes_on() {
    let dir = scratch_store("failing");
    // Where the outbox's file is written first: cannot be a file.
    std::fs::create_dir_all(dir.join("outbox.json.tmp")).unwrap();
    std::fs::write(dir.join("version"), "1\n").unwrap();
    let fake = Fake::new();
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    let e = deck.act(json!({"name": "flush"})).unwrap_err();
    assert!(e.contains("cannot write"), "{e}");
    let text = notice_text(&deck.data());
    assert!(
        text.contains("the app goes on without keeping its data"),
        "{text}"
    );
    deck.h.with(|e| e.notices.clear());
    deck.open("local", "s1");
    deck.act(json!({"name": "send_prompt", "text": "still sent"}))
        .unwrap();
    deck.wait("the prompt", |f| prompt_texts(f) == ["still sent"]);
    assert!(deck.act(json!({"name": "flush"})).is_err());
    assert_eq!(deck.data()["deck"]["notices"][0], Value::Null, "told once");
    drop(deck);
    clean(&dir);
}

/// One engine at a time uses a store: another one keeps nothing.
#[test]
fn a_store_in_use_is_not_shared() {
    let dir = scratch_store("locked");
    let fake = Fake::new();
    let first = with_store(&fake, &dir);
    first.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    let second = with_store(&fake, &dir);
    let text = notice_text(&second.data());
    assert!(text.contains("in use by another babysit-app"), "{text}");
    assert!(second.h.with(|e| e.store_dir().is_none()));
    drop(second);
    stop(first, &dir);
    clean(&dir);
}

/// A session opened from a stored row that this run's list of its host
/// does not have is opened again read-only: nothing says it runs.
#[test]
fn a_stored_session_the_list_no_longer_has_is_only_read() {
    let dir = scratch_store("unlisted");
    let fake = Fake::new();
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    stop(deck, &dir);
    let path = dir.join("list.json");
    let mut list = read_json(&path);
    list["lists"]["local"]["rows"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "s9", "state": "running",
            "started_at": "2020-01-01T00:00:00Z", "cmd": ["pi", "--mode", "rpc"]}));
    std::fs::write(&path, list.to_string()).unwrap();

    fake.fail_lists.store(true, Ordering::SeqCst);
    let deck = with_store(&fake, &dir);
    deck.act(json!({"name": "open_session", "host": "local", "id": "s9"}))
        .unwrap();
    assert_eq!(deck.data()["actions"]["send_prompt"]["enabled"], true);
    fake.fail_lists.store(false, Ordering::SeqCst);
    let s9 = SessionRef::new("local", "s9");
    deck.wait("the read-only driver", |f| {
        f.log(|l| l.logs.iter().any(|(s, _)| *s == s9))
    });
    let d = deck.data();
    assert_eq!(d["actions"]["send_prompt"]["enabled"], false);
    assert!(deck.h.with(|e| {
        e.shown_conn()
            .is_some_and(|o| !o.conn.control && !o.unconfirmed)
    }));
    assert!(!fake.log(|l| l.attaches.contains(&s9)));
    drop(deck);
    clean(&dir);
}

// -- Mirrors --------------------------------------------------------------------

/// The mirror file of `host/id` in the store `dir`.
fn mirror_file(dir: &std::path::Path, host: &str, id: &str) -> std::path::PathBuf {
    dir.join(super::mirror::DIR)
        .join(super::mirror::file_name(&SessionRef::new(host, id)))
}

/// The sessions `mirrors.json` names.
fn mirrored(dir: &std::path::Path) -> Vec<String> {
    read_json(&dir.join(super::mirror::INDEX_FILE))["mirrors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            format!(
                "{}/{}",
                m["host"].as_str().unwrap(),
                m["id"].as_str().unwrap()
            )
        })
        .collect()
}

/// A message's JSONL line, as pi writes it.
fn message_line(role: &str, text: &str) -> Vec<u8> {
    let mut l = json!({"type": "message_end", "message": {"role": role,
        "content": [{"type": "text", "text": text}], "timestamp": 1}})
    .to_string()
    .into_bytes();
    l.push(b'\n');
    l
}

/// Output that only fills `n` bytes (what came before an offset).
fn filler(n: usize) -> Vec<u8> {
    let mut out = vec![b' '; n.saturating_sub(1)];
    out.push(b'\n');
    out
}

/// How many items of `d`'s transcript show `text`.
fn items_with(d: &Value, text: &str) -> usize {
    d["current"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i.to_string().contains(text))
        .count()
}

/// What a deck transcript is built from: its window (a message, from
/// offset 0), a state answered after it, the dialogs found before it (one
/// kept), a run with a dialog (with a timeout) and a message, up to offset
/// 500.
fn deck_sources() -> Vec<Update> {
    let hello = json!({"type": "message_end", "message": {"role": "user",
        "content": "hello", "timestamp": 1}})
    .to_string()
    .into_bytes();
    let end = hello.len() as u64 + 1;
    vec![
        Update::Window {
            frames: vec![crate::framing::Frame {
                bytes: hello,
                start: 0,
                end,
                marker: false,
            }],
            from: 0,
        },
        line(
            json!({"type": "response", "id": "x-1", "command": "get_state", "success": true,
            "data": {"isStreaming": false, "thinkingLevel": "high",
                "model": {"id": "m1", "provider": "p"}}}),
        ),
        Update::Synced,
        scanned(vec![earlier_dialog("before", false)], &[], false),
        line(json!({"type": "agent_start"})),
        dialog_request("asked", "confirm", json!({"timeout": 600_000})),
        line(
            json!({"type": "message_end", "message": {"role": "assistant",
            "content": [{"type": "text", "text": "first answer"}], "timestamp": 2}}),
        ),
        Update::Offset(500),
    ]
}

/// A deck transcript's mirror shows it after a restart at once, as it was
/// (`$.current` the same), with how old it is, and the driver resumes
/// exactly where it ends: from its offset, without a window; the lines
/// after it show once.
#[test]
fn a_deck_mirror_shows_its_transcript_after_a_restart_and_resumes_at_its_offset() {
    let dir = scratch_store("mirror-deck");
    let fake = Fake::new();
    let s1 = SessionRef::new("local", "s1");
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.open("local", "s1");
    deck.inject(deck_sources());
    let live = deck.data();
    assert_eq!(items_with(&live, "first answer"), 1);
    assert_eq!(dialog_item(&live, "asked")["pending"], true);
    stop(deck, &dir);
    assert_eq!(mirrored(&dir), ["local/s1"]);

    // The output is as long as the offset: nothing new yet.
    fake.set_output(&s1, filler(500));
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    let attaches = fake.log(|l| l.attaches.len());
    let logs = fake.log(|l| l.logs.len());
    deck.act(json!({"name": "open_session", "host": "local", "id": "s1"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["current"], live["current"]);
    assert_eq!(d["session"]["reconnecting"], true);
    assert_eq!(d["session"]["stale_text"], "", "under a minute old");
    deck.wait("the attach", |f| f.log(|l| l.attaches.len()) > attaches);
    assert_eq!(fake.log(|l| *l.attach_since.last().unwrap()), 500);
    deck.wait("the resume commands", |f| {
        writes_of(f, "get_session_stats").len() > 1
    });
    assert!(writes_of(&fake, "get_messages").is_empty());
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(fake.log(|l| l.logs.len()), logs, "no window");
    assert_eq!(deck.data()["current"], live["current"]);
    stop(deck, &dir);

    // Again, with a message after the offset: it shows once.
    let mut out = filler(500);
    out.extend(message_line("assistant", "after the offset"));
    fake.set_output(&s1, out);
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.act(json!({"name": "open_session", "host": "local", "id": "s1"}))
        .unwrap();
    let d = deck.wait_data("the line after the offset", |d| {
        items_with(d, "after the offset") > 0
    });
    assert_eq!(items_with(&d, "after the offset"), 1);
    assert_eq!(items_with(&d, "first answer"), 1);
    let n = live["current"]["items"].as_array().unwrap().len();
    // Only the message is new.
    assert_eq!(d["current"]["items"].as_array().unwrap().len(), n + 1);
    drop(deck);
    clean(&dir);
}

/// A deck transcript's mirror records only the lines its history keeps:
/// not the records a transcript omits (`turn_end`, `agent_end`, the
/// `toolResult` messages: they repeat what it shows), but every other
/// (`turn_start`). After a restart it shows the same transcript.
#[test]
fn a_deck_mirror_records_only_what_its_history_keeps() {
    let dir = scratch_store("mirror-kept");
    let fake = Fake::new();
    let s1 = SessionRef::new("local", "s1");
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.open("local", "s1");
    let mut sources = deck_sources();
    let offset = sources.pop().unwrap();
    let tool_result = json!({"role": "toolResult", "toolCallId": "c1", "toolName": "job",
        "content": [{"type": "text", "text": "tool output"}], "isError": false,
        "timestamp": 3});
    sources.extend([
        line(json!({"type": "turn_start"})),
        message(json!({"role": "assistant", "timestamp": 2,
            "content": [{"type": "toolCall", "id": "c1", "name": "job",
                "arguments": {"command": "a"}}]})),
        line(
            json!({"type": "tool_execution_start", "toolCallId": "c1", "toolName": "job",
            "args": {"command": "a"}}),
        ),
        line(
            json!({"type": "tool_execution_end", "toolCallId": "c1", "toolName": "job",
            "result": {"content": [{"type": "text", "text": "tool output"}]},
            "isError": false}),
        ),
        line(json!({"type": "message_start", "message": tool_result})),
        line(json!({"type": "message_end", "message": tool_result})),
        line(json!({"type": "turn_end"})),
        line(json!({"type": "agent_end"})),
        offset,
    ]);
    deck.inject(sources);
    let live = deck.data();
    assert_eq!(items_with(&live, "tool output"), 1);
    stop(deck, &dir);
    let file = std::fs::read(mirror_file(&dir, "local", "s1")).unwrap();
    let has = |s: &str| file.windows(s.len()).any(|w| w == s.as_bytes());
    assert!(has("first answer") && has("tool_execution_end") && has("turn_start"));
    for s in ["turn_end", "agent_end", "toolResult"] {
        assert!(!has(s), "{s} recorded");
    }

    fake.set_output(&s1, filler(500));
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.act(json!({"name": "open_session", "host": "local", "id": "s1"}))
        .unwrap();
    assert_eq!(deck.data()["current"], live["current"]);
    drop(deck);
    clean(&dir);
}

/// A read-only transcript's mirror shows it after a restart as it was,
/// and its replay reads on from the end of its last line: the lines after
/// it show once.
#[test]
fn a_replay_mirror_shows_its_transcript_and_reads_on_from_its_end() {
    let dir = scratch_store("mirror-replay");
    let fake = Fake::new();
    fake.put_row(json!({"id": "r1", "host": "local", "parent": "lead",
        "state": "running", "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["sh", "-c", "exec pi --mode rpc"]}));
    let r1 = SessionRef::new("local", "r1");
    let mut out = message_line("user", "question one");
    out.extend(message_line("assistant", "answer one"));
    fake.set_output(&r1, out.clone());
    let end = out.len() as u64;
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.act(json!({"name": "open_session", "host": "local", "id": "r1"}))
        .unwrap();
    let live = deck.wait_data("the replay", |d| items_with(d, "answer one") == 1);
    assert_eq!(live["session"]["kind"], "subagent");
    stop(deck, &dir);

    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    let logs = fake.log(|l| l.logs.len());
    deck.act(json!({"name": "open_session", "host": "local", "id": "r1"}))
        .unwrap();
    assert_eq!(deck.data()["current"], live["current"]);
    deck.wait("the log", |f| f.log(|l| l.logs.len()) > logs);
    // From a byte before it: the end of its last line.
    assert_eq!(
        fake.log(|l| l.logs.last().unwrap().clone()),
        (r1.clone(), end - 1)
    );
    deck.wait_data("live", |d| d["session"]["live"] == true);
    assert_eq!(deck.data()["current"], live["current"]);
    stop(deck, &dir);

    let mut more = out.clone();
    more.extend(message_line("user", "question two"));
    fake.set_output(&r1, more);
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.act(json!({"name": "open_session", "host": "local", "id": "r1"}))
        .unwrap();
    let d = deck.wait_data("the new line", |d| items_with(d, "question two") > 0);
    assert_eq!(items_with(&d, "question two"), 1);
    assert_eq!(items_with(&d, "question one"), 1);
    assert_eq!(items_with(&d, "answer one"), 1);
    drop(deck);
    clean(&dir);
}

/// The start (`started_at`) that `host/id`'s replay mirror in the store
/// `dir` was recorded for.
fn mirror_started_at(dir: &std::path::Path, host: &str, id: &str) -> Option<String> {
    let file = std::fs::read(mirror_file(dir, host, id)).unwrap();
    let session = SessionRef::new(host, id);
    super::mirror::read(
        &file,
        &session,
        super::mirror::Kind::Replay,
        crate::agent::AgentId::Pi,
    )
    .expect("a replay mirror")
    .started_at
}

/// A read-only session that ended, restored at launch from its stored
/// row, keeps its row and its mirror at every launch: its host's ended
/// rows are wanted before the host's first snapshot (which reports only
/// the sessions that have not finished), so its stored row stays until
/// they arrive, and it is not opened again without its row (which would
/// lose its start, and its mirror with it).
#[test]
fn an_ended_session_restored_at_launch_keeps_its_row_and_mirror() {
    let dir = scratch_store("mirror-restored-ended");
    let fake = Fake::new();
    fake.put_row(json!({"id": "r1", "host": "local", "parent": "lead",
        "state": "exited", "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["sh", "-c", "exec pi --mode rpc"]}));
    let r1 = SessionRef::new("local", "r1");
    let mut out = message_line("user", "question one");
    out.extend(message_line("assistant", "answer one"));
    fake.set_output(&r1, out);
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.act(json!({"name": "open_session", "host": "local", "id": "r1"}))
        .unwrap();
    let live = deck.wait_data("the replay", |d| items_with(d, "answer one") == 1);
    assert_eq!(live["session"]["kind"], "subagent");
    stop(deck, &dir);
    let start = Some("2020-01-01T00:00:00Z".to_owned());
    assert_eq!(mirror_started_at(&dir, "local", "r1"), start);

    // Streams that report only the sessions that have not finished.
    fake.events_live.store(true, Ordering::SeqCst);
    for launch in 0..2 {
        fake.hold_events.store(true, Ordering::SeqCst);
        fake.hold_lists.store(true, Ordering::SeqCst);
        let deck = with_store(&fake, &dir);
        deck.act(json!({"name": "restore_session"})).unwrap();
        assert_eq!(deck.data()["session"]["id"], "r1", "launch {launch}");
        fake.release_events();
        wait_for("local's snapshot", || {
            deck.h.with(|e| !e.list.unconfirmed.contains("local"))
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            deck.h.with({
                let r1 = r1.clone();
                move |e| e.list.row(&r1).is_some()
            }),
            "the stored row stays until the ended rows arrive"
        );
        fake.hold_lists.store(false, Ordering::SeqCst);
        wait_for("local's ended rows", || {
            deck.h.with(|e| e.list.ended_hosts.contains("local"))
        });
        std::thread::sleep(Duration::from_millis(50));
        let d = deck.data();
        assert_eq!(d["session"]["id"], "r1");
        assert_eq!(items_with(&d, "answer one"), 1);
        assert!(deck.h.with({
            let r1 = r1.clone();
            move |e| e.list.live_row(&r1).is_some()
        }));
        assert!(
            deck.h
                .with(|e| e.shown_conn().is_some_and(|o| !o.unconfirmed))
        );
        stop(deck, &dir);
        assert_eq!(
            mirror_started_at(&dir, "local", "r1"),
            start,
            "launch {launch}"
        );
    }
    clean(&dir);
}

/// One restored from a stored row that its host's ended rows do not have
/// either (it ended before their window) is found as any session the rows
/// do not have: in its host's full list. It keeps its row and its mirror.
#[test]
fn an_older_session_restored_at_launch_is_looked_up_and_keeps_its_mirror() {
    let dir = scratch_store("mirror-restored-old");
    let fake = Fake::new();
    let row = json!({"id": "r1", "host": "local", "parent": "lead",
        "state": "exited", "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["sh", "-c", "exec pi --mode rpc"]});
    fake.put_row(row.clone());
    let r1 = SessionRef::new("local", "r1");
    let mut out = message_line("user", "question one");
    out.extend(message_line("assistant", "answer one"));
    fake.set_output(&r1, out);
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.act(json!({"name": "open_session", "host": "local", "id": "r1"}))
        .unwrap();
    deck.wait_data("the replay", |d| items_with(d, "answer one") == 1);
    stop(deck, &dir);
    let start = Some("2020-01-01T00:00:00Z".to_owned());
    assert_eq!(mirror_started_at(&dir, "local", "r1"), start);

    // Only the host's full list has it now.
    fake.rows.lock().unwrap().retain(|r| r.id != "r1");
    fake.old_rows
        .lock()
        .unwrap()
        .push(SessionInfo::from_value(row).unwrap());
    fake.events_live.store(true, Ordering::SeqCst);
    fake.hold_events.store(true, Ordering::SeqCst);
    let deck = with_store(&fake, &dir);
    deck.act(json!({"name": "restore_session"})).unwrap();
    assert_eq!(deck.data()["session"]["id"], "r1");
    fake.release_events();
    wait_for("its row from the full list", || {
        deck.h.with(|e| !e.list.looked_up.is_empty())
    });
    std::thread::sleep(Duration::from_millis(50));
    let d = deck.data();
    assert_eq!(d["session"]["id"], "r1");
    assert_eq!(items_with(&d, "answer one"), 1);
    assert!(fake.log(|l| l.full_lists) >= 1);
    assert!(
        deck.h
            .with(|e| e.shown_conn().is_some_and(|o| !o.unconfirmed))
    );
    stop(deck, &dir);
    assert_eq!(mirror_started_at(&dir, "local", "r1"), start);
    clean(&dir);
}

/// Started while the filter shows ended sessions, the list wants every
/// host's ended rows before any stream starts: the stored ended rows stay
/// shown when the hosts' first snapshots leave them out, until their ended
/// rows arrive.
#[test]
fn stored_ended_rows_stay_shown_at_launch_until_the_ended_rows_arrive() {
    let dir = scratch_store("ended-at-launch");
    let fake = Fake::new();
    fake.put_row(json!({"id": "r1", "host": "local", "parent": "lead",
        "state": "exited", "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["sh", "-c", "exec pi --mode rpc"]}));
    fake.events_live.store(true, Ordering::SeqCst);
    let deck = with_store(&fake, &dir);
    deck.show_all();
    deck.wait_data("the ended row", |d| {
        sessions(d).iter().any(|r| r["id"] == "r1")
    });
    stop(deck, &dir);

    fake.hold_events.store(true, Ordering::SeqCst);
    fake.hold_lists.store(true, Ordering::SeqCst);
    let deck = with_store(&fake, &dir);
    assert!(sessions(&deck.data()).iter().any(|r| r["id"] == "r1"));
    fake.release_events();
    wait_for("every host's snapshot", || {
        deck.h
            .with(|e| e.list.unconfirmed.is_empty() && e.list.list_loaded)
    });
    std::thread::sleep(Duration::from_millis(50));
    let d = deck.data();
    assert!(sessions(&d).iter().any(|r| r["id"] == "r1"), "still shown");
    assert_eq!(d["deck"]["ended_loading"], true);
    fake.hold_lists.store(false, Ordering::SeqCst);
    let d = deck.wait_data("the ended rows", |d| d["deck"]["ended_loading"] == false);
    assert!(sessions(&d).iter().any(|r| r["id"] == "r1"));
    drop(deck);
    clean(&dir);
}

/// Entries kept from an earlier run for a session its host's first
/// snapshot leaves out (it ended before the stream started) wait for the
/// host's ended rows: nothing is sent before they arrive, and then they
/// fail as its row says, unsent.
#[test]
fn outbox_entries_of_a_session_missing_from_the_stream_wait_for_the_ended_rows() {
    let dir = scratch_store("outbox-ended");
    let fake = Fake::new();
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.open("local", "s1");
    fake.script(&[SendHow::Hang]);
    deck.act(json!({"name": "send_prompt", "text": "hello"}))
        .unwrap();
    deck.act(json!({"name": "send_prompt", "text": "second"}))
        .unwrap();
    deck.wait("the write", |f| prompt_texts(f) == ["hello"]);
    // Another session opens: s1's entries are not the open session's.
    deck.open("local", "s2");
    stop(deck, &dir);

    // s1 ended meanwhile; streams report only the sessions that have not
    // finished, and its host's ended rows are slow.
    fake.put_row(json!({"id": "s1", "host": "local",
        "state": "exited", "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["pi", "--mode", "rpc"]}));
    fake.events_live.store(true, Ordering::SeqCst);
    fake.hold_lists.store(true, Ordering::SeqCst);
    let deck = with_store(&fake, &dir);
    let s1 = SessionRef::new("local", "s1");
    wait_for("local's snapshot", || {
        deck.h.with(|e| !e.list.unconfirmed.contains("local"))
    });
    std::thread::sleep(Duration::from_millis(100));
    assert!(deck.h.with({
        let s1 = s1.clone();
        move |e| !e.list.is_listed(&s1)
    }));
    assert_eq!(
        fake.keyed_calls().len(),
        1,
        "nothing sent before the ended rows"
    );
    fake.hold_lists.store(false, Ordering::SeqCst);
    wait_for("the entries failed", || {
        let s1 = s1.clone();
        deck.h.with(move |e| {
            let entries: Vec<_> = e
                .outbox
                .entries
                .iter()
                .filter(|x| x.session == s1)
                .collect();
            !entries.is_empty()
                && entries
                    .iter()
                    .all(|x| matches!(x.state, super::outbox::EntryState::Failed { .. }))
        })
    });
    assert_eq!(fake.keyed_calls().len(), 1, "never sent");
    drop(deck);
    clean(&dir);
}

/// `reconnect` keeps the ended rows of the hosts whose lists arrived (a
/// new stream reports only the sessions that have not finished): the open
/// session's row, and its title, stay.
#[test]
fn reconnect_keeps_the_ended_rows() {
    let fake = Fake::new();
    fake.put_row(json!({"id": "r1", "host": "local", "parent": "lead",
        "state": "exited", "started_at": "2020-01-01T00:00:00Z",
        "title": "an old task", "cmd": ["sh", "-c", "exec pi --mode rpc"]}));
    fake.events_live.store(true, Ordering::SeqCst);
    let deck = Deck::new(&fake);
    let r1 = SessionRef::new("local", "r1");
    deck.act(json!({"name": "open_session", "host": "local", "id": "r1"}))
        .unwrap();
    let d = deck.wait_data("r1", |d| d["session"]["id"] == "r1");
    assert_eq!(d["session"]["title"], "an old task");
    fake.hold_lists.store(true, Ordering::SeqCst);
    let streams = fake.log(|l| l.events.iter().filter(|h| *h == "local").count());
    deck.act(json!({"name": "reconnect"})).unwrap();
    deck.wait("local's new stream", |f| {
        f.log(|l| l.events.iter().filter(|h| *h == "local").count()) > streams
    });
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        deck.h.with(move |e| e.list.row(&r1).is_some()),
        "the row stays"
    );
    let d = deck.data();
    assert_eq!(d["session"]["id"], "r1");
    assert_eq!(d["session"]["title"], "an old task");
    fake.hold_lists.store(false, Ordering::SeqCst);
}

/// `reconnect` (on iOS, whenever the app comes back to the foreground)
/// keeps every row shown, of every host, until the host's new stream
/// reports: a host that cannot be reached meanwhile keeps its rows, as
/// after a restart. Each host's new stream asks for what changed since its
/// list was last followed (not only for the sessions that have not
/// finished), so sessions that ended meanwhile come as ended.
#[test]
fn reconnect_keeps_every_row_until_the_hosts_report_again() {
    let fake = Fake::new();
    fake.put_row(json!({"id": "x1", "host": "ts://h1", "parent": "lead",
        "state": "running", "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["sh", "-c", "exec pi --mode rpc"]}));
    fake.events_live.store(true, Ordering::SeqCst);
    let deck = Deck::new(&fake);
    let ids = |d: &Value| -> std::collections::BTreeSet<String> {
        sessions(d)
            .iter()
            .map(|r| {
                format!(
                    "{}/{}",
                    r["host"].as_str().unwrap(),
                    r["id"].as_str().unwrap()
                )
            })
            .collect()
    };
    let d = deck.wait_data("h1's row", |d| ids(d).contains("ts://h1/x1"));
    let shown = ids(&d);
    assert!(shown.contains("local/s1"));
    // Followed for a moment.
    std::thread::sleep(Duration::from_millis(1100));
    let first: Vec<_> = fake.log(|l| l.event_scopes.clone());
    assert!(
        first
            .iter()
            .all(|s| s.recent == Some(Duration::from_secs(1)))
    );
    let streams = first.len();

    fake.fail_events.lock().unwrap().push("ts://h1".to_owned());
    deck.act(json!({"name": "reconnect"})).unwrap();
    deck.wait("local's new stream", |f| {
        f.log(|l| l.events[streams..].iter().any(|h| h == "local"))
    });
    // The others reported again, h1 failed.
    deck.wait_data("h1's failure", |d| {
        d["deck"]["list_error"]
            .as_str()
            .is_some_and(|e| e.contains("event stream ended"))
    });
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(ids(&deck.data()), shown, "every row stays");
    let again: Vec<_> = fake.log(|l| l.event_scopes[streams..].to_vec());
    assert!(!again.is_empty());
    for scope in &again {
        assert!(scope.recent.unwrap() > Duration::from_secs(1), "{scope:?}");
        assert!(!scope.has_ended(), "{scope:?}");
    }
    fake.fail_events.lock().unwrap().clear();
    deck.wait_data("h1 again", |d| d["deck"]["list_error"].is_null());
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(ids(&deck.data()), shown);
}

/// Online Only leaves out the section of a host whose list failed, with
/// its rows (in the counts and for `open_adjacent_session` too), and shows
/// it again once its list is read again.
#[test]
fn online_only_leaves_out_failed_hosts() {
    let fake = Fake::new();
    fake.put_row(json!({"id": "x1", "host": "ts://h1", "parent": "lead",
        "state": "running", "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["sh", "-c", "exec pi --mode rpc"]}));
    fake.events_live.store(true, Ordering::SeqCst);
    let deck = Deck::new(&fake);
    let host_item = |d: &Value, host: &str| {
        d["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["kind"] == "host" && i["host"] == host)
            .cloned()
    };
    let has_h1_row = |d: &Value| row_refs(d).iter().any(|r| r.host == "ts://h1");
    deck.wait_data("h1's row", has_h1_row);
    deck.act(json!({"name": "toggle_filter", "field": "online_only"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["filter"]["online_only"], true);
    assert_eq!(d["filter"]["is_default"], false);
    assert!(has_h1_row(&d), "a followed host shows");
    let shown_before = d["filter"]["shown"].as_u64().unwrap();

    fake.fail_events.lock().unwrap().push("ts://h1".to_owned());
    deck.act(json!({"name": "reconnect"})).unwrap();
    let d = deck.wait_data("h1 left out", |d| host_item(d, "ts://h1").is_none());
    assert!(!has_h1_row(&d));
    assert!(host_item(&d, "local").is_some(), "other hosts stay");
    assert_eq!(d["filter"]["shown"].as_u64().unwrap(), shown_before - 1);
    assert!(walk(&deck, "next").iter().all(|r| r.host != "ts://h1"));

    // Off, the failed host shows, offline.
    deck.act(json!({"name": "toggle_filter", "field": "online_only"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(host_item(&d, "ts://h1").unwrap()["offline"], true);
    assert!(has_h1_row(&d));
    deck.act(json!({"name": "toggle_filter", "field": "online_only"}))
        .unwrap();

    fake.fail_events.lock().unwrap().clear();
    deck.wait_data("h1 back", |d| {
        host_item(d, "ts://h1").is_some() && has_h1_row(d)
    });
}

/// Active Only leaves out the section of a host without a running session
/// of a kind shown, with its ended rows (in the counts and for
/// `open_adjacent_session` too), and leaves it out once its last session
/// ends.
#[test]
fn active_only_leaves_out_idle_hosts() {
    let fake = Fake::new();
    fake.put_row(json!({"id": "x1", "host": "ts://h1", "parent": "lead",
        "state": "running", "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["sh", "-c", "exec pi --mode rpc"]}));
    fake.put_row(json!({"id": "y1", "host": "ts://h2", "parent": "lead",
        "state": "exited", "exit_code": 0, "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["sh", "-c", "exec pi --mode rpc"]}));
    fake.events_live.store(true, Ordering::SeqCst);
    let deck = Deck::new(&fake);
    deck.show_all();
    let host_item = |d: &Value, host: &str| {
        d["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["kind"] == "host" && i["host"] == host)
            .cloned()
    };
    let has_row = |d: &Value, host: &str| row_refs(d).iter().any(|r| r.host == host);
    let d = deck.wait_data("h1's and h2's rows", |d| {
        has_row(d, "ts://h1") && has_row(d, "ts://h2")
    });
    let shown_before = d["filter"]["shown"].as_u64().unwrap();

    deck.act(json!({"name": "toggle_filter", "field": "active_only"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["filter"]["active_only"], true);
    assert_eq!(d["filter"]["is_default"], false);
    assert!(
        host_item(&d, "ts://h2").is_none(),
        "an idle host is left out"
    );
    assert!(!has_row(&d, "ts://h2"), "with its ended rows");
    assert!(host_item(&d, "ts://h1").is_some() && has_row(&d, "ts://h1"));
    assert!(host_item(&d, "local").is_some(), "local runs s1 and s2");
    // Every row shown is on a host that runs one of them (the recorded
    // list's idle hosts are left out too).
    let rows = sessions(&d);
    for r in &rows {
        assert!(
            rows.iter()
                .any(|o| o["host"] == r["host"] && o["running"] == true),
            "{r}"
        );
    }
    assert!(d["filter"]["shown"].as_u64().unwrap() < shown_before);
    assert!(walk(&deck, "next").iter().all(|r| r.host != "ts://h2"));

    // Its last session ended, h1 is left out too.
    fake.put_row(json!({"id": "x1", "host": "ts://h1", "parent": "lead",
        "state": "exited", "exit_code": 0, "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["sh", "-c", "exec pi --mode rpc"]}));
    deck.act(json!({"name": "reconnect"})).unwrap();
    deck.wait_data("h1 left out", |d| {
        host_item(d, "ts://h1").is_none() && !has_row(d, "ts://h1")
    });

    // Off, every host shows again.
    deck.act(json!({"name": "toggle_filter", "field": "active_only"}))
        .unwrap();
    let d = deck.data();
    assert!(host_item(&d, "ts://h1").is_some() && host_item(&d, "ts://h2").is_some());
}

/// Hide While Offline: a hidden host shows only while its list is
/// followed; otherwise its section and rows (in the counts and for
/// `open_adjacent_session` too), its filter menu entry and its New Session
/// entry are left out. It stays hidden when it comes back, through Reset
/// Filter and a restart, until `show_host`. `local` cannot be hidden.
#[test]
fn hidden_hosts_show_only_while_followed() {
    let path = scratch_state("hidden-hosts");
    let fake = Fake::new();
    fake.put_row(json!({"id": "x1", "host": "ts://h1", "parent": "lead",
        "state": "running", "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["sh", "-c", "exec pi --mode rpc"]}));
    fake.events_live.store(true, Ordering::SeqCst);
    let deck = Deck::with_state(&fake, Some(path.clone()));
    let has_h1_row = |d: &Value| row_refs(d).iter().any(|r| r.host == "ts://h1");
    let in_items = |items: &Value| {
        items
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["host"] == "ts://h1")
    };
    let d = deck.wait_data("h1's row", has_h1_row);
    assert_eq!(host_item(&d, "ts://h1").unwrap()["hidden"], false);
    assert_eq!(d["hidden_hosts"], json!([]));
    let shown_before = d["filter"]["shown"].as_u64().unwrap();

    // Followed: it shows, marked hidden.
    deck.act(json!({"name": "hide_host", "host": "ts://h1"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(host_item(&d, "ts://h1").unwrap()["hidden"], true);
    assert!(has_h1_row(&d));
    assert_eq!(
        d["hidden_hosts"],
        json!([{"key": "hidden:ts://h1", "host": "ts://h1", "name": "h1", "label": "h1",
                "custom_label": null, "connected": true}])
    );
    assert!(in_items(&d["host_items"]) && in_items(&d["filter"]["host_items"]));
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["hidden_hosts"], json!(["ts://h1"]));

    // Its list fails: left out everywhere.
    fake.fail_events.lock().unwrap().push("ts://h1".to_owned());
    deck.act(json!({"name": "reconnect"})).unwrap();
    let d = deck.wait_data("h1 left out", |d| host_item(d, "ts://h1").is_none());
    assert!(!has_h1_row(&d));
    assert!(host_item(&d, "local").is_some(), "other hosts stay");
    assert_eq!(d["filter"]["shown"].as_u64().unwrap(), shown_before - 1);
    assert!(!in_items(&d["host_items"]), "no New Session entry");
    assert!(!in_items(&d["filter"]["host_items"]), "no filter entry");
    assert_eq!(d["hosts"], json!(fake.host_options()), "still known");
    assert_eq!(d["hidden_hosts"][0]["connected"], false);
    assert!(walk(&deck, "next").iter().all(|r| r.host != "ts://h1"));
    // Reset Filter keeps it hidden.
    deck.act(json!({"name": "reset_filter"})).unwrap();
    assert!(host_item(&deck.data(), "ts://h1").is_none());

    // Back: it shows again, still hidden.
    fake.fail_events.lock().unwrap().clear();
    let d = deck.wait_data("h1 back", |d| {
        host_item(d, "ts://h1").is_some() && has_h1_row(d)
    });
    assert_eq!(host_item(&d, "ts://h1").unwrap()["hidden"], true);

    // `local` cannot be hidden; hiding a host twice keeps it once.
    let e = deck
        .act(json!({"name": "hide_host", "host": "local"}))
        .unwrap_err();
    assert!(e.contains("cannot be hidden"), "{e}");
    deck.act(json!({"name": "hide_host", "host": "ts://h1"}))
        .unwrap();
    assert_eq!(deck.data()["hidden_hosts"].as_array().unwrap().len(), 1);

    // A restart keeps it hidden: not followed yet, it is left out.
    fake.fail_events.lock().unwrap().push("ts://h1".to_owned());
    drop(deck);
    let deck = Deck::with_state(&fake, Some(path.clone()));
    let d = deck.data();
    assert_eq!(d["hidden_hosts"][0]["host"], "ts://h1");
    assert!(host_item(&d, "ts://h1").is_none());

    // Shown: back with its failure.
    deck.act(json!({"name": "show_host", "host": "ts://h1"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["hidden_hosts"], json!([]));
    let h1 = host_item(&d, "ts://h1").expect("h1 shows");
    assert_eq!(
        (h1["hidden"].clone(), h1["offline"].clone()),
        (json!(false), json!(true))
    );
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(saved.get("hidden_hosts").is_none(), "{saved}");
}

/// A mirror whose last record was cut off (the app ended while it was
/// appended) is read up to the offset before it: the lines after that are
/// read again, not taken as covered.
#[test]
fn a_mirror_cut_off_in_its_last_record_is_read_up_to_it() {
    let dir = scratch_store("mirror-cut");
    let fake = Fake::new();
    let s1 = SessionRef::new("local", "s1");
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.open("local", "s1");
    deck.inject(deck_sources());
    let first = deck.data();
    deck.act(json!({"name": "flush"})).unwrap();
    // The next line of the output, applied up to its end.
    let next = message_line("assistant", "cut off");
    let mut out = filler(500);
    out.extend(&next);
    deck.inject(vec![
        Update::Frame {
            bytes: next[..next.len() - 1].to_vec(),
            start: 500,
            end: out.len() as u64,
        },
        Update::Offset(out.len() as u64),
    ]);
    assert_eq!(items_with(&deck.data(), "cut off"), 1);
    stop(deck, &dir);
    let path = mirror_file(&dir, "local", "s1");
    let len = std::fs::metadata(&path).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(len - 3)
        .unwrap();

    // The line is read again (from the offset before it), and shows once:
    // the mirror did not have it.
    fake.set_output(&s1, out);
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    let attaches = fake.log(|l| l.attaches.len());
    deck.act(json!({"name": "open_session", "host": "local", "id": "s1"}))
        .unwrap();
    deck.wait("the attach", |f| f.log(|l| l.attaches.len()) > attaches);
    assert_eq!(fake.log(|l| *l.attach_since.last().unwrap()), 500);
    let d = deck.wait_data("the line again", |d| items_with(d, "cut off") > 0);
    assert_eq!(items_with(&d, "cut off"), 1);
    let items = d["current"]["items"].as_array().unwrap();
    let before = first["current"]["items"].as_array().unwrap();
    assert_eq!(&items[..before.len()], &before[..]);
    drop(deck);
    clean(&dir);
}

/// A mirror of another start of the session (its row's `started_at`) is
/// another output's: dropped, and the session opens as without it.
#[test]
fn a_mirror_of_another_start_is_dropped() {
    let dir = scratch_store("mirror-start");
    let fake = Fake::new();
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.open("local", "s1");
    deck.inject(deck_sources());
    stop(deck, &dir);
    assert!(mirror_file(&dir, "local", "s1").exists());

    fake.put_row(json!({"id": "s1", "host": "local",
        "state": "running", "started_at": "2021-06-01T00:00:00Z",
        "cmd": ["pi", "--mode", "rpc"]}));
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.open("local", "s1");
    let d = deck.data();
    assert_eq!(items_with(&d, "first answer"), 0);
    assert_eq!(d["session"]["connecting"], true);
    stop(deck, &dir);
    assert!(!mirror_file(&dir, "local", "s1").exists());
    assert!(mirrored(&dir).is_empty());
    clean(&dir);
}

/// A resumed deck session whose output ran more than `MAX_CATCH_UP` past
/// its mirror's offset starts over from a window at the end of the output,
/// showing the mirror's transcript until then; the new window replaces the
/// mirror.
#[test]
fn a_deck_mirror_too_far_behind_is_replaced_by_a_new_window() {
    let dir = scratch_store("mirror-gap");
    let fake = Fake::new();
    let s1 = SessionRef::new("local", "s1");
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.open("local", "s1");
    deck.inject(deck_sources());
    stop(deck, &dir);

    // pi answers, so the dialogs before the new window are reported and
    // its mirror is written.
    fake.answer_sync.store(true, Ordering::SeqCst);
    let mut out = filler(500 + crate::pi::sync::MAX_CATCH_UP as usize + 1000);
    out.extend(message_line("user", "a new window"));
    let far = out.len() as u64;
    fake.set_output(&s1, out);
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.act(json!({"name": "open_session", "host": "local", "id": "s1"}))
        .unwrap();
    let d = deck.wait_data("the new window", |d| items_with(d, "a new window") == 1);
    assert_eq!(items_with(&d, "first answer"), 0);
    assert!(writes_of(&fake, "get_messages").is_empty());
    deck.wait("the dialogs reported", |_| {
        deck.h.with(|e| {
            e.shown_conn().is_some_and(|o| {
                matches!(
                    o.body,
                    Body::Deck {
                        dialogs_reported: true,
                        ..
                    }
                )
            })
        })
    });
    stop(deck, &dir);

    fake.answer_sync.store(false, Ordering::SeqCst);
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    let attaches = fake.log(|l| l.attaches.len());
    deck.act(json!({"name": "open_session", "host": "local", "id": "s1"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(items_with(&d, "first answer"), 0);
    assert_eq!(items_with(&d, "a new window"), 1);
    deck.wait("the attach", |f| f.log(|l| l.attaches.len()) > attaches);
    // The answers pi wrote after the window are covered too.
    assert!(fake.log(|l| *l.attach_since.last().unwrap()) >= far);
    drop(deck);
    clean(&dir);
}

/// A deck session opened from its stored row before its host's list
/// arrives (without a driver) shows its mirror, as old as its connection
/// was last known to work; once the list arrives it resumes from the
/// mirror's offset.
#[test]
fn a_deferred_deck_session_shows_its_mirror() {
    let dir = scratch_store("mirror-deferred");
    let fake = Fake::new();
    let s1 = SessionRef::new("local", "s1");
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.open("local", "s1");
    deck.inject(deck_sources());
    let live = deck.data();
    stop(deck, &dir);
    // As if last connected three minutes ago.
    let path = dir.join(super::mirror::INDEX_FILE);
    let mut index = read_json(&path);
    index["mirrors"][0]["seen"] = json!(super::now_secs() - 3 * 60);
    std::fs::write(&path, index.to_string()).unwrap();

    fake.fail_lists.store(true, Ordering::SeqCst);
    fake.set_output(&s1, filler(500));
    let deck = with_store(&fake, &dir);
    deck.act(json!({"name": "restore_session"})).unwrap();
    let d = deck.data();
    assert!(deck.driver_session().is_none());
    assert_eq!(d["current"]["items"], live["current"]["items"]);
    assert_eq!(d["session"]["stale_text"], "updated 3 min ago");
    assert_eq!(d["actions"]["send_prompt"]["enabled"], true);

    let attaches = fake.log(|l| l.attaches.len());
    fake.fail_lists.store(false, Ordering::SeqCst);
    deck.wait("the attach", |f| f.log(|l| l.attaches.len()) > attaches);
    assert_eq!(fake.log(|l| *l.attach_since.last().unwrap()), 500);
    assert_eq!(deck.data()["current"]["items"], live["current"]["items"]);
    drop(deck);
    clean(&dir);
}

/// A replay more than `RESUME_MAX_BYTES` behind its mirror reads the end
/// of the output as a first open does; what it reads replaces the mirror.
#[test]
fn a_replay_mirror_too_far_behind_is_replaced_by_the_end_of_the_output() {
    let dir = scratch_store("mirror-replay-gap");
    let fake = Fake::new();
    fake.put_row(json!({"id": "r1", "host": "local", "parent": "lead",
        "state": "running", "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["sh", "-c", "exec pi --mode rpc"]}));
    let r1 = SessionRef::new("local", "r1");
    let mut out = message_line("user", "question one");
    fake.set_output(&r1, out.clone());
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.act(json!({"name": "open_session", "host": "local", "id": "r1"}))
        .unwrap();
    deck.wait_data("the replay", |d| items_with(d, "question one") == 1);
    stop(deck, &dir);

    for i in 0..6 {
        out.extend(message_line(
            "assistant",
            &format!("pad{i} {}", "p".repeat(200 * 1024)),
        ));
    }
    out.extend(message_line("assistant", "the end"));
    assert!(out.len() as u64 > crate::tail::RESUME_MAX_BYTES);
    let len = out.len() as u64;
    fake.set_output(&r1, out);
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.act(json!({"name": "open_session", "host": "local", "id": "r1"}))
        .unwrap();
    let d = deck.wait_data("the end of the output", |d| items_with(d, "the end") == 1);
    assert_eq!(items_with(&d, "question one"), 0);
    assert_eq!(d["current"]["items"][0]["kind"], "earlier");
    // Followed from the end of the window, the output's end.
    assert_eq!(
        fake.log(|l| l.logs.last().unwrap().clone()),
        (r1.clone(), len - 1)
    );
    stop(deck, &dir);

    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.act(json!({"name": "open_session", "host": "local", "id": "r1"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(items_with(&d, "the end"), 1);
    assert_eq!(items_with(&d, "question one"), 0);
    deck.wait("the log", |f| {
        f.log(|l| l.logs.last().unwrap().1 == len - 1)
    });
    drop(deck);
    clean(&dir);
}

/// With a store, only the last two deck transcripts switched away from
/// stay in memory; one switched away from before them comes back from its
/// mirror (written first if it is not yet), at once, and resumes from its
/// offset. A replay opened again comes back from its mirror too.
#[test]
fn sessions_switched_away_from_come_back_from_their_mirrors() {
    let dir = scratch_store("mirror-switch");
    let fake = Fake::new();
    fake.put_row(json!({"id": "s3", "host": "local",
        "state": "running", "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["pi", "--mode", "rpc"]}));
    fake.put_row(json!({"id": "r1", "host": "local", "parent": "lead",
        "state": "running", "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["sh", "-c", "exec pi --mode rpc"]}));
    let r1 = SessionRef::new("local", "r1");
    let out = message_line("user", "replayed");
    fake.set_output(&r1, out.clone());
    let deck = with_store(&fake, &dir);
    // About a connection that went while not shown (its dialogs, kept
    // transcript or mirror come back): a session switched away from goes
    // at once, as after its idle time, without the test waiting it out.
    deck.drop_left();
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    let mut shown = Vec::new();
    for id in ["s1", "s2", "s3"] {
        fake.set_output(&SessionRef::new("local", id), filler(500));
        deck.open("local", id);
        deck.inject(deck_sources());
        shown.push(deck.data()["current"].clone());
    }
    deck.act(json!({"name": "open_session", "host": "local", "id": "r1"}))
        .unwrap();
    let replayed = deck.wait_data("the replay", |d| items_with(d, "replayed") == 1);
    let kept = deck.h.with(|e| e.cache.sessions());
    assert_eq!(
        kept,
        [
            SessionRef::new("local", "s2"),
            SessionRef::new("local", "s3")
        ]
    );
    let attaches = fake.log(|l| l.attaches.len());
    deck.act(json!({"name": "open_session", "host": "local", "id": "s1"}))
        .unwrap();
    assert_eq!(deck.data()["current"], shown[0]);
    deck.wait("the attach", |f| f.log(|l| l.attaches.len()) > attaches);
    assert_eq!(fake.log(|l| *l.attach_since.last().unwrap()), 500);
    // At once again: the replay's mirror.
    let logs = fake.log(|l| l.logs.len());
    deck.act(json!({"name": "open_session", "host": "local", "id": "r1"}))
        .unwrap();
    assert_eq!(deck.data()["current"], replayed["current"]);
    deck.wait("the log", |f| f.log(|l| l.logs.len()) > logs);
    assert_eq!(
        fake.log(|l| l.logs.last().unwrap().clone()),
        (r1, out.len() as u64 - 1)
    );
    drop(deck);
    clean(&dir);
}

// -- Claude sessions (the KeyedSend backend) ----------------------------------

/// `claude` run directly with stream-json input and output: controlled.
const CLAUDE: &[&str] = &[
    "claude",
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
];

/// A stream-json user message with `text`, as the app sends a prompt.
fn claude_prompt(text: &str) -> Value {
    json!({"type": "user", "message": {"role": "user",
        "content": [{"type": "text", "text": text}]}})
}

/// The output of a Claude session: one turn.
fn claude_output() -> Vec<u8> {
    [
        json!({"type": "system", "subtype": "init", "model": "claude-sonnet-4-5",
            "session_id": "x", "tools": [], "cwd": "/", "permissionMode": "default"}),
        json!({"type": "user", "isReplay": true, "message": {"role": "user",
            "content": [{"type": "text", "text": "first question"}]}}),
        json!({"type": "assistant", "message": {"id": "m1", "role": "assistant",
            "model": "claude-sonnet-4-5",
            "content": [{"type": "text", "text": "first answer"}]}}),
        json!({"type": "result", "subtype": "success", "is_error": false,
            "result": "first answer", "total_cost_usd": 0.25}),
    ]
    .iter()
    .flat_map(|v| {
        let mut l = v.to_string().into_bytes();
        l.push(b'\n');
        l
    })
    .collect()
}

/// `Fake::new()` with a controlled Claude session `local/c1` and a
/// read-only one `local/c2` (run by a shell), both with [`claude_output`].
fn claude_fake() -> Fake {
    let fake = Fake::new();
    let script = CLAUDE.join(" ");
    for (id, cmd) in [
        ("c1", CLAUDE.to_vec()),
        ("c2", vec!["sh", "-c", script.as_str()]),
    ] {
        fake.put_row(json!({"id": id, "host": "local", "parent": "lead",
            "state": "running", "started_at": "2020-01-01T00:00:00Z", "cmd": cmd}));
        fake.set_output(&SessionRef::new("local", id), claude_output());
    }
    fake
}

/// A Claude session babysit runs directly with stream-json input is
/// controlled on the KeyedSend path: its output is read as a read-only
/// transcript's (no attachment, nothing written but prompts), its prompts
/// go through the outbox and leave it once written (Claude answers none
/// by an id), an interrupt is a one-off keyed send, and what it has no
/// path for is refused: taking the queue back, raw commands, dialog answers and prompts too
/// long for the outbox.
#[test]
fn a_controlled_claude_session_takes_prompts_through_the_outbox() {
    let fake = claude_fake();
    let deck = Deck::new(&fake);
    deck.open("local", "c1");
    let d = deck.wait_data("the transcript", |d| has_text(d, "first answer"));
    let s = &d["session"];
    assert_eq!(s["kind"], "subagent");
    assert_eq!(s["kind_label"], "Claude");
    assert_eq!(d["actions"]["dequeue"]["enabled"], false);
    assert_eq!(s["read_only"], false);
    assert_eq!(s["writable"], true);
    assert_eq!(s["connected"], true);
    assert_eq!(d["actions"]["send_prompt"]["enabled"], true);
    assert!(!can_abort(&d));
    assert_eq!(s["needs_attention"], false);
    assert_eq!(s["view"], "transcript");
    assert_composer(&d, true);
    assert!(shown(&d, "header-link-live"));
    assert!(items(&d).iter().any(|i| i["text"] == "first question"));
    assert_eq!(d["current"]["stats"]["model_text"], "claude-sonnet-4-5");
    assert_eq!(d["current"]["stats"]["cost_text"], "$0.250");
    assert_eq!(d["current"]["streaming"], false);
    // Read with the read-only driver, leaving out what Claude's reducer
    // ignores; never attached.
    assert!(fake.log(|l| l.attaches.is_empty()));
    assert_eq!(
        deck.h
            .with(|e| e.shown_conn().map(|o| (o.conn.control, o.conn.keyed))),
        Some((false, true))
    );
    assert!(
        deck.h
            .with(|e| matches!(e.shown_conn().map(|o| &o.body), Some(Body::Replay(_))))
    );
    // Once live, the model settings and their options are asked for (see
    // `the_model_and_the_effort_of_a_claude_session`).
    deck.wait("the model settings asked for", |f| {
        let mut asked = control_subtypes(f);
        asked.sort();
        asked == ["get_settings", "initialize"]
    });
    let base = fake.keyed_calls().len();

    // A prompt goes through the outbox, as a user message, and leaves it
    // once written.
    deck.act(json!({"name": "send_prompt", "text": "hello"}))
        .unwrap();
    deck.wait("the prompt", |f| {
        writes_of(f, "user") == [claude_prompt("hello")]
    });
    deck.wait_data("the outbox emptied", |d| outbox(d).is_empty());
    let calls = fake.keyed_calls();
    assert_eq!(calls.len(), base + 1);
    assert_eq!(
        serde_json::from_str::<Value>(&calls[base].1).unwrap(),
        claude_prompt("hello")
    );
    // The first prompt names the session.
    deck.wait("the title", |f| {
        f.log(|l| {
            l.titles
                .iter()
                .any(|(s, t)| s.id == "c1" && t.as_deref() == Some("hello"))
        })
    });

    // What has no live path is refused, with what Claude does not take.
    let refused = |action: Value, why: &str| {
        let err = deck.act(action.clone()).unwrap_err();
        assert!(err.contains(why), "{action}: {err}");
    };
    // An interrupt is one keyed send of a control request, never an
    // outbox entry; Claude takes nothing back, so no texts come back.
    let r = deck.act(json!({"name": "abort"})).unwrap();
    assert_eq!(r["steering"], json!([]));
    assert_eq!(r["follow_up"], json!([]));
    let calls = fake.keyed_calls();
    assert_eq!(calls.len(), base + 2);
    let interrupt: Value = serde_json::from_str(&calls[base + 1].1).unwrap();
    assert_eq!(interrupt["type"], "control_request");
    assert_eq!(interrupt["request"], json!({"subtype": "interrupt"}));
    // Keyed by its request id.
    assert_eq!(calls[base + 1].0, interrupt["request_id"].as_str().unwrap());
    assert!(outbox(&deck.data()).is_empty());
    refused(
        json!({"name": "dequeue"}),
        "Claude sessions take no interrupts",
    );
    refused(
        json!({"name": "send_rpc", "rpc": claude_prompt("raw")}),
        "Claude sessions take no raw commands",
    );
    // Claude has not answered what it offers: no model or effort is.
    refused(
        json!({"name": "set_model", "value": "claude-x"}),
        "no model is offered",
    );
    refused(
        json!({"name": "set_thinking", "value": "high"}),
        "no other thinking level is offered",
    );
    refused(
        json!({"name": "answer_dialog", "host": "local", "id": "c1",
            "request_id": "r", "answer": {"confirmed": true}}),
        "Claude sessions take no dialog answers",
    );
    let long = "x".repeat(super::outbox::MAX_COMMAND + 1);
    refused(
        json!({"name": "send_prompt", "text": long}),
        "Claude sessions take no prompts longer than",
    );
    // Only the questions, the prompt and the interrupt were ever written.
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(fake.keyed_calls().len(), base + 2);
    assert_eq!(fake.log(|l| l.writes.len()), base + 2);
    assert!(outbox(&deck.data()).is_empty());
}

/// The subtypes of the control requests written to Claude sessions, in
/// the order written.
fn control_subtypes(f: &Fake) -> Vec<String> {
    writes_of(f, "control_request")
        .iter()
        .filter_map(|w| w["request"]["subtype"].as_str().map(str::to_owned))
        .collect()
}

/// A line of Claude's output at `start`, as the read-only driver gives it.
fn claude_frame(start: &mut u64, v: Value) -> Update {
    let bytes = v.to_string().into_bytes();
    let end = *start + bytes.len() as u64 + 1;
    let u = Update::Frame {
        start: *start,
        end,
        bytes,
    };
    *start = end;
    u
}

/// The model and the effort of a controlled Claude session: once live the
/// app asks Claude for them (`get_settings`) and for the options
/// (`initialize`); their answers fill `$.current.model_settings` and the
/// status line. A change is a control request (`set_model`,
/// `apply_flag_settings`) to an option on offer; Claude's answer to it
/// makes the app ask what is in use again. A read-only session is asked
/// nothing.
#[test]
fn the_model_and_the_effort_of_a_claude_session() {
    let fake = claude_fake();
    let deck = Deck::new(&fake);
    deck.open("local", "c1");
    deck.wait_data("the transcript", |d| {
        d["session"]["status"] == "live" && has_text(d, "first answer")
    });
    deck.wait("the questions", |f| control_subtypes(f).len() == 2);
    let mut start = claude_output().len() as u64;
    let answer = |id: &str, body: Value| {
        json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": id, "response": body}})
    };
    deck.inject(vec![
        claude_frame(
            &mut start,
            answer(
                "a",
                json!({"models": [
                    {"value": "opus", "resolvedModel": "claude-opus-5-5", "displayName": "Opus 5.5",
                     "supportsEffort": true, "supportedEffortLevels": ["low", "medium", "high"]},
                    {"value": "sonnet", "resolvedModel": "claude-sonnet-4-5",
                     "displayName": "Sonnet 4.5", "supportsEffort": true,
                     "supportedEffortLevels": ["low", "high"]}]}),
            ),
        ),
        claude_frame(
            &mut start,
            answer(
                "b",
                json!({"applied": {"model": "claude-sonnet-4-5", "effort": "medium"}}),
            ),
        ),
    ]);
    let d = deck.wait_data("the model settings", |d| {
        d["current"]["model_settings"]["thinking"]["value"] == "medium"
    });
    let s = &d["current"]["model_settings"];
    assert_eq!(s["model"]["value"], "sonnet");
    assert_eq!(s["model"]["label"], "Sonnet 4.5");
    assert_eq!(s["models"].as_array().unwrap().len(), 2);
    assert_eq!(
        s["thinking_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["value"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["low", "high"]
    );
    assert_eq!(
        d["current"]["stats"]["model_text"],
        "claude-sonnet-4-5 \u{2022} medium"
    );
    assert_eq!(d["actions"]["set_model"]["enabled"], true);
    assert_eq!(d["actions"]["set_thinking"]["enabled"], true);
    // An effort the model does not take is refused, unsent.
    let err = deck
        .act(json!({"name": "set_thinking", "value": "medium"}))
        .unwrap_err();
    assert!(err.contains("not offered"), "{err}");
    assert_eq!(control_subtypes(&fake).len(), 2);

    // A change: one control request; the answer to it asks again.
    deck.act(json!({"name": "set_thinking", "value": "high"}))
        .unwrap();
    deck.wait("the change", |f| control_subtypes(f).len() == 3);
    let change = writes_of(&fake, "control_request").pop().unwrap();
    assert_eq!(
        change["request"],
        json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": "high"}})
    );
    let id = change["request_id"].as_str().unwrap().to_owned();
    deck.inject(vec![claude_frame(&mut start, answer(&id, json!({})))]);
    deck.wait("asked again", |f| {
        control_subtypes(f).last().map(String::as_str) == Some("get_settings")
            && control_subtypes(f).len() == 4
    });
    deck.act(json!({"name": "set_model", "value": "opus"}))
        .unwrap();
    deck.wait("the model change", |f| control_subtypes(f).len() == 5);
    let change = writes_of(&fake, "control_request").pop().unwrap();
    assert_eq!(
        change["request"],
        json!({"subtype": "set_model", "model": "opus"})
    );
    // Another client's answer asks nothing.
    deck.inject(vec![claude_frame(
        &mut start,
        answer(
            "babysit-app-0000000000000000-set_model-1",
            json!({"model": "x"}),
        ),
    )]);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(control_subtypes(&fake).len(), 5);

    // A read-only Claude session is asked nothing.
    deck.open("local", "c2");
    deck.wait_data("the other transcript", |d| {
        d["session"]["id"] == "c2" && has_text(d, "first answer")
    });
    std::thread::sleep(Duration::from_millis(50));
    assert!(fake.log(|l| l.writes.iter().all(|(s, _)| s.id == "c1")));
}

/// A Claude session run any other way (here by a shell's script) is only
/// read: the same transcript, no composer, its note names no subagent,
/// and nothing is written to it.
#[test]
fn a_read_only_claude_session_takes_nothing() {
    let fake = claude_fake();
    let deck = Deck::new(&fake);
    deck.open("local", "c2");
    let d = deck.wait_data("the transcript", |d| has_text(d, "first answer"));
    let s = &d["session"];
    assert_eq!(s["kind"], "subagent");
    assert_eq!(s["kind_label"], "Claude");
    assert_eq!(s["read_only"], true);
    assert_eq!(s["writable"], false);
    assert_eq!(s["connected"], false);
    assert_eq!(d["actions"]["send_prompt"]["enabled"], false);
    assert_composer(&d, false);
    assert!(shown(&d, "claude-read-only"));
    assert!(!shown(&d, "pi-read-only"));
    assert!(!shown(&d, "read-only-process"));
    let err = deck
        .act(json!({"name": "send_prompt", "text": "hello"}))
        .unwrap_err();
    assert!(err.contains("read-only session"), "{err}");
    // (Refused before it is found read-only: Claude encodes no queue
    // command.)
    let err = deck.act(json!({"name": "abort"})).unwrap_err();
    assert!(err.contains("not sent"), "{err}");
    assert!(fake.keyed_calls().is_empty());
    assert!(fake.log(|l| l.attaches.is_empty() && l.writes.is_empty()));
    // Its row says `subagent` (it has a parent) and read-only; the
    // controlled one's does not.
    let d = deck.data();
    let c2 = row(&d, "local", "c2");
    assert_eq!(c2["session_kind"], "subagent");
    assert_eq!(c2["subagent"], true);
    assert_eq!(c2["read_only"], true);
    assert_eq!(row(&d, "local", "c1")["read_only"], false);
}

/// The default filter shows Claude sessions: by their role (these have a
/// parent: subagents), as it shows pi's; `subagent` toggles them, and an
/// earlier version's `claude` toggles agents and subagents together.
#[test]
fn the_default_filter_shows_claude_sessions() {
    let fake = claude_fake();
    let deck = Deck::new(&fake);
    let d = deck.data();
    assert_eq!(d["filter"]["kind_subagent"], true);
    assert_eq!(row(&d, "local", "c1")["session_kind"], "subagent");
    deck.act(json!({"name": "toggle_filter", "field": "kinds", "value": "subagent"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["filter"]["kind_subagent"], false);
    assert!(!sessions(&d).iter().any(|r| r["id"] == "c1"));
    deck.act(json!({"name": "toggle_filter", "field": "kinds", "value": "claude"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["filter"]["kinds"], json!(["agent", "subagent"]));
    assert!(sessions(&d).iter().any(|r| r["id"] == "c1"));
}

/// A host whose babysit has no keyed send: a Claude session has no
/// attachment to fall back to, so its prompt fails (unsent) instead of
/// waiting.
#[test]
fn without_keyed_sends_claude_prompts_fail() {
    let fake = claude_fake();
    let deck = Deck::new(&fake);
    deck.open("local", "c1");
    deck.wait_data("live", |d| d["session"]["connected"] == true);
    // (After the model settings questions, which would take the script.)
    deck.wait("the questions", |f| f.keyed_calls().len() == 2);
    fake.script(&[SendHow::UsageError]);
    deck.act(json!({"name": "send_prompt", "text": "hello"}))
        .unwrap();
    let d = deck.wait_data("the failed prompt", |d| {
        outbox(d).first().is_some_and(|e| e["failed"] == true)
    });
    let e = &outbox(&d)[0];
    assert!(
        e["state_text"].as_str().unwrap().contains("no keyed send"),
        "{e}"
    );
    assert!(writes_of(&fake, "user").is_empty());
}

/// Outbox entries keep their session's agent in the store: a Claude
/// entry says `agent: "claude"`, a pi entry says nothing (as entries
/// stored before there were other agents, which restore as pi's,
/// unchanged), and an agent this version does not know is left out.
#[test]
fn outbox_entries_restore_with_and_without_their_agent() {
    let pi = json!({"key": "k1", "host": "local", "id": "s1", "started_at": null,
        "request_id": null, "rpc": {"type": "prompt", "message": "hi", "id": "k1"},
        "text": "hi", "state": "queued", "error": null, "maybe": false,
        "uncertain": false, "cancel": false});
    let mut claude = json!({"key": "k2", "host": "local", "id": "c1",
        "started_at": "2020-01-01T00:00:00Z", "request_id": null,
        "rpc": claude_prompt("hello"), "text": "hello", "state": "failed",
        "error": "not sent", "maybe": false, "uncertain": true, "cancel": false});
    claude["agent"] = json!("claude");
    let mut robot = pi.clone();
    robot["key"] = json!("k3");
    robot["agent"] = json!("robot");
    let stored = json!({"entries": [pi, claude, robot], "torn": []});
    let mut outbox = super::outbox::Outbox::default();
    let restored = outbox.restore(&stored);
    assert_eq!(restored.dropped, 1);
    let saved = outbox.saved();
    assert_eq!(
        saved["entries"],
        json!([stored["entries"][0], stored["entries"][1]])
    );
    assert!(saved["entries"][0].get("agent").is_none());
}

/// A Claude prompt being sent when the app stopped is sent again with the
/// same key at the next start (babysit writes it once), and leaves the
/// outbox once written, the session open or not.
#[test]
fn a_claude_prompt_survives_a_restart_and_leaves_once_written() {
    let dir = scratch_store("claude-outbox");
    let fake = claude_fake();
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.open("local", "c1");
    fake.script(&[SendHow::Hang]);
    deck.act(json!({"name": "send_prompt", "text": "hello"}))
        .unwrap();
    let d = deck.wait_data("hello being sent", |d| {
        d["session"]["outbox"][0]["sending"] == true
    });
    let key = d["session"]["outbox"][0]["key"]
        .as_str()
        .unwrap()
        .to_owned();
    stop(deck, &dir);
    let saved = read_json(&dir.join("outbox.json"));
    assert_eq!(saved["entries"][0]["agent"], "claude");
    assert_eq!(saved["entries"][0]["rpc"], claude_prompt("hello"));

    let deck = with_store(&fake, &dir);
    deck.wait("sent again", |f| {
        f.keyed_calls().iter().filter(|(k, _)| *k == key).count() == 2
    });
    wait_for("the outbox emptied", || {
        deck.h.with(|e| e.outbox.entries.is_empty())
    });
    assert_eq!(writes_of(&fake, "user"), [claude_prompt("hello")]);
    drop(deck);
    clean(&dir);
}

/// A controlled Claude session's transcript is mirrored as a replay's (it
/// has no attachment offsets): after a restart, it shows at once, in
/// Claude's format, and reads on from the end of its last line. Opened
/// from its stored row before the host's list, it takes prompts, which
/// wait for that list.
#[test]
fn a_claude_session_comes_back_from_its_replay_mirror() {
    let dir = scratch_store("claude-mirror");
    let fake = claude_fake();
    let c1 = SessionRef::new("local", "c1");
    let end = claude_output().len() as u64;
    let deck = with_store(&fake, &dir);
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    deck.open("local", "c1");
    let live = deck.wait_data("the transcript", |d| items_with(d, "first answer") == 1);
    stop(deck, &dir);
    assert!(mirror_file(&dir, "local", "c1").exists());

    // Offline: opened from its stored row and its mirror.
    fake.fail_lists.store(true, Ordering::SeqCst);
    let deck = with_store(&fake, &dir);
    let logs = fake.log(|l| l.logs.len());
    deck.act(json!({"name": "open_session", "host": "local", "id": "c1"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["current"]["items"], live["current"]["items"]);
    assert_eq!(d["current"]["stats"], live["current"]["stats"]);
    assert_eq!(d["session"]["kind"], "subagent");
    assert_eq!(d["actions"]["send_prompt"]["enabled"], true);
    deck.wait("the log", |f| f.log(|l| l.logs.len()) > logs);
    assert_eq!(fake.log(|l| l.logs.last().unwrap().clone()), (c1, end - 1));
    deck.act(json!({"name": "send_prompt", "text": "on the train"}))
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !fake
            .keyed_calls()
            .iter()
            .any(|(_, text)| text.contains("on the train")),
        "nothing sent before the list"
    );
    assert_eq!(outbox(&deck.data())[0]["queued"], true);

    // Online: the prompt goes, and leaves once written.
    fake.fail_lists.store(false, Ordering::SeqCst);
    deck.wait("the prompt", |f| {
        writes_of(f, "user") == [claude_prompt("on the train")]
    });
    deck.wait_data("the outbox emptied", |d| outbox(d).is_empty());
    let d = deck.wait_data("this run's row", |d| d["session"]["connected"] == true);
    assert_eq!(d["actions"]["send_prompt"]["enabled"], true);
    assert_eq!(items_with(&d, "first answer"), 1);
    drop(deck);
    clean(&dir);
}

/// The model and thinking level change on the live path, only while
/// connected and only to an option pi offers now; `$.session.can_set_*`
/// say when.
#[test]
fn model_and_thinking_change_to_the_options_pi_offers() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    let e = deck
        .act(json!({"name": "set_model", "value": "anthropic/m1"}))
        .unwrap_err();
    assert!(e.starts_with("not connected"), "{e}");
    deck.inject(synced());
    let d = deck.data();
    assert_eq!(
        d["actions"]["set_model"]["enabled"], false,
        "nothing offered yet"
    );
    assert_eq!(d["actions"]["set_thinking"]["enabled"], false);
    let e = deck
        .act(json!({"name": "set_model", "value": "anthropic/m1"}))
        .unwrap_err();
    // Refused by its guard while no model is offered at all.
    assert_eq!(e, "no model is offered to switch to");

    let m1 = json!({"provider": "anthropic", "id": "m1", "name": "M1", "reasoning": true});
    let m2 = json!({"provider": "anthropic", "id": "m2", "reasoning": true});
    let response = |command: &str, data: Value| {
        line(json!({"type": "response", "command": command, "success": true, "data": data}))
    };
    deck.inject(vec![
        response("get_state", json!({"model": m1, "thinkingLevel": "low"})),
        response("get_available_models", json!({"models": [m1, m2]})),
        response(
            "get_available_thinking_levels",
            json!({"levels": ["off", "low", "high"]}),
        ),
    ]);
    let d = deck.wait_data("options", |d| {
        d["actions"]["set_thinking"]["enabled"] == true
    });
    assert_eq!(d["actions"]["set_model"]["enabled"], true);
    let s = &d["current"]["model_settings"];
    assert_eq!(s["model"]["label"], "M1");
    assert_eq!(s["models"][0]["checked"], true);
    assert_eq!(s["thinking"]["value"], "low");

    let before = fake.log(|l| l.writes.len());
    deck.act(json!({"name": "set_model", "value": "anthropic/m2"}))
        .unwrap();
    deck.act(json!({"name": "set_thinking", "value": "high"}))
        .unwrap();
    let written: Vec<Value> =
        fake.log(|l| l.writes[before..].iter().map(|(_, v)| v.clone()).collect());
    assert_eq!(written.len(), 2);
    assert_eq!(written[0]["type"], "set_model");
    assert_eq!(written[0]["provider"], "anthropic");
    assert_eq!(written[0]["modelId"], "m2");
    assert_eq!(written[1]["type"], "set_thinking_level");
    assert_eq!(written[1]["level"], "high");
    let e = deck
        .act(json!({"name": "set_thinking", "value": "max"}))
        .unwrap_err();
    assert_eq!(e, "thinking level `max` is not offered: not sent");
    assert_eq!(fake.log(|l| l.writes.len()), before + 2);
}

/// A Claude interrupt whose keyed send fails is refused with why, as a
/// warning notice (`Unwritten`, `Unsupported`: nothing written). One that
/// was perhaps written (`Maybe`) is not refused, as it may take effect, but
/// a warning says it may not have been written. It is never queued: no
/// outbox entry, and one keyed call each.
#[test]
fn a_failed_claude_interrupt_is_a_warning_not_an_outbox_entry() {
    let fake = claude_fake();
    let deck = Deck::new(&fake);
    deck.open("local", "c1");
    deck.wait_data("the transcript", |d| has_text(d, "first answer"));
    // (After the model settings questions, which would take the script.)
    deck.wait("the questions", |f| f.keyed_calls().len() == 2);
    let base = fake.keyed_calls().len();
    let cases = [
        (SendHow::Unwritten, "input closed"),
        (SendHow::Unsupported, "worker too old"),
        (
            SendHow::Maybe,
            "interrupt may not have been written: timed out",
        ),
    ];
    for (n, (how, why)) in cases.into_iter().enumerate() {
        fake.script(&[how]);
        let r = deck.act(json!({"name": "abort"}));
        match how {
            SendHow::Maybe => assert!(r.is_ok(), "{how:?}: not refused: {r:?}"),
            _ => {
                let err = r.unwrap_err();
                assert!(err.contains(why), "{how:?}: {err}");
                assert!(err.contains("not sent"), "{how:?}: {err}");
            }
        }
        let d = deck.wait_data("the warning", |d| {
            d["deck"]["notices"].as_array().is_some_and(|ns| {
                ns.iter().any(|x| {
                    x["text"].as_str().is_some_and(|t| t.contains(why)) && x["level"] == "warning"
                })
            })
        });
        assert!(outbox(&d).is_empty(), "{how:?}: never queued");
        let calls = fake.keyed_calls();
        assert_eq!(calls.len(), base + n + 1, "{how:?}: one keyed call");
        let sent: Value = serde_json::from_str(&calls[base + n].1).unwrap();
        assert_eq!(sent["request"], json!({"subtype": "interrupt"}));
    }
    // Of the interrupts, only the `Maybe` send wrote anything.
    assert_eq!(
        control_subtypes(&fake)
            .iter()
            .filter(|s| *s == "interrupt")
            .count(),
        1
    );
}

/// `parent_of`: the row with the session's `parent` id on its own host,
/// else the first such row on another host (as the sidebar nests it);
/// none without a `parent`, when no row has that id, or when the only
/// such row is the session itself.
#[test]
fn parent_of_prefers_the_same_host() {
    let row = |host: &str, id: &str, parent: Option<&str>| {
        Arc::new(
            SessionInfo::from_value(json!({"id": id, "host": host, "parent": parent,
                "state": "running", "started_at": "2020-01-01T00:00:00Z",
                "cmd": ["pi", "--mode", "rpc"]}))
            .unwrap(),
        )
    };
    let (mut list, _) = super::list::SessionList::load(None);
    list.sessions = vec![
        row("ts://a", "p", None),
        row("ts://b", "p", None),
        row("local", "c", Some("p")),
        row("ts://b", "d", Some("p")),
        row("local", "top", None),
        row("local", "orphan", Some("gone")),
        row("local", "self", Some("self")),
    ];
    let s = |host: &str, id: &str| SessionRef::new(host, id);
    // No `p` on its own host: the first one listed on another.
    assert_eq!(list.parent_of(&s("local", "c")), Some(s("ts://a", "p")));
    // `p` on its own host comes first.
    assert_eq!(list.parent_of(&s("ts://b", "d")), Some(s("ts://b", "p")));
    assert_eq!(list.parent_of(&s("local", "top")), None);
    assert_eq!(list.parent_of(&s("local", "orphan")), None);
    assert_eq!(list.parent_of(&s("local", "self")), None);
    // Not listed itself: no parent either.
    assert_eq!(list.parent_of(&s("local", "nowhere")), None);
}

mod control;

/// What `$.session.can_abort` said: the open session's abort can run now
/// (`$.actions.abort`) and a run streams (the built-in UI's
/// condition for its Stop button and keys).
fn can_abort(d: &Value) -> bool {
    d["actions"]["abort"]["enabled"] == true && d["current"]["streaming"] == true
}

/// `ui render --fixture`'s data (`render_data`, a preview engine without
/// a transport or a driver) says what the app would allow: the composer,
/// Stop and New Session are enabled, for a pi session and for a Claude
/// one taking keyed sends, as the built-in UI draws them.
#[test]
fn a_preview_offers_what_the_app_would() {
    use crate::agent::{Access, AgentId, SessionClass};
    use crate::transcript::Transcript;
    for agent in [AgentId::Pi, AgentId::Claude] {
        let connection = super::Connection {
            host: "fixture".into(),
            id: "f1".into(),
            class: SessionClass::Agent {
                agent,
                access: Access::Control,
                child: false,
            },
            control: agent == AgentId::Pi,
            keyed: agent == AgentId::Claude,
            state: ConnState::Live,
            offset: 0,
            catch_up: None,
            note: None,
        };
        let d = super::render_data(
            connection,
            Transcript::for_agent(agent),
            None,
            crate::ui::DataUses::ALL,
        );
        for name in [
            "send_prompt",
            "stop_session",
            "new_session",
            "rename_session",
        ] {
            assert_eq!(
                d["actions"][name]["enabled"], true,
                "{agent:?} {name}: {d:#}"
            );
        }
        assert!(shown(&d, "input"), "{agent:?}");
        assert!(!disabled(&d, "input"), "{agent:?}: the composer is enabled");
        // What the state says is still said: no run to interrupt, no
        // model to switch to.
        assert!(!can_abort(&d));
        assert_eq!(d["actions"]["set_model"]["enabled"], false);
    }
}

// -- Outbox actions for sessions that are not open ---------------------------

impl Deck {
    /// Runs `action` as agent `name`.
    fn act_as(&self, name: &str, action: Value) -> Result<Value, String> {
        let action: Action = serde_json::from_value(action).unwrap();
        futures::executor::block_on(
            self.h
                .call_as(super::Actor::Agent(name.to_owned()), Method::Action(action)),
        )
    }
}

/// An agent sends a prompt to a session that is not open: it goes through
/// the outbox (`babysit send --key`), shows in `$.outbox` and leaves once
/// written; the open session, the human's view, stays as it was, and a
/// notice names the agent.
#[test]
fn a_prompt_goes_to_a_session_that_is_not_open() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    let before = deck.data();
    fake.hold_sends(true);
    deck.act_as(
        "lead",
        json!({"name": "send_prompt", "host": "local", "id": "s2", "text": "hello s2"}),
    )
    .unwrap();
    // Queued for s2, in `$.outbox` (with its session), not in the open
    // session's.
    let d = deck.wait_data("the entry", |d| d["outbox"][0]["id"] == "s2");
    let entry = &d["outbox"][0];
    assert_eq!(entry["host"], "local");
    assert_eq!(entry["text"], "hello s2");
    assert_eq!(entry["kind"], "prompt");
    assert_eq!(d["session"]["outbox"], json!([]));
    assert_eq!(d["session"]["id"], "s1");
    assert_eq!(d["current"]["items"], before["current"]["items"]);
    assert_eq!(
        d["deck"]["notices"][0]["text"],
        "lead: sent a prompt to s2 on local"
    );
    assert_eq!(d["deck"]["notices"][0]["level"], "info");
    fake.hold_sends(false);
    deck.wait("the keyed send", |f| {
        f.keyed
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|(s, _, _)| s.id == "s2")
    });
    let prompts: Vec<Value> = fake.log(|l| {
        l.writes
            .iter()
            .filter(|(s, v)| s.id == "s2" && v["type"] == "prompt")
            .map(|(_, v)| v.clone())
            .collect()
    });
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0]["message"], "hello s2");
    assert_eq!(prompts[0]["streamingBehavior"], "steer");
    // Through s2's connection, made in the background: s1 stays shown.
    assert_eq!(deck.data()["session"]["id"], "s1");
    assert!(deck.h.with(|e| {
        let s = SessionRef::new("local", "s2");
        e.is_connected(&s) && !e.is_shown(&s)
    }));
}

/// What a session that is not open does not take is refused, saying why;
/// the live commands stay the open session's.
#[test]
fn a_prompt_to_a_session_that_is_not_open_is_refused_by_its_row() {
    let fake = claude_fake();
    fake.put_row(json!({"id": "s3", "host": "local", "state": "exited",
        "exit_code": 0, "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["pi", "--mode", "rpc"]}));
    fake.put_row(json!({"id": "p1", "host": "local", "state": "running",
        "started_at": "2020-01-01T00:00:00Z", "cmd": ["sleep", "100"]}));
    let deck = Deck::new(&fake);
    deck.show_all();
    deck.open("local", "s1");
    let prompt = |id: &str, text: &str| {
        deck.act_as(
            "lead",
            json!({"name": "send_prompt", "host": "local", "id": id, "text": text}),
        )
        .unwrap_err()
    };
    // Not listed: no connection.
    let e = prompt("nope", "hi");
    assert_eq!(e, "nope on local is not in the session list");
    // Read-only and ended sessions: refused by the guard, against their
    // connection, as the shown session's would be.
    for id in ["c2", "p1", "s3"] {
        let e = prompt(id, "hi");
        assert!(e.contains("not sent"), "{id}: {e}");
    }
    assert_eq!(deck.data()["outbox"], json!([]));
    assert_eq!(deck.data()["session"]["id"], "s1");
    // A controlled Claude session takes it, in its own format.
    deck.act_as(
        "lead",
        json!({"name": "send_prompt", "host": "local", "id": "c1", "text": "to claude"}),
    )
    .unwrap();
    deck.wait("the claude prompt", |f| {
        f.log(|l| {
            l.writes
                .iter()
                .any(|(s, v)| s.id == "c1" && *v == claude_prompt("to claude"))
        })
    });
    assert_eq!(deck.data()["session"]["id"], "s1");

    // An engine that only observes refuses it too.
    let fake = Fake::new();
    let h = Engine::spawn_with(
        SharedTransport::new(fake.clone()),
        super::Options {
            observe_only: true,
            ..Default::default()
        },
    );
    let deck = Deck {
        fake: fake.clone(),
        h,
    };
    deck.wait_data("the list", |d| d["deck"]["list_loaded"] == true);
    let e = deck
        .act(json!({"name": "send_prompt", "host": "local", "id": "s2", "text": "hi"}))
        .unwrap_err();
    assert!(e.contains("only observes"), "{e}");
    assert!(fake.keyed_calls().is_empty());
}

/// The entries of a session that is not open are cancelled as the open
/// session's are.
#[test]
fn outbox_entries_of_a_session_that_is_not_open_cancel() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    let on_s2 = |name: &str, extra: Value| {
        let mut a = json!({"name": name, "host": "local", "id": "s2"});
        a.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        deck.act(a)
    };
    // Nothing to cancel yet.
    // (The guard of the outbox's action, against s2's connection.)
    let e = on_s2("cancel_outbox", json!({"key": "k"})).unwrap_err();
    assert!(e.starts_with("cancel_outbox"), "{e}");
    // The first send may have been partly written: it fails, holding the
    // second.
    fake.script(&[SendHow::Maybe]);
    on_s2("send_prompt", json!({"text": "first"})).unwrap();
    let d = deck.wait_data("the failed entry", |d| d["outbox"][0]["failed"] == true);
    let failed = d["outbox"][0]["key"].as_str().unwrap().to_owned();
    on_s2("send_prompt", json!({"text": "second"})).unwrap();
    let d = deck.wait_data("the held entry", |d| d["outbox"][1]["queued"] == true);
    let held = d["outbox"][1]["key"].as_str().unwrap().to_owned();
    // Cancelled: its text comes back.
    let r = on_s2("cancel_outbox", json!({"key": held})).unwrap();
    assert_eq!(r["text"], "second");
    // Another session's key is not s2's.
    let e = deck
        .act(json!({"name": "cancel_outbox", "host": "local", "id": "s1", "key": failed}))
        .unwrap_err();
    assert!(e.starts_with("cancel_outbox"), "{e}");
    // The failed one too, with its text.
    let r = on_s2("cancel_outbox", json!({"key": failed})).unwrap();
    assert_eq!(r["text"], "first");
    deck.wait_data("the outbox empty", |d| d["outbox"] == json!([]));
    assert_eq!(deck.data()["session"]["id"], "s1");
}

/// `$.outbox` is built only for a client that reads it.
#[test]
fn every_sessions_outbox_only_for_clients_that_read_it() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    fake.hold_sends(true);
    deck.act(json!({"name": "send_prompt", "host": "local", "id": "s2", "text": "x"}))
        .unwrap();
    // No session is open: `$.actions.send_prompt` says so (it speaks of
    // the open session), and yet the prompt went.
    let d = deck.data();
    assert_eq!(d["actions"]["send_prompt"]["enabled"], false);
    assert_eq!(d["outbox"][0]["id"], "s2");
    let none = futures::executor::block_on(deck.h.call(Method::State {
        uses: Some(crate::ui::DataUses::NONE),
        min_rev: None,
        session: None,
    }))
    .unwrap();
    assert_eq!(none["value"]["outbox"], Value::Null);
    fake.hold_sends(false);
}

// -- Background connections ---------------------------------------------------

impl Deck {
    /// `$` with the fields of one session speaking of `host/id`.
    fn data_of(&self, host: &str, id: &str) -> Result<Value, String> {
        let r = futures::executor::block_on(self.h.call(Method::State {
            uses: None,
            min_rev: None,
            session: Some(SessionRef::new(host, id)),
        }))?;
        Ok(r["value"].clone())
    }
    /// Applies `updates` to `host/id`'s connection, shown or not.
    fn inject_to(&self, host: &str, id: &str, updates: Vec<Update>) {
        let s = SessionRef::new(host, id);
        self.h.with(move |e| e.apply_updates(&s, updates));
    }
    fn background(&self) -> Vec<SessionRef> {
        let mut v = self
            .h
            .with(|e| e.background_refs().cloned().collect::<Vec<_>>());
        v.sort_by(|a, b| a.id.cmp(&b.id));
        v
    }
}

/// A read naming a session that is not shown connects it in the
/// background and speaks of it; the shown session, its transcript and the
/// selection stay.
#[test]
fn a_read_names_a_session_that_is_not_shown() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    let before = deck.data();
    let d = deck.data_of("local", "s2").unwrap();
    assert_eq!(d["session"]["id"], "s2");
    assert_eq!(d["session"]["open"], true);
    // The rest is the shown session's world.
    assert_eq!(d["sessions"], before["sessions"]);
    let after = deck.data();
    assert_eq!(after["session"]["id"], "s1");
    assert_eq!(after["current"]["items"], before["current"]["items"]);
    assert_eq!(deck.background(), vec![SessionRef::new("local", "s2")]);
    // Naming the shown session reads as without one.
    let d = deck.data_of("local", "s1").unwrap();
    assert_eq!(d["session"]["id"], "s1");
    // The display's actions run on the shown session only: `$.actions`
    // built for s2 says so, with the reason they are refused with.
    let d = deck.data_of("local", "s2").unwrap();
    let shown = deck.data();
    for (name, action) in [
        (
            "set_view",
            json!({"name": "set_view", "host": "local", "id": "s2", "view": "transcript"}),
        ),
        (
            "load_earlier",
            json!({"name": "load_earlier", "host": "local", "id": "s2"}),
        ),
        (
            "go_back",
            json!({"name": "go_back", "host": "local", "id": "s2"}),
        ),
        (
            "go_forward",
            json!({"name": "go_forward", "host": "local", "id": "s2"}),
        ),
    ] {
        let a = &d["actions"][name];
        assert_eq!(a["enabled"], false, "{name}: {a}");
        let reason = a["reason"].as_str().unwrap();
        assert_eq!(
            reason,
            "s2 on local is not the open session (s1 on local is open)"
        );
        assert_eq!(deck.act(action).unwrap_err(), reason, "{name}");
        // Not refused for that reason on the shown session.
        assert_ne!(
            shown["actions"][name]["reason"].as_str(),
            Some(reason),
            "{name}"
        );
    }
    // A session no row has is not connected.
    let e = deck.data_of("local", "nope").unwrap_err();
    assert_eq!(e, "nope on local is not in the session list");
}

/// Each session action runs against the connection of the session it
/// names, with its guard: success, the guard's refusal, and an agent's
/// notice naming the session; the shown session stays.
#[test]
fn background_connections_take_session_actions() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.inject(vec![Update::Synced, line(json!({"type": "agent_start"}))]);
    let before = deck.data();
    // Connected, then synced with a run going.
    deck.data_of("local", "s2").unwrap();
    deck.inject_to(
        "local",
        "s2",
        vec![
            Update::Window {
                frames: Vec::new(),
                from: 0,
            },
            Update::Synced,
            scanned(vec![], &[], true),
            line(json!({"type": "agent_start"})),
        ],
    );
    let d = deck.data_of("local", "s2").unwrap();
    assert_eq!(d["actions"]["abort"]["enabled"], true, "{d:#}");
    // The shown session's guard says what it says for s1.
    assert_eq!(deck.data()["actions"], before["actions"]);
    deck.act_as(
        "lead",
        json!({"name": "abort", "host": "local", "id": "s2"}),
    )
    .unwrap();
    let aborts: Vec<SessionRef> = fake.log(|l| {
        l.writes
            .iter()
            .filter(|(_, v)| v["type"] == "abort")
            .map(|(s, _)| s.clone())
            .collect()
    });
    assert_eq!(aborts, vec![SessionRef::new("local", "s2")]);
    let d = deck.data();
    assert_eq!(
        d["deck"]["notices"][0]["text"],
        "lead: interrupted s2 on local"
    );
    assert_eq!(d["session"]["id"], "s1");
    assert_eq!(d["current"]["items"], before["current"]["items"]);
    // Its guard refuses what s2 does not take: a model it does not offer
    // (none offered: the live path refuses it as for the shown session).
    for a in [
        json!({"name": "set_model", "host": "local", "id": "s2", "value": "nope/x"}),
        json!({"name": "answer_dialog", "host": "local", "id": "s2",
            "request_id": "none", "answer": {"confirmed": true}}),
        json!({"name": "cancel_outbox", "host": "local", "id": "s2", "key": "k"}),
    ] {
        let e = deck.act(a.clone()).unwrap_err();
        assert!(!e.contains("not the open session"), "{a}: {e}");
    }
    // A send_rpc goes to s2.
    deck.act(json!({"name": "send_rpc", "host": "local", "id": "s2",
        "rpc": {"type": "get_state"}}))
        .unwrap();
    assert!(fake.log(|l| {
        l.writes
            .iter()
            .any(|(s, v)| s.id == "s2" && v["type"] == "get_state")
    }));
    assert_eq!(deck.data()["session"]["id"], "s1");
}

/// Showing a session connected in the background only moves it: no new
/// driver; the session shown before stays connected in the background.
#[test]
fn showing_a_background_session_promotes_its_connection() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.data_of("local", "s2").unwrap();
    let attaches = fake.log(|l| l.attaches.len());
    deck.act(json!({"name": "open_session", "host": "local", "id": "s2"}))
        .unwrap();
    let d = deck.wait_data("s2 shown", |d| d["session"]["id"] == "s2");
    assert_eq!(d["session"]["open"], true);
    assert_eq!(fake.log(|l| l.attaches.len()), attaches);
    assert_eq!(deck.background(), vec![SessionRef::new("local", "s1")]);
    assert_eq!(deck.driver_session(), Some(SessionRef::new("local", "s2")));
}

/// A background connection nothing names goes after its idle time; one a
/// subscription names stays.
#[test]
fn idle_background_connections_go() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.data_of("local", "s2").unwrap();
    let rx = deck.h.subscribe_to(Some(SessionRef::new("local", "s2")));
    std::thread::sleep(super::conns::BACKGROUND_IDLE * 2);
    assert_eq!(deck.background(), vec![SessionRef::new("local", "s2")]);
    drop(rx);
    // The subscription's end is seen on the next publish.
    deck.inject(vec![line(json!({"type": "agent_start"}))]);
    wait_for("the idle connection to go", || deck.background().is_empty());
    assert_eq!(deck.data()["session"]["id"], "s1");
}

/// A subscription naming a session is a display of its own beside the
/// shown one: patches, its header, and the actions of a display.
#[test]
fn a_named_subscription_displays_its_session() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    let view = |host: &str, id: &str, view: &str| json!({"name": "set_view", "host": host, "id": id, "view": view});
    // Not displayed: refused.
    deck.data_of("local", "s2").unwrap();
    assert!(deck.act(view("local", "s2", "transcript")).is_err());
    let mut rx = deck.h.subscribe_to(Some(SessionRef::new("local", "s2")));
    let Some(Event::Snapshot {
        mut data, header, ..
    }) = futures::executor::block_on(futures::StreamExt::next(&mut rx))
    else {
        panic!("a snapshot first")
    };
    assert_eq!(header.session, Some(SessionRef::new("local", "s2")));
    assert_eq!(data["session"]["id"], "s2");
    assert_ne!(data["actions"]["set_view"]["enabled"], false);
    deck.act(view("local", "s2", "transcript")).unwrap();
    // Every line comes as a patch of its rows.
    deck.inject_to(
        "local",
        "s2",
        vec![line(json!({"type": "message_end", "message":
            {"role": "user", "content": "only in s2"}}))],
    );
    wait_for("the row", || {
        while let Ok(e) = rx.try_recv() {
            let Event::Patch { ops, header, .. } = e else {
                panic!("one snapshot")
            };
            assert_eq!(header.session, Some(SessionRef::new("local", "s2")));
            for op in &ops {
                patch::apply(&mut data, op).unwrap();
            }
        }
        data["current"]["items"].to_string().contains("only in s2")
    });
    let shown = deck.data();
    assert_eq!(shown["session"]["id"], "s1");
    assert!(!shown.to_string().contains("only in s2"));
}

/// At most `MAX_BACKGROUND` background connections: the least recently
/// used go first.
#[test]
fn background_connections_are_capped() {
    let fake = Fake::new();
    let n = super::conns::MAX_BACKGROUND + 2;
    for i in 0..n {
        fake.put_row(
            json!({"id": format!("b{i:02}"), "host": "local", "state": "running",
            "started_at": "2020-01-01T00:00:00Z", "cmd": ["pi", "--mode", "rpc"]}),
        );
    }
    let deck = Deck::new(&fake);
    deck.show_all();
    deck.open("local", "s1");
    // Connected one after the other at once (a read waits for each).
    for i in 0..n {
        let s = SessionRef::new("local", format!("b{i:02}"));
        deck.h.with(move |e| e.connect(&s)).unwrap();
        std::thread::sleep(Duration::from_millis(2));
    }
    let bg = deck.background();
    assert_eq!(bg.len(), super::conns::MAX_BACKGROUND);
    // The first two went.
    assert_eq!(bg[0].id, "b02");
}

/// A dialog in a background session makes its row need attention.
#[test]
fn a_dialog_in_a_background_session_needs_attention() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.data_of("local", "s2").unwrap();
    deck.inject_to(
        "local",
        "s2",
        vec![
            Update::Window {
                frames: Vec::new(),
                from: 0,
            },
            Update::Synced,
            scanned(vec![], &[], true),
            line(json!({"type": "agent_start"})),
            dialog_request("q", "confirm", json!({})),
        ],
    );
    let d = deck.wait_data("attention", |d| {
        row(d, "local", "s2")["needs_attention"] == true
    });
    assert_eq!(d["session"]["needs_attention"], false);
    assert_eq!(d["session"]["id"], "s1");
}

/// A background session that ends while connected is dropped.
#[test]
fn an_ended_background_session_is_dropped() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.data_of("local", "s2").unwrap();
    assert_eq!(deck.background().len(), 1);
    deck.inject_to(
        "local",
        "s2",
        vec![Update::State(ConnState::Exited(SessionStatus {
            state: SessionState::Stopped("exited".into()),
            exit_code: Some(0),
            output_bytes: 0,
        }))],
    );
    assert!(deck.background().is_empty());
    assert_eq!(deck.data()["session"]["id"], "s1");
}

/// Tests acting on the shown session's connection directly.
impl Engine {
    fn shown_ref_for_test(&self) -> SessionRef {
        self.shown.clone().expect("a shown session")
    }
    fn apply_shown(&mut self, updates: Vec<Update>) {
        let s = self.shown_ref_for_test();
        self.apply_updates(&s, updates);
    }
    fn close_shown(&mut self) {
        let s = self.shown_ref_for_test();
        self.close_driver(&s);
    }
    fn prepend_shown(&mut self, frames: Vec<crate::framing::Frame>, from: u64) {
        let s = self.shown_ref_for_test();
        self.prepend_history(&s, frames, from);
    }
    fn answer_shown(&mut self, request_id: String, answer: Answer, reply: Reply) {
        let s = self.shown_ref_for_test();
        self.answer_dialog(&s, request_id, answer, reply);
    }
}

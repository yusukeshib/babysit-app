//! Opening a deck session without lost or duplicated events.
//!
//! 1. `status` gives the output size O.
//! 2. Attach from O; every byte read advances the offset. Alongside, the
//!    last [`crate::tail::TRANSCRIPT_STEP_BYTES`] before O are read as a
//!    read-only transcript reads them ([`crate::tail::TRANSCRIPT_SKIP`],
//!    only when the host's babysit can leave those lines out): the engine
//!    shows them until the snapshot comes ([`Update::Preview`], sent only
//!    while not synced).
//! 3. Send `get_state` and `get_messages`. Lines read before a
//!    `get_messages` response are dropped (the snapshot already contains
//!    them); the transcript is rebuilt from its messages; every later line is
//!    applied. Until that response arrives, every attach sends the two again
//!    (the first ones may have been lost with the attachment). An answer
//!    without messages does not sync: they are sent again, and the driver
//!    gives up after [`SYNC_ATTEMPTS`] such answers.
//!    A watchdog guards every attachment: when none of the commands it
//!    started with (these, or a later attachment's probe, step 6) is
//!    answered within [`SYNC_TIMEOUT`] (the input can get lost on its way
//!    to pi), they are sent again on the same attachment; when that goes
//!    unanswered for [`REATTACH_TIMEOUT`] too, the driver attaches again
//!    (step 6).
//! 4. The snapshot has no extension dialogs, and pi may still wait for one
//!    it asked before we synced. Meanwhile the output before O is read
//!    backwards in growing chunks (`babysit log`, read-only, alongside the
//!    attach; [`scan_before`]) until it holds [`DIALOG_SCAN_BYTES`] of lines
//!    other than command responses (one `get_messages` response holds the
//!    whole conversation, megabytes, and every client's open adds one), at
//!    most [`DIALOG_SCAN_MAX_BYTES`]. What it, the lines dropped before the
//!    snapshot and the lines after it until then say about dialogs
//!    ([`scan_dialogs`]) follows the snapshot as [`Update::Dialogs`]: a
//!    dialog asked in a run is resolved once that run settles. pi does not
//!    say when another client answered a dialog outside a run, so such a
//!    dialog shows as pending until it times out, is answered here or the
//!    session ends. (The engine also keeps the dialogs a session left
//!    pending, see [`DialogScan::restore`].)
//! 5. A `message_update` for a run already streaming creates a placeholder
//!    (see the reducer).
//! 6. When the attach ends while the session still runs, attach again from
//!    the current offset, sooner after progress and backing off while
//!    attaches end without output. A later attachment starts with a
//!    `get_state` probe, and counts as working once it read something; an
//!    outage is reported once ([`Link`]). The pauses before attaching again
//!    (and between tries of the first `status`, which is asked for as long
//!    as the driver runs) end early when the engine's [`Wake`] says the
//!    network may work again. When the session stopped, or the
//!    engine says it ended ([`EndSignal`]), read the rest of its output
//!    ([`read_rest`]) and report it. When its output is shorter than the
//!    offset (it restarted), sync again from a snapshot.
//!
//! A transcript synced before (kept by the engine when it switched away)
//! resumes instead ([`Start::resume`]): attach from the offset after its
//! last applied line, without `status` and without a snapshot, and apply
//! every line from there (its dialogs are in the transcript already),
//! reporting [`Update::Resumed`] once the attachment read something. A
//! `status` running alongside checks the offset: when the output is shorter
//! (restarted) or more than [`MAX_CATCH_UP`] bytes longer, the driver syncs
//! from a snapshot at the end instead, as on a first open (steps 3 and 4).
//!
//! Commands ([`Command`]) are written only while attached; their reply says
//! whether the write succeeded. A command that arrives while not attached is
//! refused, never queued for a later attachment. (The engine's outbox sends
//! prompts and dialog answers with `babysit send --key` instead, without an
//! attachment; it falls back to these commands where babysit has no keyed
//! send. The responses to what it sends come through here: see
//! [`SyncState::expect_response`].)
//!
//! [`SyncState`] is the pure part; [`run_session`] drives it over a
//! [`Transport`].

use std::cell::RefCell;
use std::collections::HashSet;
use std::future::Future;
use std::hash::{BuildHasher as _, Hasher as _};
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use anyhow::{Context as _, Result};
use futures::channel::mpsc::{TryRecvError, UnboundedReceiver, UnboundedSender};
use futures::channel::oneshot;
use futures::future::{FutureExt as _, LocalBoxFuture};
use futures::{AsyncReadExt as _, AsyncWriteExt, StreamExt, pin_mut};
use serde_json::Value;

use crate::framing::{Frame, Framer};
use crate::pi::reducer::{DialogScan, NoticeLevel, Transcript, apply, dialog_mark, scan_dialogs};
use crate::pi::rpc::{Kind, Line, command};
use crate::tail::{
    Earlier, TRANSCRIPT_SKIP, TRANSCRIPT_STEP_BYTES, finish_log, open_log, read_earlier,
    read_earlier_filtered,
};
use crate::transport::{LogFilter, SessionRef, SessionState, SessionStatus, Transport};
use crate::wake::Wake;

/// The connection to the open session, as reported by the driver.
#[derive(Debug, Clone, PartialEq)]
pub enum ConnState {
    /// Checking the session and attaching, before the snapshot arrived.
    Connecting,
    /// Attached again after a reconnect, and the attachment works (the
    /// first sync is reported by [`Update::Reset`]).
    Live,
    /// The attachment ended while the session runs; attaching again from
    /// `offset`.
    Reconnecting { offset: u64 },
    /// The session is no longer running.
    Exited(SessionStatus),
    /// The driver gave up (an attach or a log could not start, or the
    /// snapshot failed again and again). A failing `status` is asked
    /// again, never given up on.
    Error(String),
}

/// What the driver reports to the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    /// Rebuild the transcript from a `get_messages` snapshot. The
    /// connection is live from here on.
    Reset {
        messages: Vec<Value>,
    },
    /// Dialogs asked before the snapshot that pi may still wait for (see
    /// step 4 above; sent once, possibly empty); added unless the
    /// transcript shows them already.
    Dialogs(DialogScan),
    /// A line to apply after sync.
    Line(Line),
    /// A read-only transcript's line as read (a [`crate::framing::Frame`]'s
    /// bytes, from offset `start` of the output to `end`, after its LF),
    /// parsed when applied; the engine keeps the bytes to rebuild the
    /// transcript when earlier output is loaded, and its mirror reads on
    /// from `end`.
    Frame {
        bytes: Vec<u8>,
        start: u64,
        end: u64,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
    /// The connection state changed.
    State(ConnState),
    /// Stream offset after the bytes behind the preceding updates.
    Offset(u64),
    /// A read-only view started reading at byte `start` of `output_bytes`
    /// (see [`crate::tail`]). The connection is live from here on.
    Tail {
        start: u64,
        output_bytes: u64,
    },
    /// A plain-text line of a process's Log view (escapes stripped).
    LogLine(String),
    /// Attached again to resume a transcript synced before (see
    /// [`Start::resume`]), and the attachment works: it continues with the
    /// lines from its offset. The connection is live from here on.
    Resumed,
    /// The output's lines before the attach of a first open (the last
    /// [`crate::tail::TRANSCRIPT_STEP_BYTES`], leaving out
    /// [`crate::tail::TRANSCRIPT_SKIP`]; reading from byte `from`, 0 for
    /// the output's start), read alongside it (step 2): the engine shows
    /// them, replayed as a read-only transcript, until the snapshot comes.
    /// Sent only before the transcript is synced, only when the host's
    /// babysit leaves those lines out (0.30.0; plain, the window can hold
    /// megabytes of `get_messages` responses), and never after the driver
    /// sent [`ConnState::Connecting`] again: that drops the preview (the
    /// engine drops one it shows, the driver one it still reads), so a
    /// preview belongs to the first sync of a first open. It changes no
    /// transcript ([`Update::apply_to`] ignores it).
    Preview {
        frames: Vec<Frame>,
        from: u64,
    },
}

impl Update {
    /// Applies an update to a transcript. A read-only transcript's line
    /// keys its items from its offset, and a [`Update::Tail`] keys what
    /// comes before the first line from the start of reading (see
    /// [`Transcript::set_source`]), so the keys stay the same when the
    /// transcript is rebuilt with earlier output.
    pub fn apply_to(&self, t: &mut Transcript) {
        match self {
            Update::Reset { messages } => t.reset_from_messages(messages),
            Update::Dialogs(scan) => t.add_open_dialogs(&scan.open),
            Update::Line(line) => apply(t, line),
            Update::Frame { bytes, start, .. } => {
                t.set_source(line_source(*start));
                apply(t, &Line::parse(bytes));
            }
            Update::Notice { level, text } => t.push_notice(*level, text.clone()),
            Update::State(s) => match s {
                ConnState::Connecting => {}
                ConnState::Live => t.push_notice(NoticeLevel::Info, "reconnected"),
                ConnState::Reconnecting { offset } => t.push_notice(
                    NoticeLevel::Warning,
                    format!("connection lost; reconnecting from offset {offset}"),
                ),
                ConnState::Exited(s) => {
                    t.session_ended();
                    t.push_notice(NoticeLevel::Warning, format!("session {}", exit_text(s)));
                }
                ConnState::Error(e) => {
                    t.settle();
                    t.push_notice(NoticeLevel::Error, e.clone());
                }
            },
            Update::Tail { start, .. } => t.set_source(gap_source(*start)),
            // Where reading starts is shown by the view (an `earlier` row),
            // not as a transcript notice.
            Update::Offset(_) | Update::LogLine(_) | Update::Resumed | Update::Preview { .. } => {}
        }
    }
}

/// The key source of the line starting at `offset` (see
/// [`Transcript::set_source`]).
pub fn line_source(offset: u64) -> u64 {
    offset.saturating_mul(2).saturating_add(1)
}

/// The key source of what is applied before the line starting at
/// `offset`, after the lines before it.
pub fn gap_source(offset: u64) -> u64 {
    offset.saturating_mul(2)
}

/// `exited, exit code 0`-style description of a stopped session.
pub fn exit_text(s: &SessionStatus) -> String {
    let state = match &s.state {
        SessionState::Running => "running".to_owned(),
        SessionState::Stopped(s) => s.clone(),
    };
    let code = s
        .exit_code
        .map(|c| format!(", exit code {c}"))
        .unwrap_or_default();
    format!("{state}{code}")
}

/// A pi command for the driver to write, and where to say whether it was
/// written.
#[derive(Debug)]
pub struct Command {
    pub rpc: Value,
    pub reply: Option<oneshot::Sender<Result<(), String>>>,
}

impl Command {
    /// A command and the receiver of its result.
    pub fn new(rpc: Value) -> (Self, oneshot::Receiver<Result<(), String>>) {
        let (tx, rx) = oneshot::channel();
        (
            Self {
                rpc,
                reply: Some(tx),
            },
            rx,
        )
    }

    fn answer(mut self, result: Result<(), String>) {
        if let Some(tx) = self.reply.take() {
            let _ = tx.send(result);
        }
    }
}

/// Told by the engine that the session's list row no longer runs (e.g. it
/// is `dead`: its owner died, while `babysit status` still says running).
/// The driver then stops waiting for output and reports
/// [`ConnState::Exited`] with this status. A dropped sender means nothing.
pub type EndSignal = oneshot::Receiver<SessionStatus>;

/// The status an [`EndSignal`] delivers; pending forever when its sender is
/// dropped without sending.
pub(crate) async fn ended(end: EndSignal) -> SessionStatus {
    match end.await {
        Ok(s) => s,
        Err(_) => futures::future::pending().await,
    }
}

/// A prefix for command ids that no other client uses: responses are
/// matched by id, and every client of a session sees every response.
pub(crate) fn client_prefix() -> String {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u32(std::process::id());
    format!("babysit-app-{:08x}", h.finish() as u32)
}

/// Command ids and the sync phase.
#[derive(Debug, Clone)]
pub struct SyncState {
    prefix: String,
    /// The next generated id is `<prefix>-<next_id>`; every one below it
    /// was ours (see [`SyncState::is_ours`]).
    next_id: u64,
    /// Ids our callers gave their commands, until answered.
    given: HashSet<String>,
    /// Ids of the `get_messages` sent before the sync.
    messages_ids: HashSet<String>,
    synced: bool,
    /// Why a `get_messages` answer brought no snapshot, until the driver
    /// takes it ([`SyncState::take_sync_failure`]).
    sync_failure: Option<String>,
    /// Ids of the commands written when the current attachment started
    /// while none of them has been answered (see
    /// [`SyncState::sync_answered`]).
    unanswered: HashSet<String>,
    /// One of the commands written when the current attachment started
    /// was answered: pi reads what this attachment writes.
    answered: bool,
    /// The status line's `get_session_stats` and `get_state` refreshes.
    stats_refresh: Refresh,
    state_refresh: Refresh,
    /// Lines dropped before the snapshot (for diagnostics and tests).
    pub dropped: u64,
    /// Long responses to other clients skipped without parsing them (see
    /// [`SyncState::on_frame`]).
    pub skipped: u64,
    /// What of the lines read before the open dialogs were reported decides
    /// which dialogs are open ([`dialog_mark`]): those dropped before the
    /// snapshot and those after it.
    presync: Vec<Line>,
    /// The same of the output before O, once read (see step 4).
    window: Option<Vec<Line>>,
    /// pi's `isStreaming` in the last answer to our `get_state` before the
    /// sync: whether a run was active at the snapshot.
    streaming: bool,
    /// The open dialogs were reported.
    dialogs_done: bool,
}

/// One kind of status line refresh (see [`SyncState::take_refresh`]).
#[derive(Debug, Clone, Default)]
struct Refresh {
    /// The id of the command asked and not answered yet.
    outstanding: Option<String>,
    /// Something made the status line need it since it was last asked.
    wanted: bool,
}

impl Refresh {
    fn due(&self) -> bool {
        self.wanted && self.outstanding.is_none()
    }

    fn sent(&mut self, id: String) {
        self.wanted = false;
        self.outstanding = Some(id);
    }
}

impl Default for SyncState {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncState {
    /// Command ids are `<prefix>-<n>` with a random per-client prefix.
    pub fn new() -> Self {
        Self::with_prefix(client_prefix())
    }

    pub fn with_prefix(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            next_id: 1,
            given: HashSet::new(),
            messages_ids: HashSet::new(),
            synced: false,
            sync_failure: None,
            unanswered: HashSet::new(),
            answered: false,
            stats_refresh: Refresh::default(),
            state_refresh: Refresh::default(),
            dropped: 0,
            skipped: 0,
            presync: Vec::new(),
            window: None,
            streaming: false,
            dialogs_done: false,
        }
    }

    /// The output before O was read: its [`dialog_mark`]s, in order
    /// (`None`: it could not be). Returns the open dialogs when they are
    /// due now (see [`Self::open_dialogs`]).
    pub fn window_read(&mut self, marks: Option<Vec<Line>>) -> Option<Update> {
        self.window = Some(marks.unwrap_or_default());
        self.open_dialogs()
    }

    /// The dialogs asked before the snapshot that pi may still wait for
    /// (possibly none), once synced and the output before O was read: once,
    /// `None` before and after.
    pub fn open_dialogs(&mut self) -> Option<Update> {
        if !self.synced || self.dialogs_done {
            return None;
        }
        let window = self.window.take()?;
        self.dialogs_done = true;
        let presync = std::mem::take(&mut self.presync);
        Some(Update::Dialogs(scan_dialogs(
            window.iter().chain(&presync),
            self.streaming,
        )))
    }

    pub fn is_synced(&self) -> bool {
        self.synced
    }

    /// The transcript these ids belong to was synced before and continues
    /// from where it stopped: every line is applied, and its dialogs are
    /// in it already.
    pub fn resume(&mut self) {
        self.synced = true;
        self.dialogs_done = true;
        self.presync = Vec::new();
        self.window = None;
    }

    /// The stream position moved where the transcript does not continue:
    /// sync again from a `get_messages` snapshot, and find the dialogs
    /// still open from the output before the new position (step 4).
    pub fn resync(&mut self) {
        self.synced = false;
        self.sync_failure = None;
        self.presync = Vec::new();
        self.window = None;
        self.streaming = false;
        self.dialogs_done = false;
    }

    /// A new attachment: what was written on the previous one says nothing
    /// about this one, and its answers may never come.
    pub fn attached(&mut self) {
        self.unanswered.clear();
        self.answered = false;
        self.stats_refresh.outstanding = None;
        self.state_refresh.outstanding = None;
    }

    /// A command written when the current attachment started was answered.
    pub fn sync_answered(&self) -> bool {
        self.answered
    }

    /// Why an answer to our `get_messages` brought no snapshot, once: the
    /// driver asks again (the sync stays pending).
    pub fn take_sync_failure(&mut self) -> Option<String> {
        self.sync_failure.take()
    }

    /// Whether a response with `id` answers one of our commands: a
    /// generated `<prefix>-<n>` below the next one, or an id a caller gave
    /// and that was not answered yet. Generated ids need no record, so
    /// nothing grows with the commands sent.
    fn is_ours(&self, id: &str) -> bool {
        let generated = id
            .strip_prefix(self.prefix.as_str())
            .and_then(|rest| rest.strip_prefix('-'))
            .and_then(|n| n.parse::<u64>().ok())
            .is_some_and(|n| n >= 1 && n < self.next_id);
        generated || self.given.contains(id)
    }

    /// A command with id `id` reaches the session another way (the
    /// engine's outbox sends it with `babysit send --key`): its response is
    /// ours, and applied as such, until it comes.
    pub fn expect_response(&mut self, id: &str) {
        self.given.insert(id.to_owned());
    }

    /// Assigns an id unless the command has one, records it as ours and
    /// returns the JSONL bytes to write.
    pub fn prepare(&mut self, cmd: Value) -> Vec<u8> {
        self.prepare_with_id(cmd).1
    }

    /// [`SyncState::prepare`], and the command's id.
    fn prepare_with_id(&mut self, mut cmd: Value) -> (String, Vec<u8>) {
        let ty = cmd.get("type").and_then(Value::as_str).map(str::to_owned);
        let ty = ty.as_deref();
        let given = cmd.get("id").and_then(Value::as_str).map(str::to_owned);
        let id = if ty == Some("extension_ui_response") {
            // Its id is the request's (pi's), and pi does not answer it:
            // there is nothing of ours to recognise later.
            debug_assert!(
                given.is_some(),
                "extension_ui_response without the request id"
            );
            given.unwrap_or_default()
        } else {
            match given {
                Some(id) => {
                    self.given.insert(id.clone());
                    id
                }
                None => {
                    let id = format!("{}-{}", self.prefix, self.next_id);
                    self.next_id += 1;
                    cmd["id"] = Value::String(id.clone());
                    id
                }
            }
        };
        if ty == Some("get_messages") && !self.synced {
            self.messages_ids.insert(id.clone());
        }
        let mut bytes = serde_json::to_vec(&cmd).expect("serializable");
        bytes.push(b'\n');
        (id, bytes)
    }

    /// `cmd` prepared as one of the commands that start an attachment,
    /// which the watchdog waits for an answer to.
    fn prepare_probe(&mut self, cmd: Value) -> Vec<u8> {
        let (id, bytes) = self.prepare_with_id(cmd);
        if !self.answered {
            self.unanswered.insert(id);
        }
        bytes
    }

    /// Commands to send on every attach until synced (and again when the
    /// watchdog finds them unanswered).
    pub fn sync_commands(&mut self) -> Vec<Vec<u8>> {
        [
            command::get_state(),
            command::get_messages(),
            command::get_session_stats(),
        ]
        .into_iter()
        .map(|cmd| self.prepare_probe(cmd))
        .collect()
    }

    /// Commands sent when a transcript resumes: the state and the session
    /// stats (the status line), which the lines since its offset may not
    /// bring. Never `get_messages`.
    pub fn resume_commands(&mut self) -> Vec<Vec<u8>> {
        vec![
            self.prepare_probe(command::get_state()),
            self.prepare_probe(command::get_session_stats()),
        ]
    }

    /// The command that checks a later attachment after the sync: pi's
    /// answer shows that it reads what this attachment writes.
    pub fn probe_commands(&mut self) -> Vec<Vec<u8>> {
        vec![self.prepare_probe(command::get_state())]
    }

    /// Notes what `update` makes the status line need (see
    /// [`crate::pi::stats`]): the session stats after each assistant
    /// message, and the state too (model, thinking level) once a run
    /// settles. Never on a timer. The commands come from
    /// [`SyncState::take_refresh`].
    pub fn refresh_after(&mut self, update: &Update) {
        let Update::Line(Line::Json(r)) = update else {
            return;
        };
        match &r.kind {
            Kind::MessageEnd(m) if m.role == "assistant" => self.stats_refresh.wanted = true,
            Kind::AgentSettled { .. } => {
                self.state_refresh.wanted = true;
                self.stats_refresh.wanted = true;
            }
            _ => {}
        }
    }

    /// The status line refreshes to write now: at most one of each kind is
    /// outstanding, and one asked for while it was is sent once it is
    /// answered. A catch-up through many assistant messages so asks once
    /// instead of once per message, as only the last answer matters.
    pub fn take_refresh(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if self.state_refresh.due() {
            let (id, bytes) = self.prepare_with_id(command::get_state());
            self.state_refresh.sent(id);
            out.push(bytes);
        }
        if self.stats_refresh.due() {
            let (id, bytes) = self.prepare_with_id(command::get_session_stats());
            self.stats_refresh.sent(id);
            out.push(bytes);
        }
        out
    }

    /// Classifies one framed line read from the session. A long line that
    /// starts as another client's response (a snapshot another window asked
    /// for can be megabytes) is skipped from its first keys, without parsing
    /// it.
    pub fn on_frame(&mut self, bytes: &[u8]) -> Option<Update> {
        if bytes.len() >= BIG_LINE && response_id(bytes).is_some_and(|id| !self.is_ours(id)) {
            self.skipped += 1;
            return None;
        }
        self.on_line(Line::parse(bytes))
    }

    /// Classifies one line read from the session.
    pub fn on_line(&mut self, line: Line) -> Option<Update> {
        if let Line::Json(r) = &line
            && let Kind::Response(resp) = &r.kind
        {
            if let Some(id) = &resp.id
                && self.unanswered.contains(id)
            {
                self.answered = true;
                self.unanswered.clear();
            }
            let ours = resp.id.as_deref().is_some_and(|id| self.is_ours(id));
            if let Some(id) = &resp.id {
                self.given.remove(id);
                for refresh in [&mut self.stats_refresh, &mut self.state_refresh] {
                    if refresh.outstanding.as_ref() == Some(id) {
                        refresh.outstanding = None;
                    }
                }
            }
            match &resp.id {
                Some(_) if !ours => return None, // another client's
                // The first answer to any of our get_messages that brings
                // the messages: the stream position matches its snapshot.
                Some(id) if self.messages_ids.contains(id) && !self.synced => {
                    let messages = resp
                        .data
                        .as_ref()
                        .and_then(|d| d.get("messages"))
                        .and_then(Value::as_array)
                        .filter(|_| resp.success)
                        .cloned();
                    let Some(messages) = messages else {
                        // Not synced: the lines stay dropped, and the
                        // driver asks again.
                        self.messages_ids.remove(id);
                        self.sync_failure = Some(
                            resp.error
                                .clone()
                                .unwrap_or_else(|| "no messages in response".into()),
                        );
                        return None;
                    };
                    self.synced = true;
                    self.messages_ids.clear();
                    return Some(Update::Reset { messages });
                }
                // Our own responses (get_state) apply even before sync.
                Some(_) => {
                    if !self.synced
                        && resp.command.as_deref() == Some("get_state")
                        && let Some(s) = resp
                            .data
                            .as_ref()
                            .and_then(|d| d.get("isStreaming"))
                            .and_then(Value::as_bool)
                    {
                        self.streaming = s;
                    }
                    return Some(Update::Line(line));
                }
                None => {}
            }
        }
        // Until the open dialogs are reported, what decides them is kept.
        if !self.dialogs_done
            && let Some(mark) = dialog_mark(&line)
        {
            self.presync.push(mark);
        }
        if self.synced {
            Some(Update::Line(line))
        } else {
            self.dropped += 1;
            None
        }
    }
}

/// How much of the output before O is read for dialogs pi may still wait
/// for (step 4), not counting command responses: reading stops at the
/// first line boundary past this much of other lines. A dialog that waits
/// blocks its run, so little output follows it.
pub const DIALOG_SCAN_BYTES: u64 = 128 * 1024;

/// The most of the output before O read for dialogs, responses included.
pub const DIALOG_SCAN_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// The first chunk read backwards for dialogs; each next one is twice as
/// large, up to [`DIALOG_SCAN_MAX_CHUNK`].
const DIALOG_SCAN_CHUNK: u64 = 64 * 1024;
const DIALOG_SCAN_MAX_CHUNK: u64 = 4 * 1024 * 1024;

/// The lines the dialog scan leaves out ([`crate::transport::LogFilter::skip`]):
/// command responses, which it ignores (a `get_messages` response holds
/// the whole conversation), and `agent_end` and `turn_end`, which say
/// nothing about dialogs (`agent_settled` ends a run).
pub const DIALOG_SCAN_SKIP: &[&str] = &["type=response", "type=agent_end", "type=turn_end"];

/// The [`dialog_mark`]s of the output before `until` (step 4), in order:
/// read backwards in chunks, each reading the whole lines that start in it
/// but those [`DIALOG_SCAN_SKIP`] leaves out (when the host's babysit
/// can), until [`DIALOG_SCAN_BYTES`] of lines other than command responses
/// (`type: "response"`) were read, about [`DIALOG_SCAN_MAX_BYTES`] of
/// output in all was covered (counting the lines left out), or the output's
/// start.
pub async fn scan_before<T: Transport>(
    transport: &T,
    session: &SessionRef,
    until: u64,
) -> Result<Vec<Line>> {
    // Newest first.
    let mut chunks: Vec<Vec<Line>> = Vec::new();
    let mut until = until;
    let mut counted = 0u64;
    let mut read = 0u64;
    let mut step = DIALOG_SCAN_CHUNK;
    while until > 0 && counted < DIALOG_SCAN_BYTES && read < DIALOG_SCAN_MAX_BYTES {
        let from = until.saturating_sub(step);
        let earlier = read_earlier(transport, session, from, until, DIALOG_SCAN_SKIP).await?;
        read += earlier.read;
        let mut marks = Vec::new();
        for f in &earlier.frames {
            // A response is told from its first keys, without parsing it.
            if response_id(&f.bytes).is_some() {
                continue;
            }
            let line = Line::parse(&f.bytes);
            if !matches!(&line, Line::Json(r) if matches!(r.kind, Kind::Response(_))) {
                counted += f.bytes.len() as u64;
            }
            marks.extend(dialog_mark(&line));
        }
        chunks.push(marks);
        // A chunk inside one long line has no line of its own: the next
        // one reads that line whole.
        until = earlier.first_line.unwrap_or(from);
        step = (step * 2).min(DIALOG_SCAN_MAX_CHUNK);
    }
    Ok(chunks.into_iter().rev().flatten().collect())
}

/// Lines at least this long are checked for another client's response
/// before they are parsed (see [`SyncState::on_frame`]).
const BIG_LINE: usize = 64 * 1024;

/// The `id` of a line that starts as a pi response (`{"id":"...",
/// "type":"response",...`), read from the keys with plain values before
/// its first nested value (pi writes `id` and `type` first). `None` when
/// those keys do not say so, or an escape would need decoding: the line is
/// then parsed.
fn response_id(bytes: &[u8]) -> Option<&str> {
    /// How far into the line the keys are looked for.
    const HEAD: usize = 1024;
    fn ws(head: &[u8], i: &mut usize) {
        while head.get(*i).is_some_and(u8::is_ascii_whitespace) {
            *i += 1;
        }
    }
    /// A JSON string without escapes, after its opening quote.
    fn string<'a>(head: &'a [u8], i: &mut usize) -> Option<&'a [u8]> {
        let start = *i;
        loop {
            match head.get(*i)? {
                b'"' => break,
                b'\\' => return None,
                _ => *i += 1,
            }
        }
        let s = &head[start..*i];
        *i += 1;
        Some(s)
    }
    let head = &bytes[..bytes.len().min(HEAD)];
    let mut i = 0;
    let (mut id, mut response) = (None, false);
    ws(head, &mut i);
    (head.get(i) == Some(&b'{')).then_some(())?;
    i += 1;
    loop {
        ws(head, &mut i);
        (head.get(i) == Some(&b'"')).then_some(())?;
        i += 1;
        let key = string(head, &mut i)?;
        ws(head, &mut i);
        (head.get(i) == Some(&b':')).then_some(())?;
        i += 1;
        ws(head, &mut i);
        match head.get(i)? {
            b'"' => {
                i += 1;
                let value = string(head, &mut i)?;
                match key {
                    b"id" => id = Some(value),
                    b"type" => response = value == b"response",
                    _ => {}
                }
            }
            // A nested value: the keys of interest come before it.
            b'{' | b'[' => break,
            // A number, true, false or null.
            _ => {
                while !matches!(head.get(i)?, b',' | b'}') {
                    i += 1;
                }
            }
        }
        if response && id.is_some() {
            break;
        }
        ws(head, &mut i);
        match head.get(i)? {
            b',' => i += 1,
            _ => break,
        }
    }
    if !response {
        return None;
    }
    std::str::from_utf8(id?).ok()
}

/// How long the commands an attachment starts with may go unanswered
/// before they are written again on it.
/// (Long in unit tests, whose fake attachments never answer; the watchdog's
/// own tests set their timing.)
pub(crate) const SYNC_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(3600)
} else {
    APP_SYNC_TIMEOUT
};
/// [`SYNC_TIMEOUT`] in the app.
const APP_SYNC_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long the commands written again may go unanswered before the driver
/// attaches again: longer than [`SYNC_TIMEOUT`], so a network whose round
/// trip takes a few seconds still proves its attachment instead of
/// replacing it again and again (a connection that is gone the transport's
/// keepalive ends).
const REATTACH_TIMEOUT: Duration = Duration::from_secs(6);

/// A resumed transcript catches up from its offset while at most this much
/// output came after it; with more, a snapshot is cheaper.
pub const MAX_CATCH_UP: u64 = 8 * 1024 * 1024;

/// A driver's timers: real ones, or a test's.
#[derive(Clone)]
pub(crate) struct Timing {
    sleep: Rc<dyn Fn(Duration) -> LocalBoxFuture<'static, ()>>,
    /// See [`SYNC_TIMEOUT`].
    sync_timeout: Duration,
    /// See [`REATTACH_TIMEOUT`].
    reattach_timeout: Duration,
    /// Ends the pauses before trying again after a failure ([`Self::retry`]).
    wake: Wake,
}

impl Timing {
    pub(crate) fn real(wake: Wake) -> Self {
        Self {
            sleep: Rc::new(|d| {
                async move {
                    async_io::Timer::after(d).await;
                }
                .boxed_local()
            }),
            sync_timeout: SYNC_TIMEOUT,
            reattach_timeout: REATTACH_TIMEOUT,
            wake,
        }
    }

    pub(crate) fn sleep(&self, d: Duration) -> LocalBoxFuture<'static, ()> {
        (self.sleep)(d)
    }

    /// The pause before trying again after a failure: `d`, or less when
    /// the wake says the network may work again meanwhile (after this
    /// call).
    pub(crate) fn retry(&self, d: Duration) -> LocalBoxFuture<'static, ()> {
        let woken = self.wake.listen();
        let timer = self.sleep(d);
        async move {
            futures::future::select(timer, woken).await;
        }
        .boxed_local()
    }
}

/// How [`run_session_from`] starts.
#[derive(Debug, Clone, Default)]
pub struct Start {
    /// Command ids and the sync phase. Shared with the caller, which keeps
    /// them with its transcript to resume it later.
    pub sync: Rc<RefCell<SyncState>>,
    /// Resume a transcript synced before: every line before this offset
    /// (the start of a line) is applied to it, and none after. `None`: open
    /// from `status` and a snapshot.
    pub resume: Option<u64>,
}

/// The first pause before the first `status` is asked again, doubling to
/// [`RETRY_MAX`].
const STATUS_RETRY: Duration = Duration::from_secs(1);

/// The first pause before attaching again, after an attach that read
/// something.
pub(crate) const RETRY_MIN: Duration = Duration::from_millis(300);
/// The longest pause between attaches that read nothing (and between
/// tries of the first `status`): short, so the session connects again
/// within the half minute a train stands in a station.
pub(crate) const RETRY_MAX: Duration = Duration::from_secs(5);

/// The next pause before reconnecting: short after progress, doubling (up
/// to [`RETRY_MAX`]) while connections end without output.
pub(crate) fn next_delay(previous: Duration, progressed: bool) -> Duration {
    if progressed {
        RETRY_MIN
    } else {
        (previous * 2).clamp(RETRY_MIN, RETRY_MAX)
    }
}

/// The first `status` of a session, asked again for as long as the driver
/// runs (the session is open): from [`STATUS_RETRY`], doubling to
/// [`RETRY_MAX`], sooner when the wake says the network may work again.
/// The first failure is reported as a notice, not every one.
pub(crate) async fn status_with_retries<T: Transport>(
    transport: &T,
    session: &SessionRef,
    updates: &UnboundedSender<Update>,
    timing: &Timing,
) -> SessionStatus {
    let mut delay = STATUS_RETRY;
    let mut told = false;
    loop {
        match transport.status(session).await {
            Ok(s) => return s,
            Err(e) => {
                if !std::mem::replace(&mut told, true) {
                    let _ = updates.unbounded_send(Update::Notice {
                        level: NoticeLevel::Warning,
                        text: format!("status failed, retrying: {e:#}"),
                    });
                }
                timing.retry(delay).await;
                delay = (delay * 2).min(RETRY_MAX);
            }
        }
    }
}

/// Drives one session until `commands` closes or the session stops (or
/// `end` says it ended).
///
/// Commands from `commands` are written to the session (ids assigned by
/// [`SyncState::prepare`]); updates go to `updates`. Connection changes are
/// reported as [`Update::State`]; an error is also reported as
/// [`ConnState::Error`].
pub async fn run_session<T: Transport>(
    transport: &T,
    session: SessionRef,
    commands: UnboundedReceiver<Command>,
    end: EndSignal,
    updates: UnboundedSender<Update>,
) -> Result<()> {
    let start = Start::default();
    let wake = Wake::default();
    run_session_from(transport, session, start, commands, end, updates, wake).await
}

/// [`run_session`], resuming a transcript synced before when `start` says
/// so; `wake` ends the pauses before trying again after a failure (see
/// [`crate::wake`]).
pub async fn run_session_from<T: Transport>(
    transport: &T,
    session: SessionRef,
    start: Start,
    commands: UnboundedReceiver<Command>,
    end: EndSignal,
    updates: UnboundedSender<Update>,
    wake: Wake,
) -> Result<()> {
    let timing = Timing::real(wake);
    let result = drive(transport, session, start, commands, end, &updates, &timing).await;
    if let Err(e) = &result {
        let _ = updates.unbounded_send(Update::State(ConnState::Error(format!("{e:#}"))));
    }
    result
}

/// Refuses every command waiting in `commands`; false when it is closed.
fn refuse_waiting(commands: &mut UnboundedReceiver<Command>) -> bool {
    loop {
        match commands.try_recv() {
            Ok(c) => c.answer(Err("not connected: not sent".into())),
            Err(TryRecvError::Closed) => return false,
            Err(TryRecvError::Empty) => return true,
        }
    }
}

// -- Step 6, shared by both drivers ------------------------------------
//
// The deck driver ([`drive`]) and the read-only one ([`crate::tail`])
// differ in what they read with and how they apply what they read; how a
// stream's end is reported, how they pause before the next one and how a
// session's end is read to its last byte is the same.

/// What the engine was last told about a driver's connection, and the
/// pause before the next stream.
pub(crate) struct Link {
    /// The engine shows the connection as live (after a snapshot, a resume,
    /// a read-only start or [`ConnState::Live`]), and no outage was
    /// reported since.
    live: bool,
    /// The engine shows [`ConnState::Reconnecting`] (reported, or a kept
    /// transcript shown before its driver resumed it), and no stream has
    /// worked since.
    reconnecting: bool,
    /// A failed `status` was reported in this outage.
    status_failed: bool,
    delay: Duration,
}

impl Link {
    /// A connection the engine shows as connecting, or as reconnecting.
    pub(crate) fn new(reconnecting: bool) -> Self {
        Self {
            live: false,
            reconnecting,
            status_failed: false,
            delay: RETRY_MIN,
        }
    }

    /// The current stream proved to work: it read something. True when the
    /// engine shows an outage, which the caller ends with the update that
    /// fits (and [`Link::set_live`] when that says live).
    pub(crate) fn proved(&mut self) -> bool {
        self.status_failed = false;
        std::mem::take(&mut self.reconnecting)
    }

    /// The engine was told that the connection is live.
    pub(crate) fn set_live(&mut self) {
        self.live = true;
        self.reconnecting = false;
    }

    /// The engine was told that the driver syncs again
    /// ([`ConnState::Connecting`]).
    fn set_connecting(&mut self) {
        self.live = false;
        self.reconnecting = false;
    }

    /// A stream ended while the session runs (its `status` said so, or
    /// failed with `status_error`): reports the outage once, when the
    /// engine showed the connection as live, and the first failed `status`
    /// of the outage. Returns the pause before the next stream:
    /// [`RETRY_MIN`] after progress, backing off to [`RETRY_MAX`] while
    /// streams end without output, at least 2 s after a failed `status`.
    pub(crate) fn lost(
        &mut self,
        offset: u64,
        progressed: bool,
        status_error: Option<&anyhow::Error>,
        send: impl Fn(Update),
    ) -> Duration {
        self.delay = next_delay(self.delay, progressed);
        if self.live {
            self.live = false;
            self.reconnecting = true;
            send(Update::State(ConnState::Reconnecting { offset }));
        }
        let Some(e) = status_error else {
            return self.delay;
        };
        if !self.status_failed {
            self.status_failed = true;
            send(Update::Notice {
                level: NoticeLevel::Warning,
                text: format!("status failed, retrying: {e:#}"),
            });
        }
        self.delay.max(Duration::from_secs(2))
    }
}

/// How a pause between streams ended.
pub(crate) enum Pause {
    Elapsed,
    Closed,
    Ended(SessionStatus),
}

/// Waits `delay` (less when the wake says the network may work again, see
/// [`Timing::retry`]) or until `end` fires, refusing `commands` meanwhile
/// (and ending when they close).
pub(crate) async fn pause(
    delay: Duration,
    timing: &Timing,
    mut commands: Option<&mut UnboundedReceiver<Command>>,
    end: &mut (impl Future<Output = SessionStatus> + Unpin),
) -> Pause {
    let mut timer = timing.retry(delay);
    futures::future::poll_fn(|cx| {
        if let Poll::Ready(s) = end.poll_unpin(cx) {
            return Poll::Ready(Pause::Ended(s));
        }
        if timer.poll_unpin(cx).is_ready() {
            return Poll::Ready(Pause::Elapsed);
        }
        if let Some(commands) = commands.as_deref_mut() {
            while let Poll::Ready(c) = commands.poll_next_unpin(cx) {
                match c {
                    Some(c) => c.answer(Err("not connected: not sent".into())),
                    None => return Poll::Ready(Pause::Closed),
                }
            }
        }
        Poll::Pending
    })
    .await
}

/// Reads the session's output from `since` to its current end without
/// following (`babysit log`, read-only, leaving out what `filter` says
/// when the host's babysit can: see [`crate::tail::open_log`]), handing
/// each chunk to `each`; false from `each` stops reading (the view went
/// away) and is returned. Fails when the output could not be read whole.
///
/// A session that ended may have output that its stream had not delivered
/// yet: the news of the end (the list row, or `status`) comes on another
/// stream. The drivers read it with this before they report the end.
pub(crate) async fn read_rest<T: Transport>(
    transport: &T,
    session: &SessionRef,
    since: u64,
    filter: &LogFilter,
    mut each: impl FnMut(&[u8]) -> bool,
) -> Result<bool> {
    let mut log = open_log(transport, session, since, false, filter)?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut delivered = false;
    loop {
        match log.stream.reader.read(&mut buf).await {
            Ok(0) => {
                if finish_log(transport, session, &mut log, delivered).await? {
                    return Ok(true);
                }
                // Rejected before any output: the same, plain.
                log = open_log(transport, session, since, false, &LogFilter::default())?;
            }
            Ok(n) => {
                delivered = true;
                if !each(&buf[..n]) {
                    return Ok(false);
                }
            }
            Err(e) => return Err(e).context("reading the output"),
        }
    }
}

/// The session ended with status `s`, after `offset` bytes of its output
/// were read.
pub(crate) fn exited(s: SessionStatus, offset: u64) -> Update {
    Update::State(ConnState::Exited(SessionStatus {
        output_bytes: offset,
        ..s
    }))
}

/// The notice for output after the end that could not be read.
pub(crate) fn rest_unread(e: &anyhow::Error) -> Update {
    Update::Notice {
        level: NoticeLevel::Warning,
        text: format!("the rest of the output could not be read: {e:#}"),
    }
}

// -- The deck driver ----------------------------------------------------

/// What happened while attached.
enum Event {
    Read(std::io::Result<usize>),
    Command(Option<Command>),
    Ended(SessionStatus),
    /// The commands an attachment started with went unanswered for
    /// [`SYNC_TIMEOUT`].
    Unanswered,
    /// The `status` checking a resumed transcript's offset.
    Checked(Result<SessionStatus>),
    /// The output before O was read (step 4): its dialog marks; `None`: it
    /// could not be.
    Scanned(Option<Vec<Line>>),
    /// The last output before O was read for the preview (step 2): its
    /// lines and where reading started; `None`: it could not be.
    Previewed(Option<(Earlier, u64)>),
}

/// Answers to our `get_messages` without a snapshot after which the driver
/// gives up.
const SYNC_ATTEMPTS: u32 = 3;

/// Reads the output before `open_at` for the dialogs pi may still wait
/// for (step 4, [`scan_before`]); `None` when it could not be read.
async fn scan_window<T: Transport>(
    transport: &T,
    session: &SessionRef,
    open_at: u64,
) -> Option<Vec<Line>> {
    match scan_before(transport, session, open_at).await {
        Ok(marks) => Some(marks),
        Err(e) => {
            eprintln!("babysit-app: reading the output before attaching: {e:#}");
            None
        }
    }
}

/// Reads the last [`TRANSCRIPT_STEP_BYTES`] of the output before `open_at`
/// as a read-only transcript would ([`TRANSCRIPT_SKIP`]), for the engine to
/// show until the snapshot comes ([`Update::Preview`]): the lines and where
/// reading started. `None` when there is no output before `open_at`, the
/// host's babysit cannot leave out what a transcript does not show (older
/// than 0.30.0: read plain, the window can hold megabytes of `get_messages`
/// responses, which would compete with the snapshot and make the open
/// slower; see [`read_earlier_filtered`]), or it could not be read (the
/// snapshot still comes).
async fn preview_window<T: Transport>(
    transport: &T,
    session: &SessionRef,
    open_at: u64,
) -> Option<(Earlier, u64)> {
    if open_at == 0 {
        return None;
    }
    let from = open_at.saturating_sub(TRANSCRIPT_STEP_BYTES);
    match read_earlier_filtered(transport, session, from, open_at, TRANSCRIPT_SKIP).await {
        Ok(earlier) => earlier.map(|e| (e, from)),
        Err(e) => {
            eprintln!("babysit-app: reading the output for a preview: {e:#}");
            None
        }
    }
}

/// Writes `lines` and flushes; false when that failed.
async fn write_lines(writer: &mut crate::transport::BoxWriter, lines: &[Vec<u8>]) -> bool {
    for bytes in lines {
        if writer.write_all(bytes).await.is_err() {
            return false;
        }
    }
    writer.flush().await.is_ok()
}

/// What an attachment starts with, and the watchdog waits for an answer
/// to: the sync commands until synced (step 3), the resume commands when a
/// kept transcript resumes, else the probe.
fn start_commands(s: &mut SyncState, resuming: bool) -> Vec<Vec<u8>> {
    if !s.is_synced() {
        s.sync_commands()
    } else if resuming {
        s.resume_commands()
    } else {
        s.probe_commands()
    }
}

/// Applies output read from the session: every complete line through
/// `sync`, then the offset the updates cover. True when a snapshot was
/// among the lines.
fn apply_output(
    sync: &mut SyncState,
    framer: &mut Framer,
    bytes: &[u8],
    send: &impl Fn(Update),
) -> bool {
    let mut reset = false;
    for frame in framer.push(bytes) {
        if let Some(u) = sync.on_frame(&frame.bytes) {
            sync.refresh_after(&u);
            let is_reset = matches!(u, Update::Reset { .. });
            send(u);
            if is_reset {
                reset = true;
                if let Some(d) = sync.open_dialogs() {
                    send(d);
                }
            }
        }
    }
    // After the last complete line: what the updates sent so far cover.
    send(Update::Offset(framer.committed()));
    reset
}

/// The deck session ended with status `s`: applies the output the
/// attachment had not delivered ([`read_rest`]), then reports the end.
async fn end_deck<T: Transport>(
    transport: &T,
    session: &SessionRef,
    s: SessionStatus,
    framer: &mut Framer,
    sync: &RefCell<SyncState>,
    send: &impl Fn(Update),
) {
    let rest = read_rest(
        transport,
        session,
        framer.offset(),
        &LogFilter::default(),
        |bytes| {
            apply_output(&mut sync.borrow_mut(), framer, bytes, send);
            true
        },
    )
    .await;
    if let Err(e) = rest {
        send(rest_unread(&e));
    }
    send(exited(s, framer.offset()));
}

/// Why a resumed transcript cannot continue from `offset` with a session
/// whose `status` is `s`, after reading up to `read`: `None` when it can.
fn resume_refused(s: &SessionStatus, offset: u64, read: u64) -> Option<String> {
    if s.output_bytes < offset {
        Some(format!(
            "the session's output ({} bytes) ends before offset {offset} (it restarted)",
            s.output_bytes
        ))
    } else if s.output_bytes.saturating_sub(read) > MAX_CATCH_UP {
        Some(format!(
            "{} bytes of output since offset {read}",
            s.output_bytes - read
        ))
    } else {
        None
    }
}

async fn drive<T: Transport>(
    transport: &T,
    session: SessionRef,
    start: Start,
    mut commands: UnboundedReceiver<Command>,
    end: EndSignal,
    updates: &UnboundedSender<Update>,
    timing: &Timing,
) -> Result<()> {
    let send = |u: Update| {
        let _ = updates.unbounded_send(u);
    };
    let end = ended(end).fuse();
    pin_mut!(end);
    let Start { sync, resume } = start;
    let mut framer = match resume {
        // The engine shows the transcript as it was; the attach says
        // whether the session still runs.
        Some(offset) => {
            sync.borrow_mut().resume();
            Framer::new(offset)
        }
        None => {
            // The header shows the state (`connecting…`), as for a
            // read-only session; the transcript gets no notice for it.
            send(Update::State(ConnState::Connecting));
            let status = status_with_retries(transport, &session, updates, timing).await;
            if !status.is_running() {
                send(Update::State(ConnState::Exited(status)));
                return Ok(());
            }
            Framer::new(status.output_bytes)
        }
    };
    // Read alongside the attach (and polled only while attached) when
    // syncing from a snapshot.
    let mut scan = resume
        .is_none()
        .then(|| scan_window(transport, &session, framer.offset()).boxed_local());
    // Read alongside the attach on a first open (polled likewise): shown
    // until the snapshot comes.
    let mut preview = resume
        .is_none()
        .then(|| preview_window(transport, &session, framer.offset()).boxed_local());
    // Resuming until an attachment proves to work.
    let mut resuming = resume.is_some();
    // Checks a resumed transcript's offset alongside its first attachment.
    let mut check = resume.map(|offset| (offset, transport.status(&session).boxed_local()));
    // A kept transcript shows as reconnecting until it resumes.
    let mut link = Link::new(resuming);
    // A write failed part way: the next attachment ends that partial line
    // first, so pi reads it as one bad line and the next command whole.
    let mut torn = false;
    let mut sync_failures = 0u32;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        // Commands sent while not attached are refused, not queued.
        if !refuse_waiting(&mut commands) {
            return Ok(()); // the UI closed the session
        }
        let mut att = transport
            .attach(&session, framer.offset())
            .context("attach failed")?;
        let before = framer.offset();
        let mut first = Vec::new();
        if torn {
            first.push(b"\n".to_vec());
        }
        {
            let mut s = sync.borrow_mut();
            s.attached();
            first.extend(start_commands(&mut s, resuming));
        }
        let mut attached = write_lines(&mut att.writer, &first).await;
        torn = !attached;
        // Armed while the commands written here go unanswered (input to
        // the attach can get lost); fires once to write them again (after
        // `sync_timeout`), then to attach again (after `reattach_timeout`
        // more).
        let mut watchdog = attached.then(|| timing.sleep(timing.sync_timeout));
        let mut resent = false;
        // The attachment read something: it works.
        let mut proven = false;
        // Where to sync again from a snapshot, and why.
        let mut resync: Option<(u64, String)> = None;
        // The engine says the session ended.
        let mut ended = None;
        while attached {
            // The watchdog and the check first (output that never pauses
            // must not hold them off), then output before commands: what
            // was read before the UI closed the session is applied.
            let event = futures::future::poll_fn(|cx| {
                if let Some(w) = &mut watchdog
                    && w.as_mut().poll(cx).is_ready()
                {
                    watchdog = None;
                    return Poll::Ready(Event::Unanswered);
                }
                if let Some((_, c)) = &mut check
                    && let Poll::Ready(r) = c.as_mut().poll(cx)
                {
                    return Poll::Ready(Event::Checked(r));
                }
                if let Some(s) = &mut scan
                    && let Poll::Ready(frames) = s.as_mut().poll(cx)
                {
                    scan = None;
                    return Poll::Ready(Event::Scanned(frames));
                }
                if let Some(p) = &mut preview
                    && let Poll::Ready(read) = p.as_mut().poll(cx)
                {
                    preview = None;
                    return Poll::Ready(Event::Previewed(read));
                }
                if let Poll::Ready(r) = att.reader.as_mut().poll_read(cx, &mut buf) {
                    return Poll::Ready(Event::Read(r));
                }
                if let Poll::Ready(c) = commands.poll_next_unpin(cx) {
                    return Poll::Ready(Event::Command(c));
                }
                if let Poll::Ready(s) = end.as_mut().poll(cx) {
                    return Poll::Ready(Event::Ended(s));
                }
                Poll::Pending
            })
            .await;
            match event {
                Event::Read(Ok(0)) | Event::Read(Err(_)) => attached = false,
                Event::Read(Ok(n)) => {
                    if !proven {
                        // Reported before what was read: a resumed
                        // transcript continues with those lines.
                        proven = true;
                        let back = link.proved();
                        if resuming {
                            resuming = false;
                            link.set_live();
                            send(Update::Resumed);
                        } else if back && sync.borrow().is_synced() {
                            link.set_live();
                            send(Update::State(ConnState::Live));
                        } else if back {
                            // The engine drops a preview it shows: so
                            // does the driver, whatever it still reads
                            // (see `Update::Preview`).
                            preview = None;
                            send(Update::State(ConnState::Connecting));
                        }
                    }
                    let more = {
                        let mut s = sync.borrow_mut();
                        if apply_output(&mut s, &mut framer, &buf[..n], &send) {
                            link.set_live();
                        }
                        if s.sync_answered() {
                            watchdog = None;
                        }
                        let mut more = s.take_refresh();
                        if let Some(why) = s.take_sync_failure() {
                            sync_failures += 1;
                            if sync_failures >= SYNC_ATTEMPTS {
                                anyhow::bail!("get_messages failed {sync_failures} times: {why}");
                            }
                            send(Update::Notice {
                                level: NoticeLevel::Warning,
                                text: format!("get_messages failed: {why}; asking again"),
                            });
                            more.extend(s.sync_commands());
                        }
                        more
                    };
                    // Best effort: a failed write ends the attachment like
                    // any other, and the next attach reads on.
                    if !more.is_empty() && !write_lines(&mut att.writer, &more).await {
                        torn = true;
                        attached = false;
                    }
                }
                Event::Unanswered if resent => {
                    send(Update::Notice {
                        level: NoticeLevel::Warning,
                        text: "commands unanswered again; attaching again".into(),
                    });
                    attached = false;
                }
                Event::Unanswered => {
                    resent = true;
                    let again = start_commands(&mut sync.borrow_mut(), resuming);
                    send(Update::Notice {
                        level: NoticeLevel::Warning,
                        text: format!(
                            "commands unanswered after {:.1} s; sending them again",
                            timing.sync_timeout.as_secs_f64()
                        ),
                    });
                    if write_lines(&mut att.writer, &again).await {
                        watchdog = Some(timing.sleep(timing.reattach_timeout));
                    } else {
                        torn = true;
                        attached = false;
                    }
                }
                Event::Scanned(marks) => {
                    if let Some(u) = sync.borrow_mut().window_read(marks) {
                        send(u);
                    }
                }
                Event::Previewed(read) => {
                    // Late: the snapshot shows already.
                    if let Some((earlier, from)) = read
                        && !sync.borrow().is_synced()
                    {
                        send(Update::Preview {
                            frames: earlier.frames,
                            from,
                        });
                    }
                }
                Event::Checked(r) => {
                    let (offset, _) = check.take().expect("checking");
                    // A session that stopped ends the attachment; a failed
                    // check leaves the transcript as it is.
                    if let Ok(s) = r
                        && s.is_running()
                        && let Some(why) = resume_refused(&s, offset, framer.offset())
                    {
                        resync = Some((s.output_bytes, why));
                        attached = false;
                    }
                }
                Event::Command(Some(cmd)) => {
                    let bytes = sync.borrow_mut().prepare(cmd.rpc.clone());
                    if write_lines(&mut att.writer, &[bytes]).await {
                        cmd.answer(Ok(()));
                    } else {
                        // The attachment broke: attach again.
                        cmd.answer(Err("connection lost: not sent".into()));
                        torn = true;
                        attached = false;
                    }
                }
                Event::Command(None) => return Ok(()), // the UI closed the session
                Event::Ended(s) => {
                    ended = Some(s);
                    attached = false;
                }
            }
        }
        drop(att);
        if let Some(s) = ended {
            end_deck(transport, &session, s, &mut framer, &sync, &send).await;
            return Ok(());
        }
        // A check still waiting is answered by the status below.
        let checking = check.take().is_some();
        if resync.is_none() {
            let status = transport.status(&session).await;
            if let Ok(s) = &status {
                if !s.is_running() {
                    end_deck(transport, &session, s.clone(), &mut framer, &sync, &send).await;
                    return Ok(());
                }
                // Every byte read is in the output, unless it restarted.
                let read = framer.offset();
                resync = resume_refused(s, read, read)
                    .filter(|_| checking || s.output_bytes < read)
                    .map(|why| (s.output_bytes, why));
            }
            if resync.is_none() {
                let progressed = framer.offset() > before;
                let wait = link.lost(framer.offset(), progressed, status.as_ref().err(), send);
                match pause(wait, timing, Some(&mut commands), &mut end).await {
                    Pause::Elapsed => {}
                    Pause::Closed => return Ok(()),
                    Pause::Ended(s) => {
                        end_deck(transport, &session, s, &mut framer, &sync, &send).await;
                        return Ok(());
                    }
                }
            }
        }
        // Sync again from a snapshot at the end of the output, as a first
        // open does; the transcript shows what it had until then.
        if let Some((at, why)) = resync {
            sync.borrow_mut().resync();
            framer = Framer::new(at);
            scan = Some(scan_window(transport, &session, at).boxed_local());
            // The transcript shown stays until the new snapshot: no preview
            // (one still being read belongs to the first open, and the
            // engine drops one it shows on `Connecting`).
            preview = None;
            resuming = false;
            link.set_connecting();
            send(Update::State(ConnState::Connecting));
            send(Update::Notice {
                level: NoticeLevel::Info,
                text: format!("{why}: loading the transcript again"),
            });
        }
    }
}

/// Test timers shared by the drivers' tests.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// Timers that fire when the test advances the time.
    #[derive(Clone, Default)]
    pub(crate) struct Clock(Rc<RefCell<ClockState>>);

    #[derive(Default)]
    struct ClockState {
        now: Duration,
        timers: Vec<(Duration, oneshot::Sender<()>)>,
    }

    impl Clock {
        /// The driver timing of this clock, with `sync_timeout` for the
        /// watchdog's first step (its second is the app's) and `wake`.
        pub(crate) fn timing(&self, sync_timeout: Duration, wake: Wake) -> Timing {
            let clock = self.clone();
            Timing {
                sleep: Rc::new(move |d| {
                    let (tx, rx) = oneshot::channel();
                    let mut s = clock.0.borrow_mut();
                    let at = s.now + d;
                    s.timers.push((at, tx));
                    async move {
                        let _ = rx.await;
                    }
                    .boxed_local()
                }),
                sync_timeout,
                reattach_timeout: REATTACH_TIMEOUT,
                wake,
            }
        }

        /// Moves the time on by `d`, firing the timers due.
        pub(crate) fn advance(&self, d: Duration) {
            let due: Vec<_> = {
                let mut s = self.0.borrow_mut();
                s.now += d;
                let now = s.now;
                let (due, rest) = std::mem::take(&mut s.timers)
                    .into_iter()
                    .partition(|(at, _)| *at <= now);
                s.timers = rest;
                due
            };
            for (_, tx) in due {
                let _ = tx.send(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn line(v: Value) -> Line {
        Line::parse(v.to_string().as_bytes())
    }

    #[test]
    fn drops_lines_before_snapshot_and_applies_after() {
        let mut s = SyncState::with_prefix("c");
        let cmds = s.sync_commands();
        let state: Value = serde_json::from_slice(&cmds[0]).unwrap();
        let msgs: Value = serde_json::from_slice(&cmds[1]).unwrap();
        assert_eq!(state["id"], "c-1");
        assert_eq!(msgs["id"], "c-2");

        assert_eq!(s.on_line(line(json!({"type":"agent_start"}))), None);
        assert!(matches!(
            s.on_line(line(
                json!({"id":"c-1","type":"response","command":"get_state","success":true,"data":{}})
            )),
            Some(Update::Line(_))
        ));
        assert_eq!(
            s.on_line(line(
                json!({"id":"other-9","type":"response","command":"prompt","success":true})
            )),
            None
        );
        let u = s.on_line(line(json!({"id":"c-2","type":"response","command":"get_messages","success":true,"data":{"messages":[{"role":"user","content":"x"}]}})));
        assert!(matches!(u, Some(Update::Reset { messages }) if messages.len() == 1));
        assert!(s.is_synced());
        assert!(matches!(
            s.on_line(line(json!({"type":"agent_end"}))),
            Some(Update::Line(_))
        ));
        assert_eq!(s.dropped, 1);
    }

    #[test]
    fn resent_sync_commands_sync_on_the_first_answer() {
        let mut s = SyncState::with_prefix("c");
        s.sync_commands();
        // The attach broke; the next one sends them again with new ids.
        let again = s.sync_commands();
        let msgs: Value = serde_json::from_slice(&again[1]).unwrap();
        assert_eq!(msgs["id"], "c-5");
        // Whichever answer comes first syncs; the other is then a plain line.
        let answer = |id: &str| {
            line(
                json!({"id": id, "type": "response", "command": "get_messages",
                "success": true, "data": {"messages": []}}),
            )
        };
        assert!(matches!(
            s.on_line(answer("c-2")),
            Some(Update::Reset { .. })
        ));
        assert!(matches!(s.on_line(answer("c-5")), Some(Update::Line(_))));
    }

    #[test]
    fn stats_are_asked_for_after_assistant_messages_and_runs() {
        let mut s = SyncState::with_prefix("c");
        let types = |cmds: Vec<Vec<u8>>| -> Vec<String> {
            cmds.iter()
                .map(|b| {
                    serde_json::from_slice::<Value>(b).unwrap()["type"]
                        .as_str()
                        .unwrap()
                        .to_owned()
                })
                .collect()
        };
        assert_eq!(
            types(s.sync_commands()),
            ["get_state", "get_messages", "get_session_stats"]
        );
        let up = |v: Value| Update::Line(line(v));
        let assistant =
            up(json!({"type": "message_end", "message": {"role": "assistant", "content": []}}));
        s.refresh_after(&assistant);
        let stats = s.take_refresh();
        assert_eq!(types(stats.clone()), ["get_session_stats"]);
        let user = up(json!({"type": "message_end", "message": {"role": "user", "content": "x"}}));
        s.refresh_after(&user);
        s.refresh_after(&up(json!({"type": "turn_end"})));
        assert!(s.take_refresh().is_empty());
        // The stats are still asked: the state goes now, the stats once
        // answered.
        let settled = up(json!({"type": "agent_settled"}));
        s.refresh_after(&settled);
        assert_eq!(types(s.take_refresh()), ["get_state"]);
        let id = serde_json::from_slice::<Value>(&stats[0]).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            s.on_line(line(response(&id, "get_session_stats", json!({}))))
                .is_some()
        );
        assert_eq!(types(s.take_refresh()), ["get_session_stats"]);
        assert!(s.take_refresh().is_empty());
    }

    /// A catch-up through many assistant messages asks for the stats once,
    /// and once more when more came while that was asked; a new attachment
    /// asks again (the answer on the old one may never come).
    #[test]
    fn status_line_refreshes_are_coalesced() {
        let mut s = SyncState::with_prefix("c");
        s.resume();
        let assistant =
            json!({"type": "message_end", "message": {"role": "assistant", "content": []}});
        let mut written = Vec::new();
        for _ in 0..50 {
            let u = s.on_line(line(assistant.clone())).unwrap();
            s.refresh_after(&u);
            written.extend(s.take_refresh());
        }
        assert_eq!(written.len(), 1, "one get_session_stats");
        let id = serde_json::from_slice::<Value>(&written[0]).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        s.on_line(line(response(&id, "get_session_stats", json!({}))));
        assert_eq!(s.take_refresh().len(), 1, "asked again for what came since");
        let u = s.on_line(line(assistant.clone())).unwrap();
        s.refresh_after(&u);
        assert!(s.take_refresh().is_empty(), "still outstanding");
        s.attached();
        assert_eq!(s.take_refresh().len(), 1, "asked again on a new attachment");
    }

    /// Our responses are told by id without keeping every id sent.
    #[test]
    fn command_ids_are_recognised_without_growing_state() {
        let mut s = SyncState::with_prefix("c");
        s.resume();
        for _ in 0..10_000 {
            s.prepare(command::get_state());
        }
        assert!(s.given.is_empty() && s.messages_ids.is_empty());
        let answer = |id: &str| line(response(id, "get_state", json!({})));
        assert_eq!(s.on_line(answer("other-9")), None);
        assert_eq!(s.on_line(answer("c-10001")), None, "not sent yet");
        assert_eq!(s.on_line(answer("c-0")), None);
        assert_eq!(s.on_line(answer("cx-1")), None);
        assert!(matches!(s.on_line(answer("c-1")), Some(Update::Line(_))));
        assert!(matches!(
            s.on_line(answer("c-10000")),
            Some(Update::Line(_))
        ));
        // An id a caller gave is ours until answered.
        let mut cmd = command::clear_queue();
        cmd["id"] = json!("mine-clear-queue-1");
        s.prepare(cmd);
        assert!(matches!(
            s.on_line(answer("mine-clear-queue-1")),
            Some(Update::Line(_))
        ));
        assert!(s.given.is_empty());
        assert_eq!(s.on_line(answer("mine-clear-queue-1")), None);
        // So is one sent another way (the outbox), also before the sync.
        let mut s = SyncState::with_prefix("c");
        s.expect_response("out-1");
        assert!(matches!(
            s.on_line(line(response("out-1", "prompt", json!({})))),
            Some(Update::Line(_))
        ));
        assert_eq!(
            s.on_line(line(response("out-1", "prompt", json!({})))),
            None
        );
    }

    /// An answer to our `get_messages` without messages does not sync: the
    /// lines stay dropped, the driver learns why, and a later answer syncs.
    #[test]
    fn a_failed_snapshot_does_not_sync() {
        let mut s = SyncState::with_prefix("c");
        s.sync_commands();
        let failed = json!({"id": "c-2", "type": "response", "command": "get_messages", "success": false, "error": "boom"});
        assert_eq!(s.on_line(line(failed)), None);
        assert!(!s.is_synced());
        assert_eq!(s.take_sync_failure().as_deref(), Some("boom"));
        assert_eq!(s.take_sync_failure(), None);
        assert_eq!(s.on_line(line(json!({"type": "agent_start"}))), None);
        assert_eq!(s.open_dialogs(), None, "no dialogs before a snapshot");
        // Success without messages fails too.
        s.sync_commands();
        let empty = response("c-5", "get_messages", json!({}));
        assert_eq!(s.on_line(line(empty)), None);
        assert!(s.take_sync_failure().is_some());
        let again = s.sync_commands();
        let id = serde_json::from_slice::<Value>(&again[1]).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let ok = response(&id, "get_messages", json!({"messages": []}));
        assert!(matches!(s.on_line(line(ok)), Some(Update::Reset { .. })));
        assert!(s.is_synced());
    }

    #[test]
    fn command_ids_differ_per_client() {
        let a = SyncState::new();
        let b = SyncState::new();
        assert_ne!(a.prefix, b.prefix);
        assert!(a.prefix.starts_with("babysit-app-"));
    }

    /// The dialogs of the output before O, of the lines dropped before the
    /// snapshot and of those after it until then follow the snapshot once
    /// both are known. A run settling closes only the dialogs asked inside
    /// it (after its `agent_start`, or before it when it was the first
    /// boundary); an extension command's dialog stays open.
    #[test]
    fn dialogs_before_the_snapshot_follow_it() {
        let request = |id: &str| json!({"type": "extension_ui_request", "id": id, "method": "confirm", "title": "?"});
        let settled = json!({"type": "agent_settled", "aborted": false});
        let start = json!({"type": "agent_start"});
        let marks = |records: &[Value]| {
            records
                .iter()
                .filter_map(|r| dialog_mark(&line(r.clone())))
                .collect::<Vec<_>>()
        };
        let snapshot = json!({"id": "c-2", "type": "response", "command": "get_messages",
            "success": true, "data": {"messages": []}});
        let scan = |u: Option<Update>| match u {
            Some(Update::Dialogs(scan)) => scan,
            other => panic!("not dialogs: {other:?}"),
        };
        let ids = |u: Option<Update>| {
            scan(u)
                .open
                .iter()
                .map(|d| d.id().to_owned())
                .collect::<Vec<_>>()
        };

        // The snapshot first, then the output before O.
        let mut s = SyncState::with_prefix("c");
        s.sync_commands();
        // Dropped before the snapshot (and fire-and-forget requests are
        // not dialogs).
        assert_eq!(s.on_line(line(request("late"))), None);
        assert_eq!(
            s.on_line(line(json!({"type": "extension_ui_request", "id": "n",
                "method": "notify", "message": "hi"}))),
            None
        );
        assert!(matches!(
            s.on_line(line(snapshot.clone())),
            Some(Update::Reset { .. })
        ));
        assert_eq!(
            s.open_dialogs(),
            None,
            "the output before O is not read yet"
        );
        // `old` was asked in the run that settles (the first boundary is
        // its settling).
        let window = marks(&[request("old"), settled.clone(), request("open")]);
        let found = scan(s.window_read(Some(window)));
        let open: Vec<&str> = found.open.iter().map(|d| d.id()).collect();
        assert_eq!(open, ["open", "late"]);
        assert!(found.settled);
        assert_eq!(found.asked.len(), 3);
        assert_eq!(s.open_dialogs(), None, "once");

        // The output before O first; a run settles after the snapshot.
        let mut s = SyncState::with_prefix("c");
        s.sync_commands();
        assert_eq!(s.window_read(Some(marks(&[request("open")]))), None);
        assert!(matches!(
            s.on_line(line(snapshot.clone())),
            Some(Update::Reset { .. })
        ));
        assert_eq!(ids(s.open_dialogs()), ["open"]);
        let mut s = SyncState::with_prefix("c");
        s.sync_commands();
        s.on_line(line(snapshot.clone()));
        s.on_line(line(settled.clone()));
        assert!(ids(s.window_read(Some(marks(&[request("open")])))).is_empty());

        // An extension command's dialog (asked between runs) outlives the
        // runs settling after it; one asked in a run does not.
        let mut s = SyncState::with_prefix("c");
        s.sync_commands();
        s.on_line(line(snapshot.clone()));
        s.on_line(line(start.clone()));
        s.on_line(line(request("in-run")));
        s.on_line(line(settled.clone()));
        let window = marks(&[start.clone(), settled.clone(), request("command")]);
        assert_eq!(ids(s.window_read(Some(window))), ["command"]);

        // No run boundary at all: pi's `isStreaming` at the snapshot says
        // whether they were asked in a run.
        for streaming in [false, true] {
            let mut s = SyncState::with_prefix("c");
            s.sync_commands();
            s.on_line(line(json!({"id": "c-1", "type": "response",
                "command": "get_state", "success": true,
                "data": {"isStreaming": streaming}})));
            s.on_line(line(snapshot.clone()));
            let found = scan(s.window_read(Some(marks(&[request("d")]))));
            assert_eq!(found.open[0].in_run, streaming);
        }

        // Reading failed: only what was dropped before the snapshot.
        let mut s = SyncState::with_prefix("c");
        s.sync_commands();
        s.on_line(line(request("late")));
        s.on_line(line(snapshot));
        assert_eq!(ids(s.window_read(None)), ["late"]);
    }

    #[test]
    fn extension_ui_response_keeps_request_id() {
        let mut s = SyncState::new();
        let b = s.prepare(command::extension_ui_cancel("uuid-1"));
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["id"], "uuid-1");
        assert_eq!(*b.last().unwrap(), b'\n');
        // pi never answers it: nothing is kept for it.
        assert!(s.given.is_empty());
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "without the request id")]
    fn extension_ui_response_without_id_is_a_bug() {
        let mut cmd = command::extension_ui_cancel("uuid-1");
        cmd.as_object_mut().unwrap().remove("id");
        SyncState::new().prepare(cmd);
    }

    #[test]
    fn reconnect_delay_backs_off_without_progress() {
        let mut d = RETRY_MIN;
        let mut seen = Vec::new();
        for _ in 0..8 {
            d = next_delay(d, false);
            seen.push(d);
        }
        assert_eq!(seen[0], RETRY_MIN * 2);
        assert!(seen.windows(2).all(|w| w[1] >= w[0]));
        assert_eq!(*seen.last().unwrap(), RETRY_MAX);
        assert_eq!(next_delay(RETRY_MAX, true), RETRY_MIN);
    }

    // -- The driver, on a fake transport and a fake clock -----------------

    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use futures::executor::LocalPool;
    use futures::task::LocalSpawnExt as _;
    use futures::{AsyncWrite, TryStreamExt as _};

    use super::testing::Clock;
    use crate::transport::{
        Attachment, LogStream, RunSpec, SessionInfo, SessionState, SessionStatus, StreamGuard,
    };

    /// One attachment of [`Pipe`].
    struct Attached {
        since: u64,
        /// Commands written to it.
        writes: Arc<Mutex<Vec<Value>>>,
        /// Its output (dropped: the attachment ends).
        out: Option<futures::channel::mpsc::UnboundedSender<Vec<u8>>>,
        /// Not dropped by the driver yet.
        open: Arc<AtomicBool>,
    }

    /// A session whose attachments output what a test sends them. Its
    /// output can be read with `log` (counted) once a test sets `output`.
    #[derive(Clone, Default)]
    struct Pipe {
        attaches: Arc<Mutex<Vec<Attached>>>,
        logs: Arc<AtomicUsize>,
        statuses: Arc<AtomicUsize>,
        output_bytes: Arc<AtomicU64>,
        /// The whole output, for `log`; without it `log` fails.
        output: Arc<Mutex<Option<Vec<u8>>>>,
        /// `status` fails.
        status_fails: Arc<AtomicBool>,
        /// `status` says the session stopped.
        stopped: Arc<AtomicBool>,
        /// New attachments end at once, as when the host is unreachable.
        dead_attaches: Arc<AtomicBool>,
        /// `log_with` leaves out lines as babysit 0.30.0 does (else it
        /// reads the plain output).
        filters: Arc<AtomicBool>,
        /// `log` streams wait for [`Harness::release_logs`] before they
        /// output anything.
        hold_logs: Arc<AtomicBool>,
        /// The held streams' output, and what they output then.
        held: Arc<Mutex<Vec<Held>>>,
        /// A babysit older than 0.30.0: `log_with` fails with a usage
        /// error, before any output.
        old: Arc<AtomicBool>,
        /// [`Transport::set_log_filter_unsupported`]'s hosts.
        filterless: Arc<Mutex<Vec<String>>>,
        /// The `log_with` streams opened.
        filtered_logs: Arc<AtomicUsize>,
    }

    /// A held `log` stream of [`Pipe`]: its output, and what it outputs
    /// once released.
    type Held = (UnboundedSender<Vec<u8>>, Vec<u8>);

    impl Pipe {
        /// A `babysit log` from `since` with `filter`.
        fn read(&self, since: u64, filter: &LogFilter) -> Result<LogStream> {
            self.logs.fetch_add(1, Ordering::SeqCst);
            let Some(output) = self.output.lock().unwrap().clone() else {
                anyhow::bail!("no log")
            };
            let rest = crate::tail::testing::filtered_log(&output, since as usize, filter);
            if self.hold_logs.load(Ordering::SeqCst) {
                let (tx, rx) = futures::channel::mpsc::unbounded::<Vec<u8>>();
                self.held.lock().unwrap().push((tx, rest));
                return Ok(LogStream {
                    reader: Box::pin(rx.map(Ok::<_, std::io::Error>).into_async_read()),
                    guard: Box::new(()),
                });
            }
            Ok(LogStream {
                reader: Box::pin(futures::io::Cursor::new(rest)),
                guard: Box::new(()),
            })
        }
    }

    struct Writes {
        writes: Arc<Mutex<Vec<Value>>>,
        buf: Vec<u8>,
    }

    impl AsyncWrite for Writes {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            data: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.buf.extend_from_slice(data);
            while let Some(p) = self.buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=p).collect();
                let v = serde_json::from_slice(&line).unwrap();
                self.writes.lock().unwrap().push(v);
            }
            Poll::Ready(Ok(data.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    struct Closes(Arc<AtomicBool>);

    impl StreamGuard for Closes {}

    impl Drop for Closes {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }

    impl Transport for Pipe {
        async fn status(&self, _: &SessionRef) -> Result<SessionStatus> {
            self.statuses.fetch_add(1, Ordering::SeqCst);
            if self.status_fails.load(Ordering::SeqCst) {
                anyhow::bail!("host unreachable");
            }
            let state = if self.stopped.load(Ordering::SeqCst) {
                SessionState::Stopped("exited".into())
            } else {
                SessionState::Running
            };
            Ok(SessionStatus {
                state,
                output_bytes: self.output_bytes.load(Ordering::SeqCst),
                exit_code: None,
            })
        }
        fn attach(&self, _: &SessionRef, since: u64) -> Result<Attachment> {
            let (tx, rx) = futures::channel::mpsc::unbounded::<Vec<u8>>();
            let writes = Arc::new(Mutex::new(Vec::new()));
            let open = Arc::new(AtomicBool::new(true));
            let dead = self.dead_attaches.load(Ordering::SeqCst);
            self.attaches.lock().unwrap().push(Attached {
                since,
                writes: writes.clone(),
                out: (!dead).then_some(tx),
                open: open.clone(),
            });
            Ok(Attachment {
                reader: Box::pin(rx.map(Ok::<_, std::io::Error>).into_async_read()),
                writer: Box::pin(Writes {
                    writes,
                    buf: Vec::new(),
                }),
                guard: Box::new(Closes(open)),
            })
        }
        fn log(&self, _: &SessionRef, since: u64, _: bool) -> Result<LogStream> {
            self.read(since, &LogFilter::default())
        }
        fn log_with(
            &self,
            _: &SessionRef,
            since: u64,
            _: bool,
            filter: &LogFilter,
        ) -> Result<LogStream> {
            self.filtered_logs.fetch_add(1, Ordering::SeqCst);
            if self.old.load(Ordering::SeqCst) {
                return Ok(LogStream {
                    reader: Box::pin(futures::io::Cursor::new(Vec::new())),
                    guard: Box::new(crate::tail::testing::Rejected),
                });
            }
            if self.filters.load(Ordering::SeqCst) {
                self.read(since, filter)
            } else {
                self.read(since, &LogFilter::default())
            }
        }
        fn log_filter_unsupported(&self, host: &str) -> bool {
            self.filterless.lock().unwrap().iter().any(|h| h == host)
        }
        fn set_log_filter_unsupported(&self, host: &str) {
            self.filterless.lock().unwrap().push(host.to_owned());
        }
        async fn screenshot(&self, _: &SessionRef) -> Result<crate::screen::Screen> {
            anyhow::bail!("no screen")
        }
        async fn list(
            &self,
            _: &str,
            _: crate::transport::SessionScope,
        ) -> Result<Vec<SessionInfo>> {
            Ok(Vec::new())
        }
        async fn hosts(&self, _known: &[String]) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
        async fn run(&self, _: &RunSpec) -> Result<SessionRef> {
            anyhow::bail!("no run")
        }
        async fn kill(&self, _: &SessionRef) -> Result<()> {
            Ok(())
        }
    }

    /// A driver on a [`Pipe`] and a [`Clock`].
    struct Harness {
        pool: LocalPool,
        pipe: Pipe,
        clock: Clock,
        _commands: UnboundedSender<Command>,
        updates: UnboundedReceiver<Update>,
        end: Option<oneshot::Sender<SessionStatus>>,
        seen: Vec<Update>,
        /// What the driver returned, once it did.
        result: Rc<RefCell<Option<Result<()>>>>,
    }

    impl Harness {
        /// Starts a driver on a session with `output_bytes` of output.
        fn start(output_bytes: u64, start: Start) -> Self {
            Self::start_on(Pipe::default(), output_bytes, start)
        }

        /// [`Harness::start`] on `pipe`.
        fn start_on(pipe: Pipe, output_bytes: u64, start: Start) -> Self {
            Self::start_with(pipe, output_bytes, start, Wake::default())
        }

        /// [`Harness::start_on`] with `wake`.
        fn start_with(pipe: Pipe, output_bytes: u64, start: Start, wake: Wake) -> Self {
            let pool = LocalPool::new();
            pipe.output_bytes.store(output_bytes, Ordering::SeqCst);
            let clock = Clock::default();
            let (cmd_tx, cmd_rx) = futures::channel::mpsc::unbounded();
            let (up_tx, up_rx) = futures::channel::mpsc::unbounded();
            let (end_tx, end_rx) = oneshot::channel();
            let (p, timing) = (pipe.clone(), clock.timing(APP_SYNC_TIMEOUT, wake));
            let result = Rc::new(RefCell::new(None));
            let done = result.clone();
            pool.spawner()
                .spawn_local(async move {
                    let session = SessionRef::new("local", "s");
                    let r = drive(&p, session, start, cmd_rx, end_rx, &up_tx, &timing).await;
                    *done.borrow_mut() = Some(r);
                })
                .unwrap();
            let mut h = Self {
                pool,
                pipe,
                clock,
                _commands: cmd_tx,
                updates: up_rx,
                end: Some(end_tx),
                seen: Vec::new(),
                result,
            };
            h.run();
            h
        }

        fn run(&mut self) {
            self.pool.run_until_stalled();
            while let Ok(u) = self.updates.try_recv() {
                self.seen.push(u);
            }
        }

        fn advance(&mut self, d: Duration) {
            self.clock.advance(d);
            self.run();
        }

        /// The engine says the session ended.
        fn end(&mut self, status: SessionStatus) {
            let _ = self.end.take().unwrap().send(status);
            self.run();
        }

        fn finished(&self) -> bool {
            self.result.borrow().is_some()
        }

        fn attaches(&self) -> usize {
            self.pipe.attaches.lock().unwrap().len()
        }

        fn since(&self, i: usize) -> u64 {
            self.pipe.attaches.lock().unwrap()[i].since
        }

        fn is_open(&self, i: usize) -> bool {
            self.pipe.attaches.lock().unwrap()[i]
                .open
                .load(Ordering::SeqCst)
        }

        fn writes(&self, i: usize) -> Vec<Value> {
            self.pipe.attaches.lock().unwrap()[i]
                .writes
                .lock()
                .unwrap()
                .clone()
        }

        fn types(&self, i: usize) -> Vec<String> {
            self.writes(i)
                .iter()
                .map(|v| v["type"].as_str().unwrap().to_owned())
                .collect()
        }

        /// The id of the last `ty` command written to attachment `i`.
        fn id_of(&self, i: usize, ty: &str) -> String {
            let w = self.writes(i);
            let cmd = w.iter().rev().find(|v| v["type"] == ty).unwrap();
            cmd["id"].as_str().unwrap().to_owned()
        }

        /// Attachment `i` outputs `line`.
        fn output(&mut self, i: usize, line: Value) {
            let mut bytes = line.to_string().into_bytes();
            bytes.push(b'\n');
            let attaches = self.pipe.attaches.lock().unwrap();
            attaches[i]
                .out
                .as_ref()
                .unwrap()
                .unbounded_send(bytes)
                .unwrap();
            drop(attaches);
            self.run();
        }

        /// Answers the snapshot on attachment 0; the session's output then
        /// ends where the driver read to. Returns that offset.
        fn sync(&mut self) -> u64 {
            let id = self.id_of(0, "get_messages");
            let answer = response(&id, "get_messages", json!({"messages": []}));
            let at =
                self.pipe.output_bytes.load(Ordering::SeqCst) + answer.to_string().len() as u64 + 1;
            self.output(0, answer);
            self.pipe.output_bytes.store(at, Ordering::SeqCst);
            at
        }

        /// The held `log` streams output what they read, and end.
        fn release_logs(&mut self) {
            for (tx, bytes) in std::mem::take(&mut *self.pipe.held.lock().unwrap()) {
                tx.unbounded_send(bytes).unwrap();
            }
            self.run();
        }

        /// Attachment `i` ends.
        fn cut(&mut self, i: usize) {
            self.pipe.attaches.lock().unwrap()[i].out = None;
            self.run();
        }

        fn notices(&self) -> Vec<String> {
            self.seen
                .iter()
                .filter_map(|u| match u {
                    Update::Notice { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        }

        fn count(&self, f: impl Fn(&Update) -> bool) -> usize {
            self.seen.iter().filter(|u| f(u)).count()
        }
    }

    const SYNC: [&str; 3] = ["get_state", "get_messages", "get_session_stats"];

    fn response(id: &str, command: &str, data: Value) -> Value {
        json!({"id": id, "type": "response", "command": command, "success": true, "data": data})
    }

    #[test]
    fn unanswered_sync_commands_are_sent_again_then_the_driver_attaches_again() {
        let mut h = Harness::start(100, Start::default());
        assert_eq!(h.attaches(), 1);
        assert_eq!(h.since(0), 100);
        assert_eq!(h.types(0), SYNC);

        // Nothing answers for 1.5 s: the same three, with new ids, on the
        // same attachment.
        h.advance(APP_SYNC_TIMEOUT - Duration::from_millis(1));
        assert_eq!(h.writes(0).len(), 3);
        h.advance(Duration::from_millis(1));
        assert_eq!(h.attaches(), 1);
        assert_eq!(h.types(0)[3..], SYNC);
        let ids: HashSet<String> = h.writes(0).iter().map(|v| v["id"].to_string()).collect();
        assert_eq!(ids.len(), 6, "new ids");
        assert!(h.notices().iter().any(|n| n.contains("sending them again")));

        // Unanswered again for the longer second step (a slow network's
        // answer still counts until then): the attachment goes, and the
        // driver attaches again through the reconnect path (status, then
        // a pause). It was never live, so it stays connecting.
        h.advance(REATTACH_TIMEOUT - Duration::from_millis(1));
        assert!(h.is_open(0));
        assert_eq!(h.writes(0).len(), 6, "written twice only");
        h.advance(Duration::from_millis(1));
        assert!(!h.is_open(0));
        assert!(h.notices().iter().any(|n| n.contains("attaching again")));
        assert!(
            !h.seen
                .iter()
                .any(|u| matches!(u, Update::State(ConnState::Reconnecting { .. })))
        );
        assert_eq!(h.pipe.statuses.load(Ordering::SeqCst), 2);
        h.advance(RETRY_MAX);
        assert_eq!(h.attaches(), 2);
        assert_eq!(h.since(1), 100);
        assert_eq!(h.types(1), SYNC);

        // An answer to one of them (pi reads this attachment) stops the
        // watchdog; the snapshot may take its time.
        let state = h.id_of(1, "get_state");
        h.output(1, response(&state, "get_state", json!({})));
        h.advance(APP_SYNC_TIMEOUT * 4);
        assert_eq!(h.attaches(), 2);
        assert_eq!(h.writes(1).len(), 3);
        // The first answer to any get_messages syncs, even one written to
        // the first attachment.
        let first = h.id_of(0, "get_messages");
        h.output(1, response(&first, "get_messages", json!({"messages": []})));
        assert!(h.seen.iter().any(|u| matches!(u, Update::Reset { .. })));
        assert_eq!(h.attaches(), 2);
    }

    /// A transcript synced before resumes from its offset: no status
    /// before attaching, no snapshot, every line from there applied.
    #[test]
    fn a_resumed_transcript_applies_the_lines_from_its_offset() {
        let mut sync = SyncState::with_prefix("old");
        // A command sent before switching away, answered after the offset.
        let stats = sync.prepare(command::get_session_stats());
        let stats: Value = serde_json::from_slice(&stats).unwrap();
        let start = Start {
            sync: Rc::new(RefCell::new(sync)),
            resume: Some(1000),
        };
        let mut h = Harness::start(1200, start);
        assert_eq!(h.attaches(), 1);
        assert_eq!(h.since(0), 1000);
        assert_eq!(h.types(0), ["get_state", "get_session_stats"]);
        // Not resumed before the attachment works.
        assert!(h.seen.is_empty(), "{:?}", h.seen);
        // The check ran alongside, and found the offset fine.
        assert_eq!(h.pipe.statuses.load(Ordering::SeqCst), 1);
        assert!(h.is_open(0));

        let line = json!({"type": "agent_start"});
        let len = line.to_string().len() as u64 + 1;
        h.output(0, line);
        assert!(
            matches!(h.seen.first(), Some(Update::Resumed)),
            "resumed before its first line: {:?}",
            h.seen
        );
        assert!(!h.seen.iter().any(|u| matches!(u, Update::State(_))));
        let id = stats["id"].as_str().unwrap();
        h.output(0, response(id, "get_session_stats", json!({})));
        let lines = h
            .seen
            .iter()
            .filter(|u| matches!(u, Update::Line(_)))
            .count();
        assert_eq!(lines, 2, "{:?}", h.seen);
        assert!(h.seen.contains(&Update::Offset(1000 + len)));
        assert!(!h.seen.iter().any(|u| matches!(u, Update::Reset { .. })));
        // Its dialogs are in it: the output before the offset is not read.
        assert_eq!(h.pipe.logs.load(Ordering::SeqCst), 0);
        assert!(!h.seen.iter().any(|u| matches!(u, Update::Dialogs(_))));
        // An answer to what the attachment started with stops the watchdog.
        let state = h.id_of(0, "get_state");
        h.output(0, response(&state, "get_state", json!({})));
        h.advance(APP_SYNC_TIMEOUT * 4);
        assert_eq!(h.attaches(), 1);
        assert_eq!(h.writes(0).len(), 2);
    }

    /// Input to a resumed transcript's attachment can get lost too: what it
    /// started with is written again, then the driver attaches again; it
    /// stays reconnecting meanwhile.
    #[test]
    fn a_resumed_attachment_that_never_answers_is_replaced() {
        let start = Start {
            sync: Rc::new(RefCell::new(SyncState::with_prefix("c"))),
            resume: Some(1000),
        };
        let mut h = Harness::start(1000, start);
        assert_eq!(h.types(0), ["get_state", "get_session_stats"]);
        h.advance(APP_SYNC_TIMEOUT);
        assert_eq!(h.attaches(), 1);
        assert_eq!(
            h.types(0)[2..],
            ["get_state", "get_session_stats"],
            "written again"
        );
        h.advance(REATTACH_TIMEOUT);
        assert!(!h.is_open(0));
        h.advance(RETRY_MAX);
        assert_eq!(h.attaches(), 2);
        assert_eq!(h.since(1), 1000);
        assert_eq!(h.types(1), ["get_state", "get_session_stats"]);
        assert!(!h.seen.iter().any(|u| matches!(
            u,
            Update::Resumed | Update::State(ConnState::Live | ConnState::Reconnecting { .. })
        )));
        // Its answer resumes it.
        let state = h.id_of(1, "get_state");
        h.output(1, response(&state, "get_state", json!({})));
        assert_eq!(h.count(|u| matches!(u, Update::Resumed)), 1);
    }

    /// A later attachment of a synced transcript is probed as well: it is
    /// live once it reads something, and replaced when its probe goes
    /// unanswered twice.
    #[test]
    fn later_attachments_are_probed() {
        let mut h = Harness::start(100, Start::default());
        h.sync();
        h.cut(0);
        assert_eq!(
            h.count(|u| matches!(u, Update::State(ConnState::Reconnecting { .. }))),
            1
        );
        h.advance(RETRY_MAX);
        assert_eq!(h.attaches(), 2);
        assert_eq!(h.types(1), ["get_state"], "the probe");
        assert_eq!(h.count(|u| matches!(u, Update::State(ConnState::Live))), 0);
        h.advance(APP_SYNC_TIMEOUT);
        assert_eq!(h.types(1), ["get_state", "get_state"], "written again");
        h.advance(REATTACH_TIMEOUT);
        assert!(!h.is_open(1));
        h.advance(RETRY_MAX);
        assert_eq!(h.attaches(), 3);
        let probe = h.id_of(2, "get_state");
        h.output(2, response(&probe, "get_state", json!({})));
        assert_eq!(h.count(|u| matches!(u, Update::State(ConnState::Live))), 1);
        assert_eq!(
            h.count(|u| matches!(u, Update::State(ConnState::Reconnecting { .. }))),
            1,
            "one outage, one notice"
        );
    }

    /// While the host cannot be reached, attaches end at once and `status`
    /// fails: the outage is reported once, nothing says it is live, and the
    /// transcript gains a bounded number of notices.
    #[test]
    fn an_outage_is_reported_once() {
        let mut h = Harness::start(100, Start::default());
        h.sync();
        h.pipe.dead_attaches.store(true, Ordering::SeqCst);
        h.pipe.status_fails.store(true, Ordering::SeqCst);
        h.cut(0);
        for _ in 0..10 {
            h.advance(RETRY_MAX);
        }
        assert!(h.attaches() >= 10, "{}", h.attaches());
        assert_eq!(
            h.count(|u| matches!(u, Update::State(ConnState::Reconnecting { .. }))),
            1
        );
        assert_eq!(h.count(|u| matches!(u, Update::State(ConnState::Live))), 0);
        assert_eq!(h.notices().len(), 1, "{:?}", h.notices());
        // The host is back: live once, and a later outage is reported again.
        h.pipe.dead_attaches.store(false, Ordering::SeqCst);
        h.pipe.status_fails.store(false, Ordering::SeqCst);
        h.advance(RETRY_MAX);
        let n = h.attaches() - 1;
        let probe = h.id_of(n, "get_state");
        h.output(n, response(&probe, "get_state", json!({})));
        assert_eq!(h.count(|u| matches!(u, Update::State(ConnState::Live))), 1);
        h.pipe.status_fails.store(true, Ordering::SeqCst);
        h.cut(n);
        assert_eq!(
            h.count(|u| matches!(u, Update::State(ConnState::Reconnecting { .. }))),
            2
        );
        assert_eq!(h.notices().len(), 2, "{:?}", h.notices());
    }

    /// On a network whose round trip takes seconds, the answer to what was
    /// written again arrives after the first step of the watchdog: it still
    /// proves the attachment, which is not replaced.
    #[test]
    fn a_slow_answer_within_the_second_step_proves_the_attachment() {
        let mut h = Harness::start(100, Start::default());
        h.sync();
        h.cut(0);
        h.advance(RETRY_MAX);
        assert_eq!(h.attaches(), 2);
        h.advance(APP_SYNC_TIMEOUT);
        assert_eq!(h.types(1), ["get_state", "get_state"], "written again");
        h.advance(REATTACH_TIMEOUT / 2);
        let probe = h.id_of(1, "get_state");
        h.output(1, response(&probe, "get_state", json!({})));
        assert_eq!(h.count(|u| matches!(u, Update::State(ConnState::Live))), 1);
        h.advance(REATTACH_TIMEOUT * 4);
        assert!(h.is_open(1));
        assert_eq!(h.attaches(), 2);
    }

    /// The first `status` fails for as long as the host cannot be reached:
    /// the driver asks again (backing off to [`RETRY_MAX`]) without giving
    /// up, says so once, and syncs once the host answers.
    #[test]
    fn the_first_status_is_asked_until_it_answers() {
        let pipe = Pipe::default();
        pipe.status_fails.store(true, Ordering::SeqCst);
        let mut h = Harness::start_on(pipe, 100, Start::default());
        for _ in 0..8 {
            h.advance(RETRY_MAX);
        }
        assert!(h.pipe.statuses.load(Ordering::SeqCst) >= 8);
        assert!(!h.finished(), "the driver runs");
        assert_eq!(h.attaches(), 0);
        assert_eq!(h.notices().len(), 1, "{:?}", h.notices());
        assert!(
            !h.seen
                .iter()
                .any(|u| matches!(u, Update::State(ConnState::Error(_))))
        );
        h.pipe.status_fails.store(false, Ordering::SeqCst);
        h.advance(RETRY_MAX);
        assert_eq!(h.attaches(), 1);
        assert_eq!(h.since(0), 100);
        h.sync();
        assert!(h.seen.iter().any(|u| matches!(u, Update::Reset { .. })));
    }

    /// The wake ends the pauses after a failure at once: between tries of
    /// the first `status`, and before attaching again. It does not touch
    /// an attachment that works.
    #[test]
    fn the_wake_ends_the_pauses_after_a_failure() {
        let pipe = Pipe::default();
        pipe.status_fails.store(true, Ordering::SeqCst);
        let wake = Wake::default();
        let mut h = Harness::start_with(pipe, 100, Start::default(), wake.clone());
        for _ in 0..4 {
            h.advance(RETRY_MAX);
        }
        let asked = h.pipe.statuses.load(Ordering::SeqCst);
        h.pipe.status_fails.store(false, Ordering::SeqCst);
        wake.notify();
        h.run();
        assert_eq!(h.pipe.statuses.load(Ordering::SeqCst), asked + 1);
        assert_eq!(h.attaches(), 1, "without the clock");
        h.sync();
        // A working attachment stays.
        wake.notify();
        h.run();
        assert!(h.is_open(0));
        assert_eq!(h.attaches(), 1);
        // The pause after it ended (while attaches read nothing) ends too.
        h.pipe.dead_attaches.store(true, Ordering::SeqCst);
        h.cut(0);
        for _ in 0..3 {
            h.advance(RETRY_MAX);
        }
        let attaches = h.attaches();
        h.pipe.dead_attaches.store(false, Ordering::SeqCst);
        wake.notify();
        h.run();
        assert_eq!(h.attaches(), attaches + 1);
    }

    /// A `get_messages` answer without a snapshot is asked again, and the
    /// driver gives up after [`SYNC_ATTEMPTS`] such answers.
    #[test]
    fn failed_snapshots_are_asked_again_then_the_driver_fails() {
        let mut h = Harness::start(100, Start::default());
        let failed = |id: &str| json!({"id": id, "type": "response", "command": "get_messages", "success": false, "error": "boom"});
        for attempt in 1..SYNC_ATTEMPTS {
            let id = h.id_of(0, "get_messages");
            h.output(0, failed(&id));
            assert_eq!(h.types(0).len(), 3 * (attempt as usize + 1), "asked again");
            assert!(!h.finished());
        }
        assert!(!h.seen.iter().any(|u| matches!(u, Update::Reset { .. })));
        let id = h.id_of(0, "get_messages");
        h.output(0, failed(&id));
        let result = h.result.borrow_mut().take().expect("the driver ended");
        let e = result.unwrap_err();
        assert!(format!("{e:#}").contains("boom"), "{e:#}");
    }

    /// The end can come before the attachment delivered the session's last
    /// lines: they are read from the log and applied before the end.
    #[test]
    fn the_last_output_is_read_before_the_end() {
        let settled = json!({"type": "agent_settled"});
        let tail = format!("{settled}\n");
        let lines = |h: &Harness| {
            h.seen.iter().position(|u| {
                matches!(u, Update::Line(Line::Json(r)) if matches!(r.kind, Kind::AgentSettled { .. }))
            })
        };
        let exited = |h: &Harness| {
            h.seen
                .iter()
                .position(|u| matches!(u, Update::State(ConnState::Exited(_))))
        };
        let read_before_the_end = |h: &Harness| {
            let l = lines(h).unwrap_or_else(|| panic!("the last line: {:?}", h.seen));
            assert!(l < exited(h).unwrap(), "{:?}", h.seen);
            assert!(h.finished());
        };
        let output = |at: u64| {
            let mut output = vec![b' '; at as usize];
            output.extend_from_slice(tail.as_bytes());
            output
        };

        // The engine's end signal while attached.
        let mut h = Harness::start(100, Start::default());
        let at = h.sync();
        let out = output(at);
        *h.pipe.output.lock().unwrap() = Some(out.clone());
        h.end(SessionStatus {
            state: SessionState::Stopped("exited".into()),
            output_bytes: 0,
            exit_code: Some(0),
        });
        read_before_the_end(&h);
        assert!(
            h.seen
                .contains(&Update::State(ConnState::Exited(SessionStatus {
                    state: SessionState::Stopped("exited".into()),
                    output_bytes: out.len() as u64,
                    exit_code: Some(0),
                })))
        );

        // The attach ends, and `status` says the session stopped with more
        // output than was read.
        let mut h = Harness::start(100, Start::default());
        let at = h.sync();
        let out = output(at);
        *h.pipe.output.lock().unwrap() = Some(out.clone());
        h.pipe.stopped.store(true, Ordering::SeqCst);
        h.pipe
            .output_bytes
            .store(out.len() as u64, Ordering::SeqCst);
        h.cut(0);
        read_before_the_end(&h);

        // The end signal during the pause before attaching again.
        let mut h = Harness::start(100, Start::default());
        let at = h.sync();
        *h.pipe.output.lock().unwrap() = Some(output(at));
        h.cut(0);
        assert!(!h.finished());
        h.end(SessionStatus {
            state: SessionState::Stopped("dead".into()),
            output_bytes: 0,
            exit_code: None,
        });
        read_before_the_end(&h);
    }

    /// Falls back to a snapshot at the end of the output when a resumed
    /// transcript's offset is too far behind, or past the end.
    #[test]
    fn a_resumed_transcript_too_far_behind_or_past_the_end_syncs_again() {
        for (output, offset) in [(1000 + MAX_CATCH_UP + 1, 1000), (500, 1000)] {
            let start = Start {
                sync: Rc::default(),
                resume: Some(offset),
            };
            let mut h = Harness::start(output, start);
            assert_eq!(h.attaches(), 2, "{output}: {:?}", h.seen);
            assert!(!h.is_open(0));
            assert_eq!(h.since(0), offset);
            assert_eq!(h.since(1), output, "attached at the end");
            assert_eq!(h.types(1), SYNC, "a snapshot");
            assert!(
                h.seen
                    .iter()
                    .any(|u| matches!(u, Update::State(ConnState::Connecting)))
            );
            assert!(
                h.notices()
                    .iter()
                    .any(|n| n.ends_with("loading the transcript again")),
                "{:?}",
                h.notices()
            );
            let id = h.id_of(1, "get_messages");
            h.output(1, response(&id, "get_messages", json!({"messages": []})));
            assert!(h.seen.iter().any(|u| matches!(u, Update::Reset { .. })));
            // As on a first open, the dialogs before the new position
            // follow the snapshot (none here: the output cannot be read).
            assert_eq!(h.pipe.logs.load(Ordering::SeqCst), 1);
            assert!(h.seen.contains(&Update::Dialogs(DialogScan::default())));
        }
    }

    /// An attachment past the end ends at once (babysit: "resume offset is
    /// beyond output end"); the status after it says the session restarted.
    #[test]
    fn output_shorter_than_the_offset_syncs_again() {
        let mut h = Harness::start(100, Start::default());
        let id = h.id_of(0, "get_messages");
        h.output(0, response(&id, "get_messages", json!({"messages": []})));
        let after = 100
            + response(&id, "get_messages", json!({"messages": []}))
                .to_string()
                .len() as u64
            + 1;
        // The session restarts with less output; the attachment ends.
        h.pipe.output_bytes.store(10, Ordering::SeqCst);
        h.pipe.attaches.lock().unwrap()[0].out = None;
        h.run();
        assert_eq!(h.attaches(), 2);
        assert_eq!(h.since(1), 10);
        assert_eq!(h.types(1), SYNC);
        assert!(
            h.notices()
                .iter()
                .any(|n| n.contains(&format!("before offset {after}")))
        );
    }

    #[test]
    fn other_clients_long_responses_are_skipped_unparsed() {
        let mut s = SyncState::with_prefix("c");
        s.resume();
        let big = "x".repeat(BIG_LINE);
        // Another client's snapshot, cut off (not valid JSON): parsing it
        // would apply it as a text line.
        let other = format!(
            r#"{{"id":"other-1","type":"response","command":"get_messages","success":true,"data":{{"messages":["{big}"#
        );
        assert_eq!(response_id(other.as_bytes()), Some("other-1"));
        assert_eq!(s.on_frame(other.as_bytes()), None);
        assert_eq!(s.skipped, 1);
        // Ours is parsed.
        let mine = s.prepare(command::get_messages());
        let id = serde_json::from_slice::<Value>(&mine).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let ours = response(&id, "get_messages", json!({"messages": [big]})).to_string();
        assert!(matches!(s.on_frame(ours.as_bytes()), Some(Update::Line(_))));
        // A short one is parsed (and ignored as another client's), and a
        // long line that is not a response is applied.
        let short = response("other-2", "get_state", json!({})).to_string();
        assert_eq!(s.on_frame(short.as_bytes()), None);
        let long = json!({"type": "message_update", "text": big}).to_string();
        assert!(s.on_frame(long.as_bytes()).is_some());
        assert_eq!(s.skipped, 1);
    }

    #[test]
    fn response_ids_are_read_from_the_first_keys() {
        let id = |s: &str| response_id(s.as_bytes()).map(str::to_owned);
        assert_eq!(
            id(r#"{"id":"a-1","type":"response","data":{}}"#),
            Some("a-1".into())
        );
        assert_eq!(
            id(r#"{ "type" : "response", "id" : "a-2" }"#),
            Some("a-2".into())
        );
        assert_eq!(
            id(r#"{"success":true,"type":"response","id":"a-3"}"#),
            Some("a-3".into())
        );
        // Not before the first nested value, not a response, escaped, or
        // not JSON: parsed instead.
        assert_eq!(
            id(r#"{"type":"response","data":{"id":"x"},"id":"a-4"}"#),
            None
        );
        assert_eq!(id(r#"{"id":"a-5","type":"message_update"}"#), None);
        assert_eq!(id(r#"{"id":"a\"6","type":"response"}"#), None);
        assert_eq!(id("fake-pi: ready"), None);
        assert_eq!(id(r#"{"id":"a-7","#), None);
    }

    // -- Filtered output (babysit 0.30.0) ---------------------------------

    /// `records` as output lines.
    fn jsonl(records: &[Value]) -> Vec<u8> {
        let mut out = Vec::new();
        for r in records {
            out.extend(r.to_string().into_bytes());
            out.push(b'\n');
        }
        out
    }

    /// A `get_messages` response about `size` bytes long.
    fn big_snapshot(size: usize) -> Value {
        json!({"id": "other-1", "type": "response", "command": "get_messages",
            "success": true, "data": {"messages": [{"text": "x".repeat(size)}]}})
    }

    /// The dialog scan asks babysit to leave out responses, `agent_end` and
    /// `turn_end`: it finds what it finds reading every line, also when a
    /// chunk holds only lines left out.
    #[test]
    fn the_dialog_scan_reads_filtered_output() {
        let request = |id: &str| json!({"type": "extension_ui_request", "id": id, "method": "confirm", "title": "?"});
        let output = jsonl(&[
            request("a"),
            json!({"type": "agent_start"}),
            big_snapshot(300_000),
            request("b"),
            json!({"type": "turn_end"}),
            json!({"type": "agent_end"}),
            json!({"type": "agent_settled", "aborted": false}),
            big_snapshot(200_000),
            big_snapshot(100_000),
            request("c"),
        ]);
        let session = SessionRef::new("local", "s");
        let scan = |filters: bool| {
            let pipe = Pipe::default();
            *pipe.output.lock().unwrap() = Some(output.clone());
            pipe.filters.store(filters, Ordering::SeqCst);
            let marks =
                futures::executor::block_on(scan_before(&pipe, &session, output.len() as u64))
                    .unwrap();
            (marks, pipe.logs.load(Ordering::SeqCst))
        };
        let (plain, _) = scan(false);
        let (filtered, reads) = scan(true);
        assert_eq!(filtered, plain);
        let ids: Vec<String> = filtered
            .iter()
            .filter_map(|l| match l {
                Line::Json(r) if matches!(r.kind, Kind::ExtensionUiRequest(_)) => {
                    r.raw["id"].as_str().map(str::to_owned)
                }
                _ => None,
            })
            .collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert!(reads >= 2, "{reads}");
    }

    /// A first open reads the last output before O alongside the attach
    /// and sends it as a preview, without the lines a transcript leaves
    /// out, before the snapshot. A preview read once the snapshot came is
    /// not sent; a resumed transcript reads none.
    #[test]
    fn a_first_open_previews_the_output_before_the_snapshot() {
        let lines = [
            json!({"type": "agent_start"}),
            json!({"type": "turn_end"}),
            json!({"type": "message_end", "message": {"role": "user", "content": "hi"}}),
            json!({"type": "agent_end"}),
        ];
        let output = jsonl(&lines);
        let o = output.len() as u64;
        let pipe = Pipe::default();
        *pipe.output.lock().unwrap() = Some(output.clone());
        pipe.filters.store(true, Ordering::SeqCst);
        let mut h = Harness::start_on(pipe, o, Start::default());
        let previews: Vec<(Vec<String>, u64)> = h
            .seen
            .iter()
            .filter_map(|u| match u {
                Update::Preview { frames, from } => Some((
                    frames
                        .iter()
                        .map(|f| String::from_utf8(f.bytes.clone()).unwrap())
                        .collect(),
                    *from,
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            previews,
            [(vec![lines[0].to_string(), lines[2].to_string()], 0)]
        );
        h.sync();
        let preview = h
            .seen
            .iter()
            .position(|u| matches!(u, Update::Preview { .. }));
        let reset = h
            .seen
            .iter()
            .position(|u| matches!(u, Update::Reset { .. }));
        assert!(preview < reset && reset.is_some(), "{:?}", h.seen);

        // Longer output: the last step, from its first whole line.
        let mut long = vec![b'x'; TRANSCRIPT_STEP_BYTES as usize];
        long.push(b'\n');
        long.extend(&output);
        let o = long.len() as u64;
        let pipe = Pipe::default();
        *pipe.output.lock().unwrap() = Some(long);
        let h = Harness::start_on(pipe, o, Start::default());
        let preview = h.seen.iter().find_map(|u| match u {
            Update::Preview { frames, from } => Some((frames.len(), *from)),
            _ => None,
        });
        // A transport whose `log_with` does not filter (the trait's
        // default) leaves nothing out.
        assert_eq!(preview, Some((lines.len(), o - TRANSCRIPT_STEP_BYTES)));

        // The read ends after the snapshot came: no preview.
        let pipe = Pipe::default();
        *pipe.output.lock().unwrap() = Some(output.clone());
        pipe.hold_logs.store(true, Ordering::SeqCst);
        let mut h = Harness::start_on(pipe, output.len() as u64, Start::default());
        h.sync();
        h.release_logs();
        assert!(h.seen.iter().any(|u| matches!(u, Update::Dialogs(_))));
        assert_eq!(h.count(|u| matches!(u, Update::Preview { .. })), 0);

        // Resumed: nothing is read before the offset.
        let pipe = Pipe::default();
        *pipe.output.lock().unwrap() = Some(output.clone());
        let start = Start {
            sync: Rc::default(),
            resume: Some(output.len() as u64),
        };
        let h = Harness::start_on(pipe, output.len() as u64, start);
        assert_eq!(h.pipe.logs.load(Ordering::SeqCst), 0);
        assert_eq!(h.count(|u| matches!(u, Update::Preview { .. })), 0);
    }

    /// The preview is read only filtered: a host whose babysit rejects the
    /// filter (older than 0.30.0) or is known to gets none, and its plain
    /// output is not read for it (megabytes of `get_messages` responses
    /// would compete with the snapshot). The dialog scan still reads it
    /// plain, and the session syncs.
    #[test]
    fn a_host_without_filters_gets_no_preview() {
        let output = jsonl(&[
            json!({"type": "agent_start"}),
            json!({"type": "message_end", "message": {"role": "user", "content": "hi"}}),
        ]);
        for known in [false, true] {
            let pipe = Pipe::default();
            *pipe.output.lock().unwrap() = Some(output.clone());
            pipe.old.store(true, Ordering::SeqCst);
            if known {
                pipe.set_log_filter_unsupported("local");
            }
            let mut h = Harness::start_on(pipe, output.len() as u64, Start::default());
            h.sync();
            assert_eq!(h.count(|u| matches!(u, Update::Preview { .. })), 0);
            assert!(h.pipe.log_filter_unsupported("local"));
            // The scan's one plain read (the output is one chunk); the
            // preview read nothing plain.
            assert_eq!(h.pipe.logs.load(Ordering::SeqCst), 1, "known: {known}");
            let rejected = h.pipe.filtered_logs.load(Ordering::SeqCst);
            if known {
                assert_eq!(rejected, 0);
            } else {
                assert!((1..=2).contains(&rejected), "{rejected}");
            }
            assert_eq!(h.count(|u| matches!(u, Update::Reset { .. })), 1);
            assert_eq!(h.count(|u| matches!(u, Update::Dialogs(_))), 1);
        }
    }
}

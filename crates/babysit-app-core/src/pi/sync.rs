//! Opening a deck session that runs, without lost or duplicated lines.
//!
//! The transcript is built from the session's babysit output only, as a
//! read-only replay builds it ([`crate::tail`]): the output is the one
//! source of truth. pi is spoken to only to send the user's input and to
//! ask for the status line (`get_state`, `get_session_stats`); what pi
//! holds but never printed (a conversation it loaded at start) is not
//! shown.
//!
//! 1. `status` gives the output size O.
//! 2. O can be inside a line still being written: attach from O - 1 and
//!    drop everything through the first LF; the attach's first line
//!    starts at E ([`Lines::at_end`]). Every byte read advances the
//!    offset. Alongside, about [`TRANSCRIPT_STEP_BYTES`] of the lines that
//!    start before O are read ([`read_window`], leaving out [`TRANSCRIPT_SKIP`]
//!    when the host's babysit can: earlier while no line starts in what
//!    was read, and while the lines kept hold less than that step):
//!    the window, which starts the transcript
//!    ([`Update::Window`]), read up to E (the gap after it once E is known,
//!    see [`Opening`]). A window or gap read that has not finished within
//!    [`WINDOW_READ_TIMEOUT`] fails as one that could not be read. The lines the attach reads before the window was
//!    sent are held and sent right after it, in order; the window ends
//!    where the attach's first line starts, so nothing is lost or
//!    duplicated. Every later line is sent as it comes
//!    ([`Update::Frame`]). The engine loads the output before the window
//!    when the user scrolls to the top, as for a read-only transcript.
//! 3. An attachment starts with `get_state` and `get_session_stats` (the
//!    status line), until one has worked; a later one with a `get_state`
//!    probe. A watchdog guards every attachment: when none of the commands
//!    it started with is answered within [`SYNC_TIMEOUT`] (the input can
//!    get lost on its way to pi), they are sent again on the same
//!    attachment; when that goes unanswered for
//!    [`crate::driver::REATTACH_TIMEOUT`] too, the driver attaches again
//!    (step 6). The answer comes after the output the attachment catches up
//!    on, so while that output still arrives the watchdog starts over
//!    instead ([`CatchUp`]). An attachment works once it read something; the
//!    transcript is live ([`Update::Synced`]) once the window was sent and
//!    an attachment works.
//! 4. pi may still wait for an extension dialog it asked before the
//!    window. Once the window was read, the output before it (before O
//!    when the window could not be read) is read backwards in growing
//!    chunks (`babysit log`, read-only, leaving out [`DIALOG_SCAN_SKIP`];
//!    [`scan_before`]) until its lines count [`DIALOG_SCAN_BYTES`], at most
//!    [`DIALOG_SCAN_MAX_BYTES`] of output. What it,
//!    the window and the lines read since say about dialogs
//!    ([`scan_dialogs`]) follows as [`Update::Dialogs`] once the window
//!    was sent and pi answered `get_state` (whether a run is active): a
//!    dialog asked in a run is resolved once that run settles. pi does not
//!    say when another client answered a dialog outside a run, so such a
//!    dialog shows as pending until it times out, is answered here or the
//!    session ends. (The engine also keeps the dialogs a session left
//!    pending, see
//!    [`RequestScan::restore`](crate::agent::RequestScan::restore).)
//! 5. A `message_update` for a run already streaming creates a placeholder
//!    (see the reducer).
//! 6. When the attach ends while the session still runs, attach again from
//!    the current offset, sooner after progress and backing off while
//!    attaches end without output. An outage is reported once ([`Link`]).
//!    The pauses before attaching again (and between tries of the first
//!    `status`, which is asked for as long as the driver runs) end early
//!    when the engine's [`Wake`] says the network may work again.
//!    When the session stopped, or the engine says it ended
//!    ([`EndSignal`]), read the rest of its output ([`read_rest`]) and
//!    report it. When its output is shorter than the offset (it
//!    restarted), start over from the end of the output (steps 2 to 4).
//!
//! A transcript kept by the engine when it switched away resumes instead
//! ([`Start::resume`]): attach from the offset after its last applied line,
//! without `status` and without reading a window, and send every line from
//! there (its dialogs are in the transcript already), reporting
//! [`Update::Resumed`] once the attachment read something. A `status`
//! running alongside checks the offset, as it does for every attachment
//! that reads on from one (step 6): when the output is shorter
//! (restarted) or more than [`MAX_CATCH_UP`] bytes longer, the driver
//! starts over from the end of the output, as on a first open.
//!
//! Commands ([`Command`]) are written only while attached; their reply says
//! whether the write succeeded. A command that arrives while not attached is
//! refused, never queued for a later attachment. (The engine's outbox sends
//! prompts and dialog answers with `babysit send --key` instead, without an
//! attachment; it falls back to these commands where babysit has no keyed
//! send. The responses to what it sends come through here: see
//! [`SyncState::expect_response`].)
//!
//! What is pi's here: the lines a transcript leaves out ([`TRANSCRIPT_SKIP`],
//! [`DIALOG_SCAN_SKIP`]), the status commands, the command ids and
//! dialogs. Reading the window, following from an offset, skip markers,
//! reconnecting and resuming are the generic [`crate::tail`],
//! [`crate::driver`] and [`crate::framing`].
//!
//! [`SyncState`] is the pure part; [`run_session`] drives it over a
//! [`Transport`].

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use anyhow::{Context as _, Result};
use futures::channel::mpsc::{TryRecvError, UnboundedReceiver, UnboundedSender};
use futures::channel::oneshot;
use futures::future::{FutureExt as _, LocalBoxFuture};
use futures::{AsyncWriteExt, StreamExt, pin_mut};
use serde_json::Value;

use crate::agent::client_prefix;
use crate::driver::NoticeLevel;
#[cfg(test)]
use crate::driver::RETRY_MAX;
use crate::driver::{ConnState, EndSignal};
use crate::driver::{
    Link, Pause, Refuse, Timing, ended, exited, pause, read_rest, rest_unread, status_with_retries,
};
use crate::framing::{Frame, Framer};
use crate::pi::reducer::{dialog_mark, scan_dialogs};
use crate::pi::rpc::{Kind, Line, command, id_text, is_compaction, read_response, response_head};
use crate::pi::{DIALOG_SCAN_SKIP, TRANSCRIPT_SKIP};
use crate::tail::{Earlier, TRANSCRIPT_STEP_BYTES, read_earlier, read_window};
use crate::transport::{LogFilter, SessionRef, SessionStatus, Transport};
use crate::update::Update;
use crate::wake::Wake;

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

/// Command ids, whether the transcript holds its window, and what decides
/// the dialogs until they are reported.
#[derive(Debug, Clone)]
pub struct SyncState {
    prefix: String,
    /// The next generated id is `<prefix>-<next_id>`; every one below it
    /// was ours (see [`SyncState::is_ours`]).
    next_id: u64,
    /// Ids our callers gave their commands, until answered, the stream
    /// starts over past where their answers may be ([`Self::resync`]) or
    /// more came after them ([`GivenIds`]).
    given: GivenIds,
    /// The transcript holds its window and every line read since (the
    /// window was sent, or a kept transcript resumes): lines are sent as
    /// they come, not held.
    synced: bool,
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
    /// The options of `$.current.model_settings`: the models pi offers
    /// (`get_available_models`) and the current model's thinking levels
    /// (`get_available_thinking_levels`).
    models_refresh: Refresh,
    levels_refresh: Refresh,
    /// Long responses to other clients skipped without parsing them (see
    /// [`SyncState::on_frame`]).
    pub skipped: u64,
    /// What of the output before the window decides which dialogs are open
    /// ([`dialog_mark`]), once read (step 4).
    before: Option<Vec<Line>>,
    /// The same of the window, once sent.
    window: Option<Vec<Line>>,
    /// The same of the lines read on the attach, until the open dialogs
    /// were reported.
    since: Vec<Line>,
    /// pi's `isStreaming` in the last answer to our `get_state` before the
    /// dialogs were reported: whether a run is active.
    streaming: Option<bool>,
    /// The open dialogs were reported.
    dialogs_done: bool,
}

/// The ids callers gave their commands ([`SyncState::expect_response`]):
/// at most [`MAX_GIVEN_IDS`], the oldest forgotten first. An answer that
/// never comes (pi lost the command, or the answer is in output the
/// transcript did not read) would otherwise keep its id forever.
#[derive(Debug, Clone, Default)]
struct GivenIds {
    /// Oldest first.
    order: VecDeque<String>,
    set: HashSet<String>,
}

/// The most ids callers gave that [`GivenIds`] keeps.
const MAX_GIVEN_IDS: usize = 1024;

impl GivenIds {
    fn insert(&mut self, id: String) {
        if !self.set.insert(id.clone()) {
            return;
        }
        self.order.push_back(id);
        while self.order.len() > MAX_GIVEN_IDS {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
    }

    fn contains(&self, id: &str) -> bool {
        self.set.contains(id)
    }

    fn remove(&mut self, id: &str) {
        if self.set.remove(id) {
            self.order.retain(|i| i != id);
        }
    }

    fn clear(&mut self) {
        self.order.clear();
        self.set.clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.order.len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.order.is_empty()
    }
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
            given: GivenIds::default(),
            synced: false,
            unanswered: HashSet::new(),
            answered: false,
            stats_refresh: Refresh::default(),
            state_refresh: Refresh::default(),
            models_refresh: Refresh::default(),
            levels_refresh: Refresh::default(),
            skipped: 0,
            before: None,
            window: None,
            since: Vec::new(),
            streaming: None,
            dialogs_done: false,
        }
    }

    /// The window was sent, with its [`dialog_mark`]s in order: lines are
    /// sent as they come from now on. Returns the open dialogs when they
    /// are due now (see [`Self::open_dialogs`]).
    pub fn window_sent(&mut self, marks: Vec<Line>) -> Option<Update> {
        self.synced = true;
        self.window = Some(marks);
        self.open_dialogs()
    }

    /// The output before the window was read: its [`dialog_mark`]s, in
    /// order (`None`: it could not be). Returns the open dialogs when they
    /// are due now (see [`Self::open_dialogs`]).
    pub fn scanned(&mut self, marks: Option<Vec<Line>>) -> Option<Update> {
        self.before = Some(marks.unwrap_or_default());
        self.open_dialogs()
    }

    /// The dialogs asked before the window that pi may still wait for
    /// (possibly none), once the window was sent, the output before it was
    /// read and pi answered our `get_state`: once, `None` before and after.
    pub fn open_dialogs(&mut self) -> Option<Update> {
        if !self.synced || self.dialogs_done || self.before.is_none() || self.window.is_none() {
            return None;
        }
        let streaming = self.streaming?;
        self.dialogs_done = true;
        let before = self.before.take().unwrap_or_default();
        let window = self.window.take().unwrap_or_default();
        let since = std::mem::take(&mut self.since);
        Some(Update::Dialogs(scan_dialogs(
            before.iter().chain(&window).chain(&since),
            streaming,
        )))
    }

    pub fn is_synced(&self) -> bool {
        self.synced
    }

    /// The transcript these ids belong to was kept and continues from
    /// where it stopped: every line is sent, and its dialogs are in it
    /// already.
    pub fn resume(&mut self) {
        self.synced = true;
        self.dialogs_done = true;
        self.before = None;
        self.window = None;
        self.since = Vec::new();
    }

    /// The stream position moved where the transcript does not continue:
    /// start over with a window at the new position, and find the dialogs
    /// still open from the output before it (step 4). The answers to the
    /// ids callers gave may be in the output skipped, or in the window,
    /// which leaves out responses: those ids are forgotten (the engine's
    /// outbox gives those of its entries still on their way again once
    /// the driver reports that it starts over, `ConnState::Connecting`).
    pub fn resync(&mut self) {
        self.given.clear();
        self.synced = false;
        self.before = None;
        self.window = None;
        self.since = Vec::new();
        self.streaming = None;
        self.dialogs_done = false;
    }

    /// A new attachment: what was written on the previous one says nothing
    /// about this one, and its answers may never come.
    pub fn attached(&mut self) {
        self.unanswered.clear();
        self.answered = false;
        for refresh in self.refreshes() {
            refresh.outstanding = None;
        }
    }

    fn refreshes(&mut self) -> [&mut Refresh; 4] {
        [
            &mut self.stats_refresh,
            &mut self.state_refresh,
            &mut self.models_refresh,
            &mut self.levels_refresh,
        ]
    }

    /// A command written when the current attachment started was answered.
    pub fn sync_answered(&self) -> bool {
        self.answered
    }

    /// Whether a response with `id` answers one of our commands: a
    /// generated `<prefix>-<n>` below the next one, or an id a caller gave
    /// and that was not answered yet. Generated ids need no record, so
    /// nothing grows with the commands sent.
    pub(crate) fn is_ours(&self, id: &str) -> bool {
        let generated = id
            .strip_prefix(self.prefix.as_str())
            .and_then(|rest| rest.strip_prefix('-'))
            .and_then(|n| n.parse::<u64>().ok())
            .is_some_and(|n| n >= 1 && n < self.next_id);
        generated || self.given.contains(id)
    }

    /// A command with id `id` reaches the session another way (the
    /// engine's outbox sends it with `babysit send --key`): its response is
    /// ours, and applied as such, until it comes (or the id is forgotten,
    /// see [`GivenIds`] and [`Self::resync`]).
    pub fn expect_response(&mut self, id: &str) {
        self.given.insert(id.to_owned());
    }

    /// Assigns an id unless the command has one, records it as ours and
    /// returns the JSONL bytes to write. A command that is not a JSON
    /// object is refused: pi reads only objects, and it has nowhere to put
    /// an id.
    pub fn prepare(&mut self, cmd: Value) -> Result<Vec<u8>, String> {
        Ok(self.prepare_with_id(cmd)?.1)
    }

    /// One of the driver's own commands, an object: see [`Self::prepare`].
    fn prepare_own(&mut self, cmd: Value) -> (String, Vec<u8>) {
        self.prepare_with_id(cmd)
            .expect("the driver's commands are objects")
    }

    /// [`SyncState::prepare`], and the command's id (as [`id_text`] writes
    /// it: a caller may give any JSON id).
    fn prepare_with_id(&mut self, mut cmd: Value) -> Result<(String, Vec<u8>), String> {
        let Some(obj) = cmd.as_object_mut() else {
            return Err(format!(
                "a pi command is a JSON object, not `{}`: not sent",
                crate::transcript::one_line(&cmd.to_string(), 60)
            ));
        };
        let ty = obj.get("type").and_then(Value::as_str).map(str::to_owned);
        let given = obj.get("id").and_then(id_text);
        let id = if ty.as_deref() == Some("extension_ui_response") {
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
                    obj.insert("id".to_owned(), Value::String(id.clone()));
                    id
                }
            }
        };
        let mut bytes = serde_json::to_vec(&cmd).expect("serializable");
        bytes.push(b'\n');
        Ok((id, bytes))
    }

    /// `cmd` prepared as one of the commands that start an attachment,
    /// which the watchdog waits for an answer to.
    fn prepare_probe(&mut self, cmd: Value) -> Vec<u8> {
        let (id, bytes) = self.prepare_own(cmd);
        if !self.answered {
            self.unanswered.insert(id);
        }
        bytes
    }

    /// Commands an attachment starts with until one has worked (and a
    /// kept transcript's, when it resumes): the state and the session stats
    /// (the status line), which the lines read may not bring.
    pub fn start_commands(&mut self) -> Vec<Vec<u8>> {
        vec![
            self.prepare_probe(command::get_state()),
            self.prepare_probe(command::get_session_stats()),
        ]
    }

    /// The command that checks a later attachment: pi's answer shows that
    /// it reads what this attachment writes.
    pub fn probe_commands(&mut self) -> Vec<Vec<u8>> {
        vec![self.prepare_probe(command::get_state())]
    }

    /// Notes what `line` makes the status line need (see
    /// [`crate::pi::stats`]): the session stats after each assistant
    /// message and each compaction (its `compaction_end` and the
    /// `compactionSummary` message after it), and the state too (model, thinking level) once a run
    /// settles or the model or thinking level was changed (our successful
    /// `set_model`, `cycle_model`, `set_thinking_level` or
    /// `cycle_thinking_level`); and the thinking levels after each of our
    /// `get_state` answers (the model may have changed). Never on a timer.
    /// The commands come from [`SyncState::take_refresh`].
    pub fn refresh_after(&mut self, line: &Line) {
        let Line::Json(r) = line else {
            return;
        };
        match &r.kind {
            // A compaction changes the context the line shows: pi tells
            // the new one in its stats (first unknown, then the next
            // assistant message's).
            Kind::MessageEnd(m) if matches!(m.role.as_str(), "assistant" | "compactionSummary") => {
                self.stats_refresh.wanted = true
            }
            Kind::Unknown if is_compaction(&r.raw) => self.stats_refresh.wanted = true,
            Kind::AgentSettled { .. } => {
                self.state_refresh.wanted = true;
                self.stats_refresh.wanted = true;
            }
            Kind::Response(resp) if resp.success => match resp.command.as_deref() {
                Some("get_state") => self.levels_refresh.wanted = true,
                Some(
                    "set_model" | "cycle_model" | "set_thinking_level" | "cycle_thinking_level",
                ) => self.state_refresh.wanted = true,
                _ => {}
            },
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
            let (id, bytes) = self.prepare_own(command::get_state());
            self.state_refresh.sent(id);
            out.push(bytes);
        }
        if self.stats_refresh.due() {
            let (id, bytes) = self.prepare_own(command::get_session_stats());
            self.stats_refresh.sent(id);
            out.push(bytes);
        }
        if self.models_refresh.due() {
            let (id, bytes) = self.prepare_own(command::get_available_models());
            self.models_refresh.sent(id);
            out.push(bytes);
        }
        if self.levels_refresh.due() {
            let (id, bytes) = self.prepare_own(command::get_available_thinking_levels());
            self.levels_refresh.sent(id);
            out.push(bytes);
        }
        out
    }

    /// Classifies one framed line read from the session: the line, parsed,
    /// when the transcript applies it. A long line that starts as another
    /// client's answer to `get_messages` (the whole conversation, which a
    /// transcript omits, see [`crate::pi::TRANSCRIPT_SKIP`]) is skipped
    /// from its first keys, without parsing it.
    pub fn on_frame(&mut self, bytes: &[u8]) -> Option<Line> {
        if bytes.len() >= BIG_LINE
            && response_head(bytes)
                .flatten()
                .is_some_and(|id| !self.is_ours(id))
            && head_has(bytes, br#""command":"get_messages""#)
        {
            self.skipped += 1;
            return None;
        }
        self.on_line(Line::parse(bytes))
    }

    /// Classifies one line read from the session: every line is the
    /// transcript's (another client's response too; the records it omits
    /// are left out by the reducer, see [`crate::pi::omitted`]).
    pub fn on_line(&mut self, line: Line) -> Option<Line> {
        if let Line::Json(r) = &line
            && let Kind::Response(resp) = &r.kind
        {
            if let Some(id) = &resp.id
                && self.unanswered.contains(id)
            {
                self.answered = true;
                self.unanswered.clear();
                // pi reads this attachment: ask for the models it offers
                // now (they may have changed since the last attachment).
                self.models_refresh.wanted = true;
            }
            let ours = resp.id.as_deref().is_some_and(|id| self.is_ours(id));
            if let Some(id) = &resp.id {
                self.given.remove(id);
                for refresh in self.refreshes() {
                    if refresh.outstanding.as_ref() == Some(id) {
                        refresh.outstanding = None;
                    }
                }
            }
            match &resp.id {
                Some(_) if !ours => return Some(line), // another client's
                Some(_) => {
                    // Whether a run is active, for the dialogs before the
                    // window (step 4).
                    if !self.dialogs_done && resp.command.as_deref() == Some("get_state") {
                        let streaming = resp
                            .data
                            .as_ref()
                            .and_then(|d| d.get("isStreaming"))
                            .and_then(Value::as_bool);
                        self.streaming = Some(streaming.unwrap_or(false));
                    }
                    return Some(line);
                }
                None => {}
            }
        }
        // Until the open dialogs are reported, what decides them is kept.
        if !self.dialogs_done
            && let Some(mark) = dialog_mark(&line)
        {
            self.since.push(mark);
        }
        Some(line)
    }
}

/// How much of the output before the window is read for dialogs pi may
/// still wait for (step 4): reading stops at the first line boundary past
/// this much. A line it reads counts whole, a line it leaves out
/// ([`DIALOG_SCAN_SKIP`]: babysit sends a skip marker; or a command
/// response on a host that leaves out nothing) at most
/// [`DIALOG_SCAN_SKIPPED_COUNT`]: a dialog that waits blocks its run, so
/// little output follows it, but a single command response can be
/// megabytes.
pub const DIALOG_SCAN_BYTES: u64 = 128 * 1024;

/// What a line the dialog scan leaves out counts toward
/// [`DIALOG_SCAN_BYTES`] at most.
pub const DIALOG_SCAN_SKIPPED_COUNT: u64 = 4 * 1024;

/// The most of the output before the window read for dialogs, in bytes of
/// the output (the lines left out included).
pub const DIALOG_SCAN_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// The first chunk read backwards for dialogs; each next one is twice as
/// large, up to [`DIALOG_SCAN_MAX_CHUNK`].
const DIALOG_SCAN_CHUNK: u64 = 64 * 1024;
const DIALOG_SCAN_MAX_CHUNK: u64 = 4 * 1024 * 1024;

/// The [`dialog_mark`]s of the output before `until` (step 4), in order:
/// read backwards in chunks, each reading the whole lines that start in it
/// but those [`DIALOG_SCAN_SKIP`] leaves out (when the host's babysit
/// can), until they count [`DIALOG_SCAN_BYTES`], [`DIALOG_SCAN_MAX_BYTES`]
/// of output in all was covered, or the output's start.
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
        counted += earlier
            .skipped
            .iter()
            .map(|&n| n.min(DIALOG_SCAN_SKIPPED_COUNT))
            .sum::<u64>();
        let mut marks = Vec::new();
        for f in &earlier.frames {
            let len = f.end - f.start;
            let framed = read_response(&f.bytes);
            if framed.is_response() {
                counted += len.min(DIALOG_SCAN_SKIPPED_COUNT);
                continue;
            }
            counted += len;
            marks.extend(framed.into_line().as_ref().and_then(dialog_mark));
        }
        chunks.push(marks);
        // A chunk inside one long line has no line of its own: the next
        // one reads that line whole.
        until = earlier.first_line.unwrap_or(from);
        step = (step * 2).min(DIALOG_SCAN_MAX_CHUNK);
    }
    Ok(chunks.into_iter().rev().flatten().collect())
}

/// Lines at least this long are checked for another client's answer to
/// `get_messages` before they are parsed (see [`SyncState::on_frame`]).
const BIG_LINE: usize = 64 * 1024;

/// Whether the first KiB of `bytes` holds `needle` (a response has its
/// `command` before its `data`).
fn head_has(bytes: &[u8], needle: &[u8]) -> bool {
    bytes[..bytes.len().min(1024)]
        .windows(needle.len())
        .any(|w| w == needle)
}

/// How [`run_session_from`] starts.
#[derive(Debug, Clone, Default)]
pub struct Start {
    /// Command ids and what decides the dialogs. Shared with the caller,
    /// which keeps them with its transcript to resume it later.
    pub sync: Rc<RefCell<SyncState>>,
    /// Resume a transcript kept before: every line before this offset (the
    /// start of a line) is applied to it, and none after. `None`: open from
    /// `status` and a window.
    pub resume: Option<u64>,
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

/// An attachment (a resumed transcript's, or one after a disconnect)
/// catches up from its offset while at most this much output came after it.
/// With more, the driver starts over from the end of the output with a
/// window of about the same size, so what a reconnect transfers does not
/// grow with the time away; scrolling up reads what is between.
pub const MAX_CATCH_UP: u64 = TRANSCRIPT_STEP_BYTES;

/// Whether an attachment still reads output that was there when it started.
/// pi's answers come after that output: until it was read, a missing answer
/// says nothing about the attachment as long as output arrives. Output
/// past it does not count, so a session that never stops printing cannot
/// hide that the commands written to it got lost.
struct CatchUp {
    /// The output's size when the attachment started; `None` until `status`
    /// answered.
    until: Option<u64>,
    /// Such output arrived since the watchdog was last armed.
    moved: bool,
}

impl CatchUp {
    /// `checking`: a `status` that will say how much output there is runs.
    fn new(checking: bool) -> Self {
        Self {
            until: (!checking).then_some(0),
            moved: false,
        }
    }

    /// `status` answered (0: it failed).
    fn known(&mut self, output_bytes: u64) {
        self.until = Some(output_bytes);
    }

    /// Output from `offset` on arrived.
    fn read(&mut self, offset: u64) {
        self.moved |= self.until.is_none_or(|until| offset < until);
    }

    /// The watchdog fired: whether it starts over.
    fn take_moved(&mut self) -> bool {
        std::mem::take(&mut self.moved)
    }
}

impl Refuse for Command {
    fn refuse(self) {
        self.answer(Err("not connected: not sent".into()));
    }
}

/// What happened while attached.
enum Event {
    Read(std::io::Result<usize>),
    Command(Option<Command>),
    Ended(SessionStatus),
    /// The commands an attachment started with went unanswered for
    /// [`SYNC_TIMEOUT`].
    Unanswered,
    /// The `status` checking the offset an attachment reads on from.
    Checked(Result<SessionStatus>),
    Opening(OpenEvent),
}

/// What reading the start of a transcript brought (steps 2 and 4).
enum OpenEvent {
    /// The window was read.
    Windowed(Result<Earlier>),
    /// The lines from the window's end to the attach's first line.
    Gap(Result<Earlier>),
    /// The output before the window was read: its dialog marks; `None`: it
    /// could not be.
    Scanned(Option<Vec<Line>>),
}

/// Reading the start of a transcript whose attach starts at offset `at`
/// (steps 2 and 4), on a first open or when starting over. Polled alongside
/// the attach, between attaches and before the first one worked: an attach
/// that fails does not keep the window from showing.
///
/// `at` (the output's size) can be inside a line still being written, so
/// the attach starts at `at - 1` and drops everything through the first LF
/// ([`Lines::at_end`]); its first line starts at E. The window reads the
/// lines that start before `at` (the one holding byte `at - 1`, which ends
/// at E, included once complete); when it ends before E (that line was not
/// complete yet when it was read), the gap up to E is read once E is
/// known. Between attaches with E not known yet, the next attach starts at
/// the window's end instead.
struct Opening<'a, T> {
    transport: &'a T,
    session: SessionRef,
    at: u64,
    /// Times the window and gap reads ([`WINDOW_READ_TIMEOUT`]).
    timing: Timing,
    /// Reads the window.
    window: Option<LocalBoxFuture<'a, Result<Earlier>>>,
    /// The window, read and not sent yet.
    read: Option<Result<Earlier>>,
    /// Reads the gap from the window's end to E.
    gap: Option<LocalBoxFuture<'a, Result<Earlier>>>,
    /// Reads the output before the window for dialogs, once the window was
    /// read: up to the window's first line, or up to `at` when the window
    /// could not be read.
    scan: Option<LocalBoxFuture<'a, Option<Vec<Line>>>>,
    /// Where the gap ends: E.
    gap_until: u64,
    /// The gap could not be read: the notice sent after the window.
    gap_failed: Option<String>,
    /// The window was sent.
    sent: bool,
}

impl<'a, T: Transport> Opening<'a, T> {
    /// Starts reading the window before `at`: about
    /// [`TRANSCRIPT_STEP_BYTES`] of the lines it shows ([`read_window`]),
    /// within [`WINDOW_READ_TIMEOUT`].
    fn new(transport: &'a T, session: &SessionRef, at: u64, timing: &Timing) -> Self {
        let s = session.clone();
        let timer = timing.sleep(WINDOW_READ_TIMEOUT);
        let window = async move {
            if at == 0 {
                return Ok(Earlier::default());
            }
            let read = read_window(transport, &s, at, TRANSCRIPT_STEP_BYTES, TRANSCRIPT_SKIP);
            within(read, timer).await
        }
        .boxed_local();
        Self {
            transport,
            session: session.clone(),
            at,
            timing: timing.clone(),
            window: Some(window),
            read: None,
            gap: None,
            scan: None,
            gap_until: 0,
            gap_failed: None,
            sent: false,
        }
    }

    /// Nothing more to read or send.
    fn done(&self) -> bool {
        self.sent && self.window.is_none() && self.gap.is_none() && self.scan.is_none()
    }

    fn poll_event(&mut self, cx: &mut std::task::Context<'_>) -> Poll<OpenEvent> {
        if let Some(w) = &mut self.window
            && let Poll::Ready(r) = w.as_mut().poll(cx)
        {
            self.window = None;
            return Poll::Ready(OpenEvent::Windowed(r));
        }
        if let Some(g) = &mut self.gap
            && let Poll::Ready(r) = g.as_mut().poll(cx)
        {
            self.gap = None;
            return Poll::Ready(OpenEvent::Gap(r));
        }
        if let Some(s) = &mut self.scan
            && let Poll::Ready(marks) = s.as_mut().poll(cx)
        {
            self.scan = None;
            return Poll::Ready(OpenEvent::Scanned(marks));
        }
        Poll::Pending
    }

    /// Handles what was read; true when the window was sent now. `attached`:
    /// an attach is running (see [`Self::progress`]).
    fn on_event(
        &mut self,
        ev: OpenEvent,
        lines: &mut Lines,
        sync: &RefCell<SyncState>,
        send: &impl Fn(Update),
        attached: bool,
    ) -> bool {
        match ev {
            OpenEvent::Windowed(r) => {
                let until = match &r {
                    Ok(w) => w.first_line.unwrap_or(w.from),
                    // The transcript starts at the attach.
                    Err(_) => self.at,
                };
                let (t, s) = (self.transport, self.session.clone());
                self.scan = Some(
                    async move {
                        match scan_before(t, &s, until).await {
                            Ok(marks) => Some(marks),
                            Err(e) => {
                                eprintln!(
                                    "babysit-app: reading the output before the window: {e:#}"
                                );
                                None
                            }
                        }
                    }
                    .boxed_local(),
                );
                self.read = Some(r);
            }
            OpenEvent::Gap(r) => {
                self.read = Some(match (self.read.take(), r) {
                    (Some(Ok(mut w)), Ok(gap)) => {
                        w.frames.extend(gap.frames);
                        // Every line that starts before E was read.
                        w.end = gap.end.max(self.gap_until);
                        Ok(w)
                    }
                    (Some(Ok(mut w)), Err(e)) => {
                        // The window stays (the dialog scan covers only
                        // the output before it, so its dialogs are
                        // reported from it): only the lines from its end
                        // to E are missing, which a notice says.
                        self.gap_failed = Some(format!(
                            "the output from offset {} to {} could not be read: {e:#}",
                            w.end, self.gap_until
                        ));
                        w.end = self.gap_until;
                        Ok(w)
                    }
                    (read, _) => read.unwrap_or_else(|| Err(anyhow::anyhow!("no window"))),
                });
            }
            OpenEvent::Scanned(marks) => {
                if let Some(u) = sync.borrow_mut().scanned(marks) {
                    send(u);
                }
            }
        }
        self.progress(lines, sync, send, attached)
    }

    /// Sends the window once it was read and reaches the attach's first
    /// line (E), reading the gap to E first when it ends before; true when
    /// it was sent now. Not `attached` and E not known: the next attach
    /// starts at the window's end.
    fn progress(
        &mut self,
        lines: &mut Lines,
        sync: &RefCell<SyncState>,
        send: &impl Fn(Update),
        attached: bool,
    ) -> bool {
        if self.sent || self.gap.is_some() {
            return false;
        }
        let Some(read) = &self.read else {
            return false;
        };
        let first = match (lines.first, read) {
            (Some(first), _) => first,
            (None, Ok(w)) if !attached => {
                *lines = Lines::new(w.end);
                w.end
            }
            _ => return false,
        };
        if let Ok(w) = read
            && w.end < first
        {
            let (t, s, from) = (self.transport, self.session.clone(), w.end);
            let timer = self.timing.sleep(WINDOW_READ_TIMEOUT);
            self.gap_until = first;
            self.gap =
                Some(
                    async move {
                        within(read_earlier(t, &s, from, first, TRANSCRIPT_SKIP), timer).await
                    }
                    .boxed_local(),
                );
            return false;
        }
        self.sent = true;
        let read = self.read.take().expect("read");
        let gap_failed = self.gap_failed.take();
        if let Some(d) = lines.send_window(&mut sync.borrow_mut(), read, gap_failed, first, send) {
            send(d);
        }
        true
    }

    /// Reads and sends the window without an attach (one that failed, or a
    /// session that ended), as far as it can without the attach's first
    /// line.
    async fn settle(
        &mut self,
        lines: &mut Lines,
        sync: &RefCell<SyncState>,
        send: &impl Fn(Update),
    ) {
        loop {
            self.progress(lines, sync, send, false);
            let ev = if let Some(w) = self.window.take() {
                OpenEvent::Windowed(w.await)
            } else if let Some(g) = self.gap.take() {
                OpenEvent::Gap(g.await)
            } else {
                return;
            };
            self.on_event(ev, lines, sync, send, false);
        }
    }
}

/// How long reading a deck transcript's window, or the gap from its end to
/// the attach's first line, may take: a read that has not finished by then
/// (a `babysit log` that hangs) fails as one that could not be read. The
/// transcript then starts at the attach, with a notice (scrolling up reads
/// the output before it again), or the window shows with a notice that
/// says which lines are missing.
pub const WINDOW_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// `read`, failing when it has not finished once `timer` fires (after
/// [`WINDOW_READ_TIMEOUT`]). Failing drops the read, which ends its
/// `babysit log`.
async fn within<R>(
    read: impl Future<Output = Result<R>>,
    timer: LocalBoxFuture<'static, ()>,
) -> Result<R> {
    pin_mut!(read);
    match futures::future::select(read, timer).await {
        futures::future::Either::Left((r, _)) => r,
        futures::future::Either::Right(((), _)) => Err(anyhow::anyhow!(
            "no answer within {} s",
            WINDOW_READ_TIMEOUT.as_secs()
        )),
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
/// to: the status commands until an attachment has worked since the
/// transcript started (or resumed), else the probe (step 3).
fn start_commands(s: &mut SyncState, worked: bool) -> Vec<Vec<u8>> {
    if worked {
        s.probe_commands()
    } else {
        s.start_commands()
    }
}

/// The attach's output: where it is read to, and the lines read before the
/// window was sent (step 2).
struct Lines {
    framer: Framer,
    /// Dropping what comes before the attach's first line (see
    /// [`Lines::at_end`]).
    skipping: bool,
    /// Where the attach's first line starts, once known.
    first: Option<u64>,
    /// Lines read before the window was sent, in order.
    held: Vec<Frame>,
}

impl Lines {
    /// Reading from `offset`, the start of a line.
    fn new(offset: u64) -> Self {
        Self {
            framer: Framer::new(offset),
            skipping: false,
            first: Some(offset),
            held: Vec::new(),
        }
    }

    /// Reading from the end of the output, `at` bytes, which can be inside
    /// a line: from `at - 1`, dropping everything through the first LF (a
    /// LF at `at - 1` only, when a line ends there), as a read-only view
    /// starts ([`crate::tail::tail_start_within`]).
    fn at_end(at: u64) -> Self {
        if at == 0 {
            return Self::new(0);
        }
        Self {
            framer: Framer::new(at - 1),
            skipping: true,
            first: None,
            held: Vec::new(),
        }
    }

    fn offset(&self) -> u64 {
        self.framer.offset()
    }

    /// Handles output read from the session: every complete line through
    /// `sync`, sent once the transcript holds its window and held before,
    /// then (once sent) the offset the updates cover and the open dialogs
    /// when due.
    fn push(&mut self, sync: &mut SyncState, bytes: &[u8], send: &impl Fn(Update)) {
        let mut frames = self.framer.push(bytes);
        if self.skipping && !frames.is_empty() {
            let partial = frames.remove(0);
            self.skipping = false;
            self.first = Some(partial.end);
        }
        for frame in frames {
            let Some(line) = sync.on_frame(&frame.bytes) else {
                continue;
            };
            sync.refresh_after(&line);
            if sync.is_synced() {
                send(Update::Frame {
                    bytes: frame.bytes,
                    start: frame.start,
                    end: frame.end,
                });
            } else {
                self.held.push(frame);
            }
        }
        if sync.is_synced() {
            // After the last complete line: what the updates sent so far
            // cover.
            send(Update::Offset(self.framer.committed()));
            if let Some(d) = sync.open_dialogs() {
                send(d);
            }
        }
    }

    /// The window was read (`read`, up to the attach's first line `first`;
    /// it starts there when it could not be): sends it, the notice
    /// `gap_failed` (the lines from its end to `first` could not be read),
    /// the lines held meanwhile, in order, and the offset they cover.
    /// Returns the open dialogs when they are due now.
    fn send_window(
        &mut self,
        sync: &mut SyncState,
        read: Result<Earlier>,
        gap_failed: Option<String>,
        first: u64,
        send: &impl Fn(Update),
    ) -> Option<Update> {
        let (frames, from) = match read {
            // Without command responses on a host that leaves out nothing.
            Ok(w) => (w.frames, w.from),
            Err(e) => {
                // The transcript starts at the attach; scrolling up reads
                // the output before it again.
                send(Update::Notice {
                    level: NoticeLevel::Warning,
                    text: format!("the output before offset {first} could not be read: {e:#}"),
                });
                (Vec::new(), first)
            }
        };
        let marks = frames
            .iter()
            .filter_map(|f| dialog_mark(&Line::parse(&f.bytes)))
            .collect();
        send(Update::Window { frames, from });
        if let Some(text) = gap_failed {
            send(Update::Notice {
                level: NoticeLevel::Warning,
                text,
            });
        }
        for f in self.held.drain(..) {
            send(Update::Frame {
                bytes: f.bytes,
                start: f.start,
                end: f.end,
            });
        }
        send(Update::Offset(self.framer.committed()));
        sync.window_sent(marks)
    }
}

/// The deck session ended with status `s`: sends the window when it is
/// still being read (`opening`), applies the output the attachment had not
/// delivered ([`read_rest`]), then reports the end.
async fn end_deck<T: Transport>(
    transport: &T,
    session: &SessionRef,
    s: SessionStatus,
    mut opening: Option<Opening<'_, T>>,
    lines: &mut Lines,
    sync: &RefCell<SyncState>,
    send: &impl Fn(Update),
) {
    // Nothing waits in a session that ended: no dialogs to report.
    if let Some(o) = &mut opening {
        o.settle(lines, sync, send).await;
    }
    let rest = read_rest(
        transport,
        session,
        lines.offset(),
        &LogFilter::default(),
        |bytes| {
            lines.push(&mut sync.borrow_mut(), bytes, send);
            true
        },
    )
    .await;
    // A window that waited for the attach's first line.
    if let Some(o) = &mut opening {
        o.settle(lines, sync, send).await;
    }
    if let Err(e) = rest {
        send(rest_unread(&e).into());
    }
    send(exited(s, lines.offset()).into());
}

/// Why a transcript cannot continue from `offset` with a session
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
    let send = &send;
    let end = ended(end).fuse();
    pin_mut!(end);
    let Start { sync, resume } = start;
    let mut opening = None;
    let mut lines = match resume {
        // The engine shows the transcript as it was; the attach says
        // whether the session still runs.
        Some(offset) => {
            sync.borrow_mut().resume();
            Lines::new(offset)
        }
        None => {
            // The header shows the state (`connecting…`), as for a
            // read-only session; the transcript gets no notice for it.
            send(Update::State(ConnState::Connecting));
            let status =
                status_with_retries(transport, &session, &|e| send(e.into()), timing).await;
            if !status.is_running() {
                send(Update::State(ConnState::Exited(status)));
                return Ok(());
            }
            // The window and the dialogs before it, read alongside.
            opening = Some(Opening::new(
                transport,
                &session,
                status.output_bytes,
                timing,
            ));
            Lines::at_end(status.output_bytes)
        }
    };
    // Resuming until an attachment proves to work.
    let mut resuming = resume.is_some();
    // An attachment worked since the transcript started (or resumed): later
    // ones start with the probe.
    let mut worked = false;
    // The next attachment reads on from an offset (not from the output's
    // end, as `status` just gave it).
    let mut reads_on = resume.is_some();
    // A kept transcript shows as reconnecting until it resumes.
    let mut link = Link::new(resuming);
    // A write failed part way: the next attachment ends that partial line
    // first, so pi reads it as one bad line and the next command whole.
    let mut torn = false;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        // Commands sent while not attached are refused, not queued.
        if !refuse_waiting(&mut commands) {
            return Ok(()); // the UI closed the session
        }
        let mut att = match transport.attach(&session, lines.offset()) {
            Ok(att) => att,
            Err(e) => {
                // The window shows all the same.
                if let Some(o) = &mut opening {
                    o.settle(&mut lines, &sync, send).await;
                }
                return Err(e).context("attach failed");
            }
        };
        let before = lines.offset();
        // Checks that offset alongside the attachment. Not while the start
        // of the transcript is still read: starting over would read it
        // again.
        let mut check = (std::mem::replace(&mut reads_on, true) && opening.is_none())
            .then(|| (before, transport.status(&session).boxed_local()));
        let mut catch_up = CatchUp::new(check.is_some());
        let mut first = Vec::new();
        if torn {
            first.push(b"\n".to_vec());
        }
        {
            let mut s = sync.borrow_mut();
            s.attached();
            first.extend(start_commands(&mut s, worked));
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
        // Where to start over from, and why.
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
                if let Some(o) = &mut opening
                    && let Poll::Ready(ev) = o.poll_event(cx)
                {
                    return Poll::Ready(Event::Opening(ev));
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
                    catch_up.read(lines.offset());
                    // What comes before the attach's first line is output
                    // babysit had (the attach starts a byte early): only
                    // what follows shows that the attachment reads on.
                    let past_first = !lines.skipping
                        || buf[..n]
                            .iter()
                            .position(|&b| b == b'\n')
                            .is_some_and(|i| i + 1 < n);
                    if !proven && past_first {
                        // Reported before what was read: a resumed
                        // transcript continues with those lines.
                        proven = true;
                        let back = link.proved();
                        if resuming {
                            resuming = false;
                            worked = true;
                            link.set_live();
                            send(Update::Resumed);
                        } else if sync.borrow().is_synced() {
                            worked = true;
                            link.set_live();
                            send(if back {
                                Update::State(ConnState::Live)
                            } else {
                                Update::Synced
                            });
                        }
                    }
                    let more = {
                        let mut s = sync.borrow_mut();
                        lines.push(&mut s, &buf[..n], send);
                        if s.sync_answered() {
                            watchdog = None;
                        }
                        s.take_refresh()
                    };
                    // The attach's first line is known now: the window may
                    // be complete.
                    if let Some(o) = &mut opening
                        && o.progress(&mut lines, &sync, send, true)
                        && proven
                        && !worked
                    {
                        worked = true;
                        link.set_live();
                        send(Update::Synced);
                    }
                    // Best effort: a failed write ends the attachment like
                    // any other, and the next attach reads on.
                    if !more.is_empty() && !write_lines(&mut att.writer, &more).await {
                        torn = true;
                        attached = false;
                    }
                }
                Event::Unanswered if catch_up.take_moved() => {
                    watchdog = Some(timing.sleep(if resent {
                        timing.reattach_timeout
                    } else {
                        timing.sync_timeout
                    }));
                }
                Event::Unanswered if resent => {
                    send(Update::Status(
                        "commands unanswered again; attaching again".into(),
                    ));
                    attached = false;
                }
                Event::Unanswered => {
                    resent = true;
                    let again = start_commands(&mut sync.borrow_mut(), worked);
                    send(Update::Status(format!(
                        "commands unanswered after {:.1} s; sending them again",
                        timing.sync_timeout.as_secs_f64()
                    )));
                    if write_lines(&mut att.writer, &again).await {
                        watchdog = Some(timing.sleep(timing.reattach_timeout));
                    } else {
                        torn = true;
                        attached = false;
                    }
                }
                Event::Opening(ev) => {
                    let o = opening.as_mut().expect("opening");
                    // This attachment already works: live now.
                    if o.on_event(ev, &mut lines, &sync, send, true) && proven && !worked {
                        worked = true;
                        link.set_live();
                        send(Update::Synced);
                    }
                }
                Event::Checked(r) => {
                    let (offset, _) = check.take().expect("checking");
                    catch_up.known(r.as_ref().map_or(0, |s| s.output_bytes));
                    // A session that stopped ends the attachment; a failed
                    // check leaves the transcript as it is.
                    if let Ok(s) = r
                        && s.is_running()
                        && let Some(why) = resume_refused(&s, offset, lines.offset())
                    {
                        resync = Some((s.output_bytes, why));
                        attached = false;
                    }
                }
                Event::Command(Some(cmd)) => {
                    let prepared = sync.borrow_mut().prepare(cmd.rpc.clone());
                    match prepared {
                        // Not a command pi reads: nothing is written.
                        Err(why) => cmd.answer(Err(why)),
                        Ok(bytes) => {
                            if write_lines(&mut att.writer, &[bytes]).await {
                                cmd.answer(Ok(()));
                            } else {
                                // The attachment broke: attach again.
                                cmd.answer(Err("connection lost: not sent".into()));
                                torn = true;
                                attached = false;
                            }
                        }
                    }
                }
                Event::Command(None) => return Ok(()), // the UI closed the session
                Event::Ended(s) => {
                    ended = Some(s);
                    attached = false;
                }
            }
            if opening.as_ref().is_some_and(Opening::done) {
                opening = None;
            }
        }
        drop(att);
        if let Some(s) = ended {
            let o = opening.take();
            end_deck(transport, &session, s, o, &mut lines, &sync, send).await;
            return Ok(());
        }
        // Not attached: the window need not wait for the attach's first
        // line any more.
        if let Some(o) = &mut opening {
            o.progress(&mut lines, &sync, send, false);
        }
        // A check still waiting is answered by the status below.
        drop(check);
        if resync.is_none() {
            let status = transport.status(&session).await;
            if let Ok(s) = &status {
                if !s.is_running() {
                    let (s, o) = (s.clone(), opening.take());
                    end_deck(transport, &session, s, o, &mut lines, &sync, send).await;
                    return Ok(());
                }
                // Every byte read is in the output, unless it restarted.
                // Too far behind: as for the check of an attachment.
                let read = lines.offset();
                resync = resume_refused(s, read, read)
                    .filter(|_| opening.is_none() || s.output_bytes < read)
                    .map(|why| (s.output_bytes, why));
            }
            if resync.is_none() {
                let progressed = lines.offset() > before;
                let wait = link.lost(lines.offset(), progressed, status.as_ref().err(), |e| {
                    send(e.into())
                });
                // The window and the scan go on meanwhile.
                let paused = {
                    let p = pause(wait, timing, Some(&mut commands), &mut end);
                    pin_mut!(p);
                    loop {
                        let ev = futures::future::poll_fn(|cx| {
                            if let Poll::Ready(r) = p.as_mut().poll(cx) {
                                return Poll::Ready(Ok(r));
                            }
                            if let Some(o) = &mut opening
                                && let Poll::Ready(ev) = o.poll_event(cx)
                            {
                                return Poll::Ready(Err(ev));
                            }
                            Poll::Pending
                        })
                        .await;
                        match ev {
                            Ok(r) => break r,
                            Err(ev) => {
                                let o = opening.as_mut().expect("opening");
                                o.on_event(ev, &mut lines, &sync, send, false);
                                if o.done() {
                                    opening = None;
                                }
                            }
                        }
                    }
                };
                match paused {
                    Pause::Elapsed => {}
                    Pause::Closed => return Ok(()),
                    Pause::Ended(s) => {
                        let o = opening.take();
                        end_deck(transport, &session, s, o, &mut lines, &sync, send).await;
                        return Ok(());
                    }
                }
            }
        }
        // Start over at the end of the output, as a first open does; the
        // transcript shows what it had until the new window comes.
        if let Some((at, why)) = resync {
            sync.borrow_mut().resync();
            lines = Lines::at_end(at);
            opening = Some(Opening::new(transport, &session, at, timing));
            resuming = false;
            reads_on = false;
            worked = false;
            link.set_connecting();
            send(Update::State(ConnState::Connecting));
            send(Update::Status(format!(
                "{why}: loading the transcript again"
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::RequestScan;
    use serde_json::json;

    fn line(v: Value) -> Line {
        Line::parse(v.to_string().as_bytes())
    }

    /// The type of each command in `cmds`.
    fn types_of(cmds: &[Vec<u8>]) -> Vec<String> {
        cmds.iter()
            .map(|b| {
                serde_json::from_slice::<Value>(b).unwrap()["type"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }

    /// Whether `l`, a response, answers one of our commands; every line is
    /// the transcript's, ours or not.
    fn ours(s: &mut SyncState, l: Line) -> bool {
        let id = match &l {
            Line::Json(r) => match &r.kind {
                Kind::Response(resp) => resp.id.clone(),
                _ => None,
            },
            Line::Text(_) => None,
        };
        let ours = id.as_deref().is_some_and(|id| s.is_ours(id));
        assert!(s.on_line(l).is_some(), "every line is the transcript's");
        ours
    }

    /// Every line is applied, other clients' responses too, before the
    /// window was sent too (the driver holds them meanwhile).
    #[test]
    fn every_line_is_applied() {
        let mut s = SyncState::with_prefix("c");
        let cmds = s.start_commands();
        assert_eq!(types_of(&cmds), ["get_state", "get_session_stats"]);
        let state: Value = serde_json::from_slice(&cmds[0]).unwrap();
        assert_eq!(state["id"], "c-1");
        assert!(!s.is_synced());
        assert!(s.on_line(line(json!({"type":"agent_start"}))).is_some());
        assert!(
            s.on_line(line(
                json!({"id":"c-1","type":"response","command":"get_state","success":true,"data":{}})
            ))
            .is_some()
        );
        assert!(!ours(
            &mut s,
            line(json!({"id":"other-9","type":"response","command":"prompt","success":true}))
        ));
        assert_eq!(s.window_sent(Vec::new()), None, "the scan is not read yet");
        assert!(s.is_synced());
    }

    #[test]
    fn stats_are_asked_for_after_assistant_messages_and_runs() {
        let mut s = SyncState::with_prefix("c");
        let assistant =
            line(json!({"type": "message_end", "message": {"role": "assistant", "content": []}}));
        s.refresh_after(&assistant);
        let stats = s.take_refresh();
        assert_eq!(types_of(&stats), ["get_session_stats"]);
        let user =
            line(json!({"type": "message_end", "message": {"role": "user", "content": "x"}}));
        s.refresh_after(&user);
        s.refresh_after(&line(json!({"type": "turn_end"})));
        assert!(s.take_refresh().is_empty());
        // The stats are still asked: the state goes now, the stats once
        // answered.
        s.refresh_after(&line(json!({"type": "agent_settled"})));
        assert_eq!(types_of(&s.take_refresh()), ["get_state"]);
        let id = serde_json::from_slice::<Value>(&stats[0]).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            s.on_line(line(response(&id, "get_session_stats", json!({}))))
                .is_some()
        );
        assert_eq!(types_of(&s.take_refresh()), ["get_session_stats"]);
        assert!(s.take_refresh().is_empty());
    }

    /// The options of the model settings: the models once per attachment
    /// (when pi first answers it), the thinking levels after each of our
    /// `get_state` answers, and the state after a change of model or level
    /// was accepted (another client's change is not ours: its answer is
    /// not read, and a run's end refreshes the state anyway).
    #[test]
    fn model_options_are_asked_for_on_attaching_and_after_changes() {
        let mut s = SyncState::with_prefix("c");
        let start = s.start_commands();
        let id_of = |b: &[u8]| {
            serde_json::from_slice::<Value>(b).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let state = id_of(&start[0]);
        let l = s
            .on_line(line(response(&state, "get_state", json!({}))))
            .unwrap();
        s.refresh_after(&l);
        let asked = s.take_refresh();
        assert_eq!(
            types_of(&asked),
            ["get_available_models", "get_available_thinking_levels"]
        );
        for (b, command) in asked
            .iter()
            .zip(["get_available_models", "get_available_thinking_levels"])
        {
            let l = s
                .on_line(line(response(&id_of(b), command, json!({}))))
                .unwrap();
            s.refresh_after(&l);
        }
        assert!(s.take_refresh().is_empty(), "once");

        // Our accepted change: the state, then the levels of its model.
        let set = s
            .prepare(json!({"type": "set_model", "provider": "p", "modelId": "m"}))
            .unwrap();
        let l = s
            .on_line(line(response(&id_of(&set), "set_model", json!({}))))
            .unwrap();
        s.refresh_after(&l);
        let asked = s.take_refresh();
        assert_eq!(types_of(&asked), ["get_state"]);
        let l = s
            .on_line(line(response(&id_of(&asked[0]), "get_state", json!({}))))
            .unwrap();
        s.refresh_after(&l);
        assert_eq!(
            types_of(&s.take_refresh()),
            ["get_available_thinking_levels"]
        );

        // A refused change asks for nothing.
        let set = s
            .prepare(json!({"type": "set_thinking_level", "level": "x"}))
            .unwrap();
        let refused = json!({"id": id_of(&set), "type": "response",
            "command": "set_thinking_level", "success": false, "error": "no"});
        let l = s.on_line(line(refused)).unwrap();
        s.refresh_after(&l);
        assert!(s.take_refresh().is_empty());

        // A new attachment asks for the models again once pi answers it.
        s.attached();
        let probe = s.probe_commands();
        let l = s
            .on_line(line(response(&id_of(&probe[0]), "get_state", json!({}))))
            .unwrap();
        s.refresh_after(&l);
        assert_eq!(types_of(&s.take_refresh()), OPTIONS);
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
            let l = s.on_line(line(assistant.clone())).unwrap();
            s.refresh_after(&l);
            written.extend(s.take_refresh());
        }
        assert_eq!(written.len(), 1, "one get_session_stats");
        let id = serde_json::from_slice::<Value>(&written[0]).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        s.on_line(line(response(&id, "get_session_stats", json!({}))));
        assert_eq!(s.take_refresh().len(), 1, "asked again for what came since");
        let l = s.on_line(line(assistant.clone())).unwrap();
        s.refresh_after(&l);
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
            s.prepare(command::get_state()).unwrap();
        }
        assert!(s.given.is_empty());
        let answer = |id: &str| line(response(id, "get_state", json!({})));
        assert!(!ours(&mut s, answer("other-9")));
        assert!(!ours(&mut s, answer("c-10001")), "not sent yet");
        assert!(!ours(&mut s, answer("c-0")));
        assert!(!ours(&mut s, answer("cx-1")));
        assert!(ours(&mut s, answer("c-1")));
        assert!(ours(&mut s, answer("c-10000")));
        // An id a caller gave is ours until answered.
        let mut cmd = command::clear_queue();
        cmd["id"] = json!("mine-clear-queue-1");
        s.prepare(cmd).unwrap();
        assert!(ours(&mut s, answer("mine-clear-queue-1")));
        assert!(s.given.is_empty());
        assert!(!ours(&mut s, answer("mine-clear-queue-1")));
        // So is one sent another way (the outbox), also before the window.
        let mut s = SyncState::with_prefix("c");
        s.expect_response("out-1");
        assert!(ours(&mut s, line(response("out-1", "prompt", json!({})))));
        assert!(!ours(&mut s, line(response("out-1", "prompt", json!({})))));
    }

    /// A caller's id may be any JSON value: a number is recognised by its
    /// text in the response, which is applied as ours (not dropped as
    /// another client's, nor shown as a line that could not be parsed).
    #[test]
    fn numeric_command_ids_are_recognised() {
        let mut s = SyncState::with_prefix("c");
        s.resume();
        let mut cmd = command::get_state();
        cmd["id"] = json!(42);
        let bytes = s.prepare(cmd).unwrap();
        let written: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(written["id"], 42, "kept as given");
        let answer = json!({"id": 42, "type": "response", "command": "get_state",
            "success": true, "data": {}});
        let Some(Line::Json(r)) = s.on_line(line(answer.clone())) else {
            panic!("applied as ours")
        };
        assert!(matches!(&r.kind, Kind::Response(resp) if resp.id.as_deref() == Some("42")));
        // Answered: another response with that id is another client's.
        assert!(!ours(&mut s, line(answer)));
        let other = json!({"id": 7, "type": "response", "command": "get_state",
            "success": true});
        assert!(!ours(&mut s, line(other)));
    }

    /// A command that is not a JSON object is refused, not written (and
    /// does not panic).
    #[test]
    fn commands_that_are_not_objects_are_refused() {
        let mut s = SyncState::with_prefix("c");
        for cmd in [json!("get_state"), json!([1]), json!(null), json!(3)] {
            let err = s.prepare(cmd.clone()).unwrap_err();
            assert!(err.contains("JSON object"), "{cmd}: {err}");
        }
        assert_eq!(s.next_id, 1, "no id was used");
    }

    /// The ids callers gave are forgotten when the stream starts over
    /// (their answers may be in what it skips), and at most
    /// [`MAX_GIVEN_IDS`] are kept, the oldest forgotten first.
    #[test]
    fn given_ids_are_dropped_on_resync_and_bounded() {
        let mut s = SyncState::with_prefix("c");
        s.resume();
        s.expect_response("out-1");
        s.resync();
        assert!(s.given.is_empty());
        let answer = |id: &str| line(response(id, "prompt", json!({})));
        assert!(!ours(&mut s, answer("out-1")));
        for i in 0..MAX_GIVEN_IDS + 10 {
            s.expect_response(&format!("k-{i}"));
        }
        // Given twice counts once.
        s.expect_response(&format!("k-{}", MAX_GIVEN_IDS + 9));
        assert_eq!(s.given.len(), MAX_GIVEN_IDS);
        assert!(!ours(&mut s, answer("k-9")), "forgotten");
        assert!(ours(&mut s, answer("k-10")));
        assert_eq!(s.given.len(), MAX_GIVEN_IDS - 1);
    }

    /// A compaction asks for the stats again: its `compaction_end` and the
    /// `compactionSummary` message after it (an aborted compaction does
    /// not).
    #[test]
    fn stats_are_asked_for_after_a_compaction() {
        let compaction = |aborted: bool| {
            line(json!({"type": "compaction_end", "reason": "threshold",
                "aborted": aborted, "result": {"summary": "s"}}))
        };
        let mut s = SyncState::with_prefix("c");
        s.refresh_after(&compaction(true));
        assert!(s.take_refresh().is_empty());
        s.refresh_after(&compaction(false));
        assert_eq!(types_of(&s.take_refresh()), ["get_session_stats"]);
        let mut s = SyncState::with_prefix("c");
        s.refresh_after(&line(json!({"type": "message_end",
            "message": {"role": "compactionSummary", "summary": "s"}})));
        assert_eq!(types_of(&s.take_refresh()), ["get_session_stats"]);
    }

    #[test]
    fn command_ids_differ_per_client() {
        let a = SyncState::new();
        let b = SyncState::new();
        assert_ne!(a.prefix, b.prefix);
        assert!(a.prefix.starts_with("babysit-app-"));
    }

    /// The dialogs of the output before the window, of the window and of
    /// the lines read since follow once the window was sent, the output
    /// before it read and pi said whether a run is active. A run settling
    /// closes only the dialogs asked inside it (after its `agent_start`, or
    /// before it when it was the first boundary); an extension command's
    /// dialog stays open.
    #[test]
    fn dialogs_before_the_window_follow_it() {
        let request = |id: &str| json!({"type": "extension_ui_request", "id": id, "method": "confirm", "title": "?"});
        let settled = json!({"type": "agent_settled", "aborted": false});
        let start = json!({"type": "agent_start"});
        let marks = |records: &[Value]| {
            records
                .iter()
                .filter_map(|r| dialog_mark(&line(r.clone())))
                .collect::<Vec<_>>()
        };
        let state = |streaming: bool| {
            line(
                json!({"id": "c-1", "type": "response", "command": "get_state",
                "success": true, "data": {"isStreaming": streaming}}),
            )
        };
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
        let fresh = || {
            let mut s = SyncState::with_prefix("c");
            s.start_commands();
            s
        };

        // Read on the attach before the window (and fire-and-forget
        // requests are not dialogs); the window, then the output before it.
        let mut s = fresh();
        assert!(s.on_line(line(request("late"))).is_some());
        s.on_line(line(json!({"type": "extension_ui_request", "id": "n",
            "method": "notify", "message": "hi"})));
        s.on_line(state(false));
        assert_eq!(s.window_sent(marks(&[request("window")])), None);
        // `old` was asked in the run that settles (the first boundary is
        // its settling).
        let before = marks(&[request("old"), settled.clone(), request("open")]);
        let found = scan(s.scanned(Some(before)));
        let open: Vec<&str> = found.open.iter().map(|d| d.id()).collect();
        assert_eq!(open, ["open", "window", "late"]);
        assert!(found.settled);
        assert_eq!(found.asked.len(), 4);
        assert_eq!(s.open_dialogs(), None, "once");

        // The output before the window first; pi's answer last.
        let mut s = fresh();
        assert_eq!(s.scanned(Some(marks(&[request("open")]))), None);
        assert_eq!(s.window_sent(Vec::new()), None, "no answer from pi yet");
        s.on_line(state(false));
        assert_eq!(ids(s.open_dialogs()), ["open"]);
        // A run settles after the window.
        let mut s = fresh();
        s.window_sent(Vec::new());
        s.on_line(state(false));
        s.on_line(line(settled.clone()));
        assert!(ids(s.scanned(Some(marks(&[request("open")])))).is_empty());

        // An extension command's dialog (asked between runs) outlives the
        // runs settling after it; one asked in a run does not.
        let mut s = fresh();
        s.window_sent(Vec::new());
        s.on_line(state(false));
        s.on_line(line(start.clone()));
        s.on_line(line(request("in-run")));
        s.on_line(line(settled.clone()));
        let before = marks(&[start.clone(), settled.clone(), request("command")]);
        assert_eq!(ids(s.scanned(Some(before))), ["command"]);

        // No run boundary at all: pi's `isStreaming` says whether they were
        // asked in a run.
        for streaming in [false, true] {
            let mut s = fresh();
            s.on_line(state(streaming));
            s.window_sent(Vec::new());
            let found = scan(s.scanned(Some(marks(&[request("d")]))));
            assert_eq!(found.open[0].in_run, streaming);
        }

        // Reading failed: only what the window and the attach read.
        let mut s = fresh();
        s.on_line(line(request("late")));
        s.on_line(state(false));
        s.window_sent(Vec::new());
        assert_eq!(ids(s.scanned(None)), ["late"]);

        // A resumed transcript has its dialogs: none are reported.
        let mut s = fresh();
        s.resume();
        s.on_line(state(false));
        assert_eq!(s.scanned(Some(marks(&[request("x")]))), None);
    }

    #[test]
    fn extension_ui_response_keeps_request_id() {
        let mut s = SyncState::new();
        let b = s.prepare(command::extension_ui_cancel("uuid-1")).unwrap();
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
        let _ = SyncState::new().prepare(cmd);
    }

    // -- The driver, on a fake transport and a fake clock -----------------

    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use futures::executor::LocalPool;
    use futures::task::LocalSpawnExt as _;
    use futures::{AsyncWrite, TryStreamExt as _};

    use crate::driver::testing::Clock;
    use crate::driver::{APP_SYNC_TIMEOUT, REATTACH_TIMEOUT};
    use crate::transport::LogFlags;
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
    /// output can be read with `log` (counted): `output` once a test sets
    /// it, else `output_bytes` spaces.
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
        /// The `until` of each `log_with` stream opened, in order.
        untils: Arc<Mutex<Vec<Option<u64>>>>,
        /// `log` fails.
        log_fails: Arc<AtomicBool>,
    }

    /// A held `log` stream of [`Pipe`]: its output, and what it outputs
    /// once released.
    type Held = (UnboundedSender<Vec<u8>>, Vec<u8>);

    impl Pipe {
        /// A `babysit log` from `since` with `filter`.
        fn read(&self, since: u64, filter: &LogFilter) -> Result<LogStream> {
            self.logs.fetch_add(1, Ordering::SeqCst);
            if self.log_fails.load(Ordering::SeqCst) {
                anyhow::bail!("no log")
            }
            let output =
                self.output.lock().unwrap().clone().unwrap_or_else(|| {
                    vec![b' '; self.output_bytes.load(Ordering::SeqCst) as usize]
                });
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
            // What the output holds from `since` on comes first, as from
            // babysit: the output's last LF for an attach one byte before
            // its end.
            let known = self.output.lock().unwrap().clone();
            let prefix = match known {
                Some(out) if (since as usize) < out.len() => out[since as usize..].to_vec(),
                Some(_) => Vec::new(),
                None if since + 1 == self.output_bytes.load(Ordering::SeqCst) => b"\n".to_vec(),
                None => Vec::new(),
            };
            if !dead && !prefix.is_empty() {
                let _ = tx.unbounded_send(prefix);
            }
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
            self.untils.lock().unwrap().push(filter.until);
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
        fn log_flags(&self, host: &str) -> LogFlags {
            if self.filterless.lock().unwrap().iter().any(|h| h == host) {
                LogFlags::Plain
            } else {
                LogFlags::NEWEST
            }
        }
        fn set_log_flags(&self, host: &str, flags: LogFlags) {
            if flags == LogFlags::Plain {
                self.filterless.lock().unwrap().push(host.to_owned());
            }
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
        async fn hosts(&self, _known: &[String]) -> Result<Vec<crate::transport::RemoteHost>> {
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

        /// Pi answers the `get_state` attachment 0 started with: it works,
        /// and the transcript (whose window was read at once) is live. The
        /// session's output then ends after that answer; returns that
        /// offset.
        fn sync(&mut self) -> u64 {
            let id = self.id_of(0, "get_state");
            let answer = response(&id, "get_state", json!({"isStreaming": false}));
            let at =
                self.pipe.output_bytes.load(Ordering::SeqCst) + answer.to_string().len() as u64 + 1;
            self.output(0, answer);
            self.pipe.output_bytes.store(at, Ordering::SeqCst);
            assert!(self.seen.contains(&Update::Synced), "{:?}", self.seen);
            at
        }

        /// The held `log` streams output what they read, and end, as do
        /// those opened meanwhile.
        fn release_logs(&mut self) {
            loop {
                let held = std::mem::take(&mut *self.pipe.held.lock().unwrap());
                if held.is_empty() {
                    break;
                }
                for (tx, bytes) in held {
                    tx.unbounded_send(bytes).unwrap();
                }
                self.run();
            }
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
                    Update::Notice { text, .. } | Update::Status(text) => Some(text.clone()),
                    _ => None,
                })
                .collect()
        }

        fn count(&self, f: impl Fn(&Update) -> bool) -> usize {
            self.seen.iter().filter(|u| f(u)).count()
        }
    }

    const START: [&str; 2] = ["get_state", "get_session_stats"];
    /// What follows pi's answer to `get_state` on a new attachment.
    const OPTIONS: [&str; 2] = ["get_available_models", "get_available_thinking_levels"];

    fn response(id: &str, command: &str, data: Value) -> Value {
        json!({"id": id, "type": "response", "command": command, "success": true, "data": data})
    }

    #[test]
    fn unanswered_start_commands_are_sent_again_then_the_driver_attaches_again() {
        let mut h = Harness::start(100, Start::default());
        assert_eq!(h.attaches(), 1);
        assert_eq!(h.since(0), 100 - 1, "a byte before the end");
        assert_eq!(h.types(0), START);
        // The window was read alongside (the session's first 100 bytes).
        assert_eq!(h.count(|u| matches!(u, Update::Window { from: 0, .. })), 1);
        // The output's last byte (the attach starts a byte before the end)
        // does not prove the attachment: pi has not answered.
        assert_eq!(
            h.count(|u| matches!(u, Update::Synced)),
            0,
            "not attached yet"
        );

        // Nothing answers for 1.5 s: the same two, with new ids, on the
        // same attachment.
        h.advance(APP_SYNC_TIMEOUT - Duration::from_millis(1));
        assert_eq!(h.writes(0).len(), 2);
        h.advance(Duration::from_millis(1));
        assert_eq!(h.attaches(), 1);
        assert_eq!(h.types(0)[2..], START);
        let ids: HashSet<String> = h.writes(0).iter().map(|v| v["id"].to_string()).collect();
        assert_eq!(ids.len(), 4, "new ids");
        assert!(h.notices().iter().any(|n| n.contains("sending them again")));

        // Unanswered again for the longer second step (a slow network's
        // answer still counts until then): the attachment goes, and the
        // driver attaches again through the reconnect path (status, then
        // a pause). It was never live, so it stays connecting.
        h.advance(REATTACH_TIMEOUT - Duration::from_millis(1));
        assert!(h.is_open(0));
        assert_eq!(h.writes(0).len(), 4, "written twice only");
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
        assert_eq!(h.types(1), START, "none has worked yet");

        // An answer to one of them (pi reads this attachment) stops the
        // watchdog, and the transcript is live.
        let state = h.id_of(1, "get_state");
        h.output(1, response(&state, "get_state", json!({})));
        assert_eq!(h.count(|u| matches!(u, Update::Synced)), 1);
        h.advance(APP_SYNC_TIMEOUT * 4);
        assert_eq!(h.attaches(), 2);
        assert_eq!(h.types(1)[2..], OPTIONS);
        let written: Vec<String> = (0..2).flat_map(|i| h.types(i)).collect();
        assert!(!written.iter().any(|t| t == "get_messages"), "{written:?}");
    }

    /// A first open reads about [`TRANSCRIPT_STEP_BYTES`] of lines before
    /// O, leaving out what the transcript does not show, alongside the attach.
    /// The lines the attach reads before the window was read are held and
    /// sent after it, in order: nothing is lost or duplicated. Once the
    /// attachment works, the transcript is live, and the open dialogs
    /// follow.
    #[test]
    fn a_first_open_starts_with_the_window_and_the_lines_held_meanwhile() {
        let lines = [
            json!({"type": "agent_start"}),
            json!({"type": "turn_end"}),
            json!({"type": "message_end", "message": {"role": "user", "content": "hi"}}),
            json!({"type": "agent_end"}),
        ];
        let mut output = vec![b'x'; TRANSCRIPT_STEP_BYTES as usize];
        output.push(b'\n');
        output.extend(jsonl(&lines));
        let o = output.len() as u64;
        let pipe = Pipe::default();
        *pipe.output.lock().unwrap() = Some(output);
        pipe.filters.store(true, Ordering::SeqCst);
        pipe.hold_logs.store(true, Ordering::SeqCst);
        let mut h = Harness::start_on(pipe, o, Start::default());
        assert_eq!(h.since(0), o - 1, "a byte before the end");
        // Read on the attach before the window: held.
        let live = json!({"type": "message_end", "message": {"role": "assistant", "content": []}});
        let state = h.id_of(0, "get_state");
        h.output(
            0,
            response(&state, "get_state", json!({"isStreaming": false})),
        );
        h.output(0, live.clone());
        assert!(
            !h.seen
                .iter()
                .any(|u| matches!(u, Update::Frame { .. } | Update::Synced | Update::Offset(_))),
            "{:?}",
            h.seen
        );
        h.release_logs();
        let texts = |u: &Update| match u {
            Update::Frame { bytes, start, .. } => {
                Some((String::from_utf8(bytes.clone()).unwrap(), *start))
            }
            _ => None,
        };
        let window = h
            .seen
            .iter()
            .position(|u| matches!(u, Update::Window { .. }))
            .expect("a window");
        let Update::Window { frames, from } = &h.seen[window] else {
            unreachable!()
        };
        // The last step's lines kept hold less than a step: the window
        // reads earlier, here from the output's start.
        assert_eq!(*from, 0);
        let shown: Vec<String> = frames
            .iter()
            .map(|f| String::from_utf8(f.bytes.clone()).unwrap())
            .collect();
        let filler = "x".repeat(TRANSCRIPT_STEP_BYTES as usize);
        assert_eq!(shown, [filler, lines[0].to_string(), lines[2].to_string()]);
        let answer = response(&state, "get_state", json!({"isStreaming": false}));
        let after: Vec<(String, u64)> = h.seen[window..].iter().filter_map(texts).collect();
        assert_eq!(
            after,
            [
                (answer.to_string(), o),
                (live.to_string(), o + answer.to_string().len() as u64 + 1)
            ]
        );
        let at = |p: &dyn Fn(&Update) -> bool| h.seen.iter().position(p).unwrap();
        let synced = at(&|u| matches!(u, Update::Synced));
        assert!(synced > window);
        assert!(at(&|u| matches!(u, Update::Dialogs(_))) > synced);
        let end = o + answer.to_string().len() as u64 + 1 + live.to_string().len() as u64 + 1;
        assert!(h.seen.contains(&Update::Offset(end)));
        // Later lines go as they come.
        let next = json!({"type": "agent_settled"});
        h.output(0, next.clone());
        assert_eq!(
            h.seen.iter().rev().find_map(texts),
            Some((next.to_string(), end))
        );
    }

    /// A window that cannot be read starts the transcript at the attach,
    /// with a notice (scrolling up reads the output before it again).
    #[test]
    fn a_window_that_cannot_be_read_starts_at_the_attach() {
        let pipe = Pipe::default();
        pipe.log_fails.store(true, Ordering::SeqCst);
        let mut h = Harness::start_on(pipe, 500, Start::default());
        assert!(
            h.seen.contains(&Update::Window {
                frames: Vec::new(),
                from: 500
            }),
            "{:?}",
            h.seen
        );
        assert!(
            h.notices()
                .iter()
                .any(|n| n.contains("before offset 500 could not be read"))
        );
        h.sync();
        assert_eq!(h.count(|u| matches!(u, Update::Synced)), 1);
        // Nothing before byte 0 to scan: the dialogs follow.
        assert!(h.seen.contains(&Update::Dialogs(RequestScan::default())));
    }

    /// A babysit that cannot leave out lines (older than 0.30.0) reads the
    /// window plain, and the host is remembered.
    #[test]
    fn a_host_without_filters_reads_the_window_plain() {
        let lines = [json!({"type": "agent_start"}), json!({"type": "agent_end"})];
        let output = jsonl(&lines);
        let pipe = Pipe::default();
        *pipe.output.lock().unwrap() = Some(output.clone());
        pipe.old.store(true, Ordering::SeqCst);
        let h = Harness::start_on(pipe, output.len() as u64, Start::default());
        let frames = h.seen.iter().find_map(|u| match u {
            Update::Window { frames, .. } => Some(frames.len()),
            _ => None,
        });
        assert_eq!(frames, Some(2));
        assert_eq!(h.pipe.log_flags("local"), LogFlags::Plain);
    }

    /// The session ends before the window was read: the window and the
    /// lines held come first, then the rest of the output and the end.
    #[test]
    fn an_end_before_the_window_sends_it_first() {
        let line = json!({"type": "agent_start"});
        let output = jsonl(std::slice::from_ref(&line));
        let pipe = Pipe::default();
        *pipe.output.lock().unwrap() = Some(output.clone());
        pipe.hold_logs.store(true, Ordering::SeqCst);
        let mut h = Harness::start_on(pipe, output.len() as u64, Start::default());
        h.end(SessionStatus {
            state: SessionState::Stopped("exited".into()),
            output_bytes: 0,
            exit_code: Some(0),
        });
        assert!(!h.finished(), "waits for the window");
        h.release_logs();
        h.release_logs();
        assert!(h.finished());
        let window = h
            .seen
            .iter()
            .position(|u| matches!(u, Update::Window { frames, .. } if frames.len() == 1));
        let exited = h
            .seen
            .iter()
            .position(|u| matches!(u, Update::State(ConnState::Exited(_))));
        assert!(window.is_some() && window < exited, "{:?}", h.seen);
    }

    /// A transcript kept before resumes from its offset: no status before
    /// attaching, no window, every line from there applied.
    #[test]
    fn a_resumed_transcript_applies_the_lines_from_its_offset() {
        let mut sync = SyncState::with_prefix("old");
        // A command sent before switching away, answered after the offset.
        let stats = sync.prepare(command::get_session_stats()).unwrap();
        let stats: Value = serde_json::from_slice(&stats).unwrap();
        let start = Start {
            sync: Rc::new(RefCell::new(sync)),
            resume: Some(1000),
        };
        let mut h = Harness::start(1200, start);
        assert_eq!(h.attaches(), 1);
        assert_eq!(h.since(0), 1000);
        assert_eq!(h.types(0), START);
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
        assert_eq!(h.count(|u| matches!(u, Update::Frame { .. })), 2);
        assert!(h.seen.contains(&Update::Offset(1000 + len)));
        // Its dialogs are in it: the output before the offset is not read.
        assert_eq!(h.pipe.logs.load(Ordering::SeqCst), 0);
        assert!(
            !h.seen
                .iter()
                .any(|u| matches!(u, Update::Dialogs(_) | Update::Window { .. }))
        );
        // An answer to what the attachment started with stops the watchdog.
        let state = h.id_of(0, "get_state");
        h.output(0, response(&state, "get_state", json!({})));
        h.advance(APP_SYNC_TIMEOUT * 4);
        assert_eq!(h.attaches(), 1);
        // Then the options of the model settings, once.
        assert_eq!(h.types(0)[2..], OPTIONS);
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
        assert_eq!(h.types(0), START);
        h.advance(APP_SYNC_TIMEOUT);
        assert_eq!(h.attaches(), 1);
        assert_eq!(h.types(0)[2..], START, "written again");
        h.advance(REATTACH_TIMEOUT);
        assert!(!h.is_open(0));
        h.advance(RETRY_MAX);
        assert_eq!(h.attaches(), 2);
        assert_eq!(h.since(1), 1000);
        assert_eq!(h.types(1), START);
        assert!(!h.seen.iter().any(|u| matches!(
            u,
            Update::Resumed | Update::State(ConnState::Live | ConnState::Reconnecting { .. })
        )));
        // Its answer resumes it.
        let state = h.id_of(1, "get_state");
        h.output(1, response(&state, "get_state", json!({})));
        assert_eq!(h.count(|u| matches!(u, Update::Resumed)), 1);
    }

    /// A later attachment of a live transcript is probed: it is live once
    /// it reads something, and replaced when its probe goes unanswered
    /// twice.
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
        assert_eq!(h.count(|u| matches!(u, Update::Synced)), 1, "once");
        assert_eq!(
            h.count(|u| matches!(u, Update::State(ConnState::Reconnecting { .. }))),
            1,
            "one outage, one notice"
        );
        // One window: a reconnect reads from its offset.
        assert_eq!(h.count(|u| matches!(u, Update::Window { .. })), 1);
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
        assert_eq!(h.since(0), 100 - 1);
        h.sync();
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

    /// The end can come before the attachment delivered the session's last
    /// lines: they are read from the log and applied before the end.
    #[test]
    fn the_last_output_is_read_before_the_end() {
        let settled = json!({"type": "agent_settled"});
        let tail = format!("{settled}\n");
        let lines = |h: &Harness| {
            h.seen.iter().position(
                |u| matches!(u, Update::Frame { bytes, .. } if *bytes == settled.to_string().as_bytes()),
            )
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

    /// Starts over at the end of the output when a resumed transcript's
    /// offset is too far behind, or past the end: a window there, as on a
    /// first open.
    #[test]
    fn a_resumed_transcript_too_far_behind_or_past_the_end_starts_over() {
        for (output, offset) in [(1000 + MAX_CATCH_UP + 1, 1000), (500, 1000)] {
            let start = Start {
                sync: Rc::default(),
                resume: Some(offset),
            };
            let mut h = Harness::start(output, start);
            assert_eq!(h.attaches(), 2, "{output}: {:?}", h.seen);
            assert!(!h.is_open(0));
            assert_eq!(h.since(0), offset);
            assert_eq!(h.since(1), output - 1, "attached at the end");
            assert_eq!(h.types(1), START);
            let connecting = h
                .seen
                .iter()
                .position(|u| matches!(u, Update::State(ConnState::Connecting)))
                .expect("connecting");
            assert!(
                h.notices()
                    .iter()
                    .any(|n| n.ends_with("loading the transcript again")),
                "{:?}",
                h.notices()
            );
            // No line starts in the fake output (spaces): the window
            // reaches back to its start.
            let window = h
                .seen
                .iter()
                .position(|u| matches!(u, Update::Window { from: 0, .. }));
            assert!(window > Some(connecting), "{:?}", h.seen);
            let state = h.id_of(1, "get_state");
            h.output(1, response(&state, "get_state", json!({})));
            assert_eq!(h.count(|u| matches!(u, Update::Synced)), 1, "{:?}", h.seen);
            // As on a first open, the dialogs before the window follow.
            assert!(h.seen.contains(&Update::Dialogs(RequestScan::default())));
        }
    }

    /// A disconnect during which much was printed, with the host out of
    /// reach until the next attachment: that one is checked too, and the
    /// driver starts over at the end instead of reading all of it.
    #[test]
    fn a_reconnect_too_far_behind_starts_over() {
        for (more, over) in [(MAX_CATCH_UP, false), (MAX_CATCH_UP + 1, true)] {
            let mut h = Harness::start(100, Start::default());
            let at = h.sync();
            h.pipe.status_fails.store(true, Ordering::SeqCst);
            h.cut(0);
            h.pipe.status_fails.store(false, Ordering::SeqCst);
            h.pipe.output_bytes.store(at + more, Ordering::SeqCst);
            h.advance(RETRY_MAX);
            assert_eq!(h.since(1), at);
            if !over {
                assert_eq!(h.attaches(), 2);
                assert!(h.is_open(1));
                continue;
            }
            assert_eq!(h.attaches(), 3, "{:?}", h.seen);
            assert!(!h.is_open(1));
            assert_eq!(h.since(2), at + more - 1, "attached at the end");
            assert_eq!(h.types(2), START);
            let state = h.id_of(2, "get_state");
            h.output(2, response(&state, "get_state", json!({})));
            assert_eq!(h.count(|u| matches!(u, Update::Synced)), 2);
        }
    }

    /// The probe's answer comes after the output an attachment catches up
    /// on: on a slow network the attachment stays while that output
    /// arrives. Output after it does not keep an attachment whose commands
    /// go unanswered.
    #[test]
    fn a_slow_catch_up_is_not_cut_off() {
        let line = || json!({"type": "unknown", "text": "x".repeat(20_000)});
        let len = line().to_string().len() as u64 + 1;
        let start = Start {
            sync: Rc::default(),
            resume: Some(1000),
        };
        let mut h = Harness::start(1000 + 10 * len, start);
        let step = APP_SYNC_TIMEOUT - Duration::from_millis(100);
        for _ in 0..10 {
            h.advance(step);
            h.output(0, line());
        }
        assert_eq!(h.attaches(), 1);
        assert!(h.is_open(0));
        assert_eq!(h.types(0), START, "written once");

        // Caught up; the session prints on, and nothing is answered.
        let printing = |h: &mut Harness, d: Duration| {
            for _ in 0..4 {
                h.output(0, line());
                h.advance(d / 4);
            }
        };
        printing(&mut h, APP_SYNC_TIMEOUT * 2);
        assert_eq!(h.types(0)[2..], ["get_state"], "the probe, again");
        printing(&mut h, REATTACH_TIMEOUT);
        assert!(!h.is_open(0));
    }

    /// While catching up, a network that stalls is still noticed.
    #[test]
    fn a_stalled_catch_up_is_replaced() {
        let start = Start {
            sync: Rc::default(),
            resume: Some(1000),
        };
        let mut h = Harness::start(100_000, start);
        h.output(0, json!({"type": "unknown"}));
        h.advance(APP_SYNC_TIMEOUT);
        assert_eq!(h.writes(0).len(), 2, "output arrived meanwhile");
        h.advance(APP_SYNC_TIMEOUT);
        assert_eq!(h.types(0)[2..], ["get_state"], "the probe, again");
        h.advance(REATTACH_TIMEOUT);
        assert!(!h.is_open(0));
    }

    /// An attachment past the end ends at once (babysit: "resume offset is
    /// beyond output end"); the status after it says the session restarted:
    /// it starts over with a window at the new end.
    #[test]
    fn output_shorter_than_the_offset_starts_over() {
        let mut h = Harness::start(100, Start::default());
        let after = h.sync();
        // The session restarts with less output; the attachment ends.
        h.pipe.output_bytes.store(10, Ordering::SeqCst);
        h.pipe.attaches.lock().unwrap()[0].out = None;
        h.run();
        assert_eq!(h.attaches(), 2);
        assert_eq!(h.since(1), 10 - 1, "a byte before the end");
        assert_eq!(h.types(1), START);
        assert!(
            h.notices()
                .iter()
                .any(|n| n.contains(&format!("before offset {after}")))
        );
        assert_eq!(h.count(|u| matches!(u, Update::Window { from: 0, .. })), 2);
        let state = h.id_of(1, "get_state");
        h.output(1, response(&state, "get_state", json!({})));
        assert_eq!(h.count(|u| matches!(u, Update::Synced)), 2);
    }

    #[test]
    fn other_clients_long_responses_are_skipped_unparsed() {
        let mut s = SyncState::with_prefix("c");
        s.resume();
        let big = "x".repeat(BIG_LINE);
        // Another client's long response, cut off (not valid JSON): parsing
        // it would apply it as a text line.
        let other = format!(
            r#"{{"id":"other-1","type":"response","command":"get_messages","success":true,"data":{{"messages":["{big}"#
        );
        assert_eq!(response_head(other.as_bytes()), Some(Some("other-1")));
        assert_eq!(s.on_frame(other.as_bytes()), None);
        assert_eq!(s.skipped, 1);
        // Ours is parsed.
        let mine = s.prepare(command::get_state()).unwrap();
        let id = serde_json::from_slice::<Value>(&mine).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let ours = response(&id, "get_state", json!({"x": big})).to_string();
        assert!(s.on_frame(ours.as_bytes()).is_some());
        // Another client's long answer to any other command is parsed and
        // shown; so is a short one, and a long line that is not a response.
        let other_long = response("other-3", "get_state", json!({"x": big})).to_string();
        assert!(s.on_frame(other_long.as_bytes()).is_some());
        let short = response("other-2", "get_state", json!({})).to_string();
        assert!(s.on_frame(short.as_bytes()).is_some());
        let long = json!({"type": "message_update", "text": big}).to_string();
        assert!(s.on_frame(long.as_bytes()).is_some());
        assert_eq!(s.skipped, 1);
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

    /// Lines the dialog scan leaves out count at most
    /// [`DIALOG_SCAN_SKIPPED_COUNT`] each: many long ones after a dialog
    /// do not hide it, while the bytes read stay those of the output.
    #[test]
    fn the_dialog_scan_counts_lines_left_out_a_little() {
        let request =
            json!({"type": "extension_ui_request", "id": "a", "method": "confirm", "title": "?"});
        let mut records = vec![request];
        let update = json!({"type": "message_update", "x": "u".repeat(20_000)});
        // 20 × 20 KB: 400 KB of lines left out, counted as 80 KiB.
        records.extend(std::iter::repeat_n(update, 20));
        let output = jsonl(&records);
        let pipe = Pipe::default();
        *pipe.output.lock().unwrap() = Some(output.clone());
        pipe.filters.store(true, Ordering::SeqCst);
        let session = SessionRef::new("local", "s");
        let marks =
            futures::executor::block_on(scan_before(&pipe, &session, output.len() as u64)).unwrap();
        assert_eq!(marks.len(), 1, "the dialog");
    }

    /// The output's size can be inside a line still being written: the
    /// attach starts a byte before it and drops that line's start, the
    /// window reads it once it is complete (here from the gap after the
    /// window), and no fragment of it shows.
    #[test]
    fn an_open_inside_a_line_shows_that_line_whole() {
        let user =
            |t: &str| json!({"type": "message_end", "message": {"role": "user", "content": t}});
        let (a, c, d) = (user("a"), user("c"), user("d"));
        let mut output = jsonl(std::slice::from_ref(&a));
        let c_start = output.len() as u64;
        let c_text = c.to_string();
        let split = 12;
        output.extend(&c_text.as_bytes()[..split]);
        let o = output.len() as u64;
        let pipe = Pipe::default();
        *pipe.output.lock().unwrap() = Some(output.clone());
        pipe.filters.store(true, Ordering::SeqCst);
        let mut h = Harness::start_on(pipe, o, Start::default());
        assert_eq!(h.since(0), o - 1);
        assert_eq!(
            h.count(|u| matches!(u, Update::Window { .. })),
            0,
            "the window waits for the attach's first line: {:?}",
            h.seen
        );
        // Line c completes, then d comes.
        let mut rest = c_text.as_bytes()[split..].to_vec();
        rest.push(b'\n');
        let mut full = output.clone();
        full.extend(&rest);
        *h.pipe.output.lock().unwrap() = Some(full.clone());
        h.pipe.attaches.lock().unwrap()[0]
            .out
            .as_ref()
            .unwrap()
            .unbounded_send(rest)
            .unwrap();
        h.run();
        h.output(0, d.clone());
        let Some(Update::Window { frames, from }) =
            h.seen.iter().find(|u| matches!(u, Update::Window { .. }))
        else {
            panic!("a window: {:?}", h.seen)
        };
        assert_eq!(*from, 0);
        let shown: Vec<(String, u64)> = frames
            .iter()
            .map(|f| (String::from_utf8(f.bytes.clone()).unwrap(), f.start))
            .collect();
        assert_eq!(shown, [(a.to_string(), 0), (c_text.clone(), c_start)]);
        let lines: Vec<(String, u64)> = h
            .seen
            .iter()
            .filter_map(|u| match u {
                Update::Frame { bytes, start, .. } => {
                    Some((String::from_utf8(bytes.clone()).unwrap(), *start))
                }
                _ => None,
            })
            .collect();
        assert_eq!(lines, [(d.to_string(), full.len() as u64)]);
    }

    /// When the gap after the window cannot be read, the window still
    /// shows (its lines, and the dialogs asked in them, which the scan of
    /// the output before it does not cover), followed by a notice that
    /// says what is missing, then the lines read since.
    #[test]
    fn a_gap_that_cannot_be_read_keeps_the_window() {
        let user =
            |t: &str| json!({"type": "message_end", "message": {"role": "user", "content": t}});
        let ask = json!({"type": "extension_ui_request", "id": "q1", "method": "confirm",
            "title": "Proceed?", "message": ""});
        let (c, d) = (user("c"), user("d"));
        let mut output = jsonl(std::slice::from_ref(&ask));
        let c_start = output.len() as u64;
        let c_text = c.to_string();
        let split = 12;
        output.extend(&c_text.as_bytes()[..split]);
        let o = output.len() as u64;
        let pipe = Pipe::default();
        *pipe.output.lock().unwrap() = Some(output.clone());
        pipe.filters.store(true, Ordering::SeqCst);
        let mut h = Harness::start_on(pipe, o, Start::default());
        assert_eq!(h.count(|u| matches!(u, Update::Window { .. })), 0);
        // Line c completes, but reading it fails; then d comes.
        h.pipe.log_fails.store(true, Ordering::SeqCst);
        let mut rest = c_text.as_bytes()[split..].to_vec();
        rest.push(b'\n');
        let e = c_start + rest.len() as u64 + split as u64;
        h.pipe.attaches.lock().unwrap()[0]
            .out
            .as_ref()
            .unwrap()
            .unbounded_send(rest)
            .unwrap();
        h.run();
        h.output(0, d.clone());
        let window = h
            .seen
            .iter()
            .position(|u| matches!(u, Update::Window { .. }))
            .unwrap_or_else(|| panic!("a window: {:?}", h.seen));
        let Update::Window { frames, from } = &h.seen[window] else {
            unreachable!()
        };
        assert_eq!(*from, 0);
        let shown: Vec<u64> = frames.iter().map(|f| f.start).collect();
        assert_eq!(shown, [0], "the window's line (the dialog)");
        assert!(
            matches!(&h.seen[window + 1], Update::Notice { text, .. }
                if text.contains(&format!("from offset {c_start} to {e}"))),
            "{:?}",
            h.seen
        );
        let after: Vec<u64> = h.seen[window..]
            .iter()
            .filter_map(|u| match u {
                Update::Frame { start, .. } => Some(*start),
                _ => None,
            })
            .collect();
        assert_eq!(after, [e]);
    }

    /// A window read that does not finish within [`WINDOW_READ_TIMEOUT`]
    /// fails as one that could not be read: the transcript starts at the
    /// attach, with a notice.
    #[test]
    fn a_window_read_that_hangs_times_out() {
        let pipe = Pipe::default();
        pipe.hold_logs.store(true, Ordering::SeqCst);
        let mut h = Harness::start_on(pipe, 500, Start::default());
        h.advance(WINDOW_READ_TIMEOUT - Duration::from_millis(1));
        assert_eq!(h.count(|u| matches!(u, Update::Window { .. })), 0);
        h.advance(Duration::from_millis(1));
        assert!(
            h.seen.contains(&Update::Window {
                frames: Vec::new(),
                from: 500
            }),
            "{:?}",
            h.seen
        );
        assert!(
            h.notices()
                .iter()
                .any(|n| n.contains("before offset 500 could not be read")
                    && n.contains("no answer within 30 s")),
            "{:?}",
            h.notices()
        );
    }

    /// A gap read that does not finish within [`WINDOW_READ_TIMEOUT`]
    /// fails as one that could not be read: the window shows, with a
    /// notice that says which lines are missing, then the lines read since.
    #[test]
    fn a_gap_read_that_hangs_times_out() {
        let user =
            |t: &str| json!({"type": "message_end", "message": {"role": "user", "content": t}});
        let (a, c, d) = (user("a"), user("c"), user("d"));
        let mut output = jsonl(std::slice::from_ref(&a));
        let c_start = output.len() as u64;
        let c_text = c.to_string();
        let split = 12;
        output.extend(&c_text.as_bytes()[..split]);
        let o = output.len() as u64;
        let pipe = Pipe::default();
        *pipe.output.lock().unwrap() = Some(output.clone());
        pipe.filters.store(true, Ordering::SeqCst);
        let mut h = Harness::start_on(pipe, o, Start::default());
        // Line c completes, but reading it hangs; then d comes.
        h.pipe.hold_logs.store(true, Ordering::SeqCst);
        let mut rest = c_text.as_bytes()[split..].to_vec();
        rest.push(b'\n');
        let e = c_start + rest.len() as u64 + split as u64;
        h.pipe.attaches.lock().unwrap()[0]
            .out
            .as_ref()
            .unwrap()
            .unbounded_send(rest)
            .unwrap();
        h.run();
        h.output(0, d.clone());
        assert_eq!(h.count(|u| matches!(u, Update::Window { .. })), 0);
        h.advance(WINDOW_READ_TIMEOUT);
        let window = h
            .seen
            .iter()
            .position(|u| matches!(u, Update::Window { .. }))
            .unwrap_or_else(|| panic!("a window: {:?}", h.seen));
        assert!(
            matches!(&h.seen[window + 1], Update::Notice { text, .. }
                if text.contains(&format!("from offset {c_start} to {e}"))
                    && text.contains("no answer within")),
            "{:?}",
            h.seen
        );
        let after: Vec<u64> = h.seen[window..]
            .iter()
            .filter_map(|u| match u {
                Update::Frame { start, .. } => Some(*start),
                _ => None,
            })
            .collect();
        assert_eq!(after, [e]);
    }

    /// The window shows while the driver waits to attach again: an attach
    /// that ends at once does not hold it up, and with the attach's first
    /// line unknown the next attach starts at the window's end.
    #[test]
    fn the_window_shows_between_attaches() {
        let a = json!({"type": "message_end", "message": {"role": "user", "content": "a"}});
        let output = jsonl(std::slice::from_ref(&a));
        let o = output.len() as u64;
        let pipe = Pipe::default();
        *pipe.output.lock().unwrap() = Some(output);
        pipe.hold_logs.store(true, Ordering::SeqCst);
        pipe.dead_attaches.store(true, Ordering::SeqCst);
        let mut h = Harness::start_on(pipe, o, Start::default());
        assert_eq!(h.attaches(), 1);
        h.release_logs();
        assert_eq!(h.attaches(), 1, "still waiting to attach again");
        assert!(
            h.seen
                .iter()
                .any(|u| matches!(u, Update::Window { frames, .. } if frames.len() == 1)),
            "{:?}",
            h.seen
        );
        h.pipe.dead_attaches.store(false, Ordering::SeqCst);
        h.advance(RETRY_MAX);
        assert_eq!(h.attaches(), 2);
        assert_eq!(h.since(1), o, "at the window's end");
    }

    /// A deck window keeps every command response (another client's too),
    /// as the live lines do; it leaves out only what a transcript omits
    /// (`agent_end`), on a host whose babysit leaves out nothing too (the
    /// reducer ignores it then).
    #[test]
    fn a_deck_window_keeps_responses() {
        let lines = [
            json!({"type": "agent_start"}),
            response("other-1", "get_state", json!({})),
            json!({"type": "agent_end", "messages": []}),
            json!({"type": "agent_settled", "aborted": false}),
        ];
        for filters in [true, false] {
            let output = jsonl(&lines);
            let pipe = Pipe::default();
            *pipe.output.lock().unwrap() = Some(output.clone());
            pipe.filters.store(filters, Ordering::SeqCst);
            let h = Harness::start_on(pipe, output.len() as u64, Start::default());
            let frames = h.seen.iter().find_map(|u| match u {
                Update::Window { frames, .. } => Some(frames.len()),
                _ => None,
            });
            assert_eq!(
                frames,
                Some(if filters { 3 } else { 4 }),
                "filters: {filters}"
            );
        }
    }

    /// A window over output whose end is mostly lines left out (other
    /// clients' `get_messages` responses) reads earlier until the lines it
    /// shows hold a step; the dialog scan reads the output before its
    /// first line.
    #[test]
    fn a_window_reads_past_lines_left_out() {
        let mut records = Vec::new();
        let mut size = 0;
        let mut n = 0;
        while size < 2 << 20 {
            let text = format!("early {n} {}", "p".repeat(1000));
            let r = json!({"type": "message_end", "message": {"role": "user", "content": text}});
            size += r.to_string().len() + 1;
            records.push(r);
            n += 1;
        }
        for i in 0..6 {
            records.push(big_snapshot(512 << 10));
            records.push(json!({"type": "agent_end"}));
            let late = format!("late {i}");
            records
                .push(json!({"type": "message_end", "message": {"role": "user", "content": late}}));
        }
        let output = jsonl(&records);
        let o = output.len() as u64;
        let pipe = Pipe::default();
        *pipe.output.lock().unwrap() = Some(output.clone());
        pipe.filters.store(true, Ordering::SeqCst);
        let h = Harness::start_on(pipe.clone(), o, Start::default());
        let Some(Update::Window { frames, from }) = h
            .seen
            .iter()
            .find(|u| matches!(u, Update::Window { .. }))
            .cloned()
        else {
            panic!("no window: {:?}", h.seen)
        };
        let kept: u64 = frames.iter().map(|f| f.bytes.len() as u64 + 1).sum();
        assert!(kept >= TRANSCRIPT_STEP_BYTES, "kept {kept}");
        assert!(from > 0);
        assert!(
            frames
                .iter()
                .all(|f| matches!(Line::parse(&f.bytes), Line::Json(r) if !matches!(r.kind, Kind::Response(_))))
        );
        // In order, each once, up to the end.
        let mut pos = 0u64;
        let mut expected = Vec::new();
        for line in output.split_inclusive(|&b| b == b'\n') {
            let text = &line[..line.len() - 1];
            if pos >= from && !crate::tail::testing::skipped(text, TRANSCRIPT_SKIP) {
                expected.push(pos);
            }
            pos += line.len() as u64;
        }
        let starts: Vec<u64> = frames.iter().map(|f| f.start).collect();
        assert!(starts == expected);
        let first = frames[0].start;
        assert!(first >= from);
        assert!(
            pipe.untils.lock().unwrap().contains(&Some(first)),
            "the scan reads up to the window's first line"
        );
    }
}

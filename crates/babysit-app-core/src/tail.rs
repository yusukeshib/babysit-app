//! Read-only views: the replay of sessions the app does not control, or no
//! longer controls.
//!
//! `pi_rpc` sessions (pi RPC sessions the app did not start) and deck sessions that no
//! longer run show their transcript, plain processes their log, all read
//! with `babysit log --raw --since S` ([`crate::transport::Transport::log`]),
//! which has no way to write to the session. Reading starts near the end of
//! the output: S = max(0, output_bytes - window), with a window of
//! [`TRANSCRIPT_STEP_BYTES`] for transcripts (more is read on demand with
//! [`fetch_earlier`]) and [`TAIL_BYTES`] for logs; when S > 0 the partial
//! first line is dropped. There is no `get_messages` snapshot: every later
//! line is applied as it comes.
//!
//! A transcript is read leaving out the records its reducer ignores
//! ([`TRANSCRIPT_SKIP`], `babysit log --skip-json`, babysit 0.30.0), which
//! arrive as skip markers counted at their original length
//! ([`TailReader::with_markers`]); earlier output also stops at its end
//! (`--until`). A host whose babysit rejects these flags is read plain
//! ([`open_log`], [`finish_log`]). A Log view is never filtered.
//!
//! A running session is followed (`--follow`) until it exits. A session
//! whose list row says it does not run (exited, killed, dead) is read to the
//! current end only: `babysit log --follow` of a dead session never ends.
//!
//! [`TailReader`], [`strip_ansi`] and [`LogBuffer`] are pure; [`run_tail`]
//! drives them over a [`Transport`].

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, Result};
use futures::AsyncReadExt as _;
use futures::channel::mpsc::UnboundedSender;
use futures::future::{Either, FutureExt as _, select};
use futures::pin_mut;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use crate::framing::{Frame, Framer};
use crate::pi::sync::{
    ConnState, EndSignal, Link, Pause, Timing, Update, ended, exited, pause, read_rest,
    rest_unread, status_with_retries,
};
use crate::transport::{
    LogFilter, LogStream, SessionRef, SessionStatus, Transport, is_usage_error,
};
use crate::ui::data::const_str;
use crate::wake::Wake;

/// Bytes of a Log line kept (the rest is dropped; the Log view shows
/// [`MAX_LINE_CHARS`] characters anyway).
pub const MAX_LOG_LINE_BYTES: usize = 64 * 1024;

/// How much of the existing output a read-only Log view reads.
pub const TAIL_BYTES: u64 = 1024 * 1024;

/// How much a read-only transcript reads first, and then per step when the
/// user scrolls to the top ([`fetch_earlier`]). A full 6 MB log takes
/// about 8 s over ts://; 256 KiB shows within a second.
pub const TRANSCRIPT_STEP_BYTES: u64 = 256 * 1024;

/// Where a read-only view starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TailStart {
    /// S = max(0, output_bytes - window): the first byte shown. The window
    /// is [`TAIL_BYTES`] for a Log view and [`TRANSCRIPT_STEP_BYTES`] for a
    /// transcript.
    pub start: u64,
    /// The offset to read from: S - 1 when S > 0 (see [`TailReader`]),
    /// else 0.
    pub since: u64,
    /// Drop everything up to and including the first LF read.
    pub skip_first_line: bool,
}

/// The start of a read-only view of a session with `output_bytes` of
/// output.
///
/// When S > 0 reading starts one byte early, at S - 1, and the first line
/// read is dropped: if byte S - 1 is a LF, that line is empty and the line
/// starting at S is kept whole; otherwise the line containing S is partial
/// and goes.
pub fn tail_start(output_bytes: u64) -> TailStart {
    tail_start_within(output_bytes, TAIL_BYTES)
}

/// [`tail_start`] reading at most `window` bytes.
pub fn tail_start_within(output_bytes: u64, window: u64) -> TailStart {
    let start = output_bytes.saturating_sub(window);
    TailStart {
        start,
        since: start.saturating_sub(1),
        skip_first_line: start > 0,
    }
}

/// Frames a read-only stream from a [`TailStart`], dropping the partial
/// first line. Counts every byte (the offset to resume from).
#[derive(Debug, Clone)]
pub struct TailReader {
    framer: Framer,
    skip: bool,
    /// Where the first line after the dropped one starts, once it was
    /// read (a skip marker's line too).
    first_line: Option<u64>,
}

impl TailReader {
    pub fn new(start: TailStart) -> Self {
        Self::on(Framer::new(start.since), start)
    }

    /// A reader that keeps at most `max` bytes of a line (see
    /// [`Framer::with_max_line`]).
    pub fn with_max_line(start: TailStart, max: usize) -> Self {
        Self::on(Framer::with_max_line(start.since, max), start)
    }

    /// A reader of a filtered `babysit log` ([`crate::transport::LogFilter`],
    /// see [`Framer::with_markers`]): the lines skip markers stand for are
    /// counted, not returned. It reads a plain log as [`Self::new`] does.
    pub fn with_markers(start: TailStart) -> Self {
        Self::on(Framer::with_markers(start.since), start)
    }

    fn on(framer: Framer, start: TailStart) -> Self {
        Self {
            framer,
            skip: start.skip_first_line,
            first_line: None,
        }
    }

    /// Offset after every byte pushed so far; resume reading here, after
    /// [`Self::resync`] (see [`Framer::offset`]).
    pub fn offset(&self) -> u64 {
        self.framer.offset()
    }

    /// Drops what [`Self::offset`] does not count (a partial line that may
    /// be a skip marker); call it before pushing a stream resumed at
    /// [`Self::offset`] (see [`Framer::resync`]).
    pub fn resync(&mut self) {
        self.framer.resync();
    }

    /// Where the first line after the dropped partial one starts (the line
    /// of a skip marker too), once it was read.
    pub fn first_line(&self) -> Option<u64> {
        self.first_line
    }

    /// Offset after the last complete line: where the line being read
    /// starts.
    pub fn committed(&self) -> u64 {
        self.framer.committed()
    }

    /// The partial first line is still being dropped (no LF read yet).
    pub fn is_skipping(&self) -> bool {
        self.skip
    }

    /// Feeds bytes; returns the complete lines to show: not the partial
    /// first line (which can be a skip marker), nor skip markers.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Frame> {
        let mut frames = self.framer.push(chunk);
        if self.skip && !frames.is_empty() {
            frames.remove(0);
            self.skip = false;
        }
        if self.first_line.is_none() {
            self.first_line = frames.first().map(|f| f.start);
        }
        frames.retain(|f| !f.marker);
        frames
    }
}

/// Terminal output as plain text: escape sequences (CSI, OSC, DCS, ...)
/// and control characters are removed; a carriage return moves back to the
/// line start and later characters overwrite earlier ones, a backspace
/// moves back one character, as a terminal shows them.
pub fn strip_ansi(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut line: Vec<char> = Vec::new();
    let mut cursor = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: parameters and intermediates up to a final byte.
                Some('[') => {
                    for x in chars.by_ref() {
                        if ('@'..='~').contains(&x) {
                            break;
                        }
                    }
                }
                // OSC, DCS, SOS, PM, APC: a string up to BEL or ST (ESC \).
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    while let Some(x) = chars.next() {
                        if x == '\u{7}' {
                            break;
                        }
                        if x == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Character set selection takes one more character.
                Some('(' | ')' | '*' | '+') => {
                    chars.next();
                }
                _ => {}
            },
            '\r' => cursor = 0,
            '\u{8}' => cursor = cursor.saturating_sub(1),
            '\t' => put(&mut line, &mut cursor, '\t'),
            c if c.is_control() => {}
            c => put(&mut line, &mut cursor, c),
        }
    }
    line.into_iter().collect()
}

fn put(line: &mut Vec<char>, cursor: &mut usize, c: char) {
    if *cursor < line.len() {
        line[*cursor] = c;
    } else {
        line.push(c);
    }
    *cursor += 1;
}

/// The Log view's lines: the last [`LogBuffer::cap`] lines, each at most
/// [`MAX_LINE_CHARS`] characters.
#[derive(Debug, Clone)]
pub struct LogBuffer {
    lines: VecDeque<(u64, String)>,
    /// Unique per buffer made in the process (see [`Self::revision`]).
    id: u64,
    next_key: u64,
    cap: usize,
    /// Lines dropped from the front so far.
    pub dropped: u64,
}

/// Lines kept by default.
pub const LOG_LINES: usize = 5000;
/// Longer lines are cut (with `…`).
pub const MAX_LINE_CHARS: usize = 2000;

impl Default for LogBuffer {
    fn default() -> Self {
        Self::new(LOG_LINES)
    }
}

impl LogBuffer {
    pub fn new(cap: usize) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        Self {
            lines: VecDeque::new(),
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            next_key: 0,
            cap: cap.max(1),
            dropped: 0,
        }
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    /// Changes whenever the lines do; differs between buffers (a buffer
    /// and its clones aside).
    pub fn revision(&self) -> (u64, u64) {
        (self.id, self.next_key)
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn push(&mut self, text: String) {
        let text = if text.chars().count() > MAX_LINE_CHARS {
            let mut t: String = text.chars().take(MAX_LINE_CHARS).collect();
            t.push('…');
            t
        } else {
            text
        };
        self.lines.push_back((self.next_key, text));
        self.next_key += 1;
        while self.lines.len() > self.cap {
            self.lines.pop_front();
            self.dropped += 1;
        }
    }

    /// `$.log` as JSON (see [`Self::data`]).
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self.data(true)).expect("the log serializes")
    }

    /// `$.log`, with its `lines` only when `with_lines` (else none, the
    /// counts stay).
    pub fn data(&self, with_lines: bool) -> LogData<'_> {
        let lines = if with_lines {
            self.lines
                .iter()
                .map(|(key, text)| LogLineData {
                    key: *key,
                    kind: LogLineKind,
                    text,
                })
                .collect()
        } else {
            Vec::new()
        };
        LogData {
            lines,
            count: self.lines.len(),
            dropped: self.dropped,
            truncated: self.dropped > 0,
        }
    }
}

const_str!(LogLineKind = "log_line");

/// `$.log`: the open process session's Log view.
#[derive(Debug, Serialize, JsonSchema)]
pub struct LogData<'a> {
    /// The last lines, escapes stripped.
    lines: Vec<LogLineData<'a>>,
    count: usize,
    /// Lines dropped from the front (at most 5000 are kept).
    dropped: u64,
    truncated: bool,
}

impl LogData<'static> {
    /// No log (no process is open).
    pub fn empty() -> Self {
        Self {
            lines: Vec::new(),
            count: 0,
            dropped: 0,
            truncated: false,
        }
    }
}

/// A line of a process's output.
#[derive(Debug, Serialize, JsonSchema)]
pub struct LogLineData<'a> {
    key: u64,
    kind: LogLineKind,
    text: &'a str,
}

/// The lines a read-only transcript's replay leaves out
/// ([`LogFilter::skip`]): the reducer ignores `agent_end`, `turn_end` and
/// the answers to `get_messages` (every client's open adds one, holding
/// the whole conversation). A failed `get_messages` only adds a notice,
/// which a replay can do without. About half of a pi session's output.
pub const TRANSCRIPT_SKIP: &[&str] = &[
    "type=agent_end",
    "type=turn_end",
    "type=response,command=get_messages",
];

/// A `babysit log` opened by [`open_log`].
pub(crate) struct OpenedLog {
    pub stream: LogStream,
    /// Opened with a filter: babysit may reject it ([`finish_log`]).
    filtered: bool,
}

/// Opens `babysit log --raw` of `session` from `since` (following with
/// `follow`) with `filter`, or plain when the filter is empty or the
/// session's host rejected filters before
/// ([`Transport::log_filter_unsupported`]). Read it with a reader that
/// knows skip markers ([`TailReader::with_markers`]) and end it with
/// [`finish_log`].
pub(crate) fn open_log<T: Transport>(
    transport: &T,
    session: &SessionRef,
    since: u64,
    follow: bool,
    filter: &LogFilter,
) -> Result<OpenedLog> {
    let filtered = !filter.is_empty() && !transport.log_filter_unsupported(&session.host);
    let stream = if filtered {
        transport.log_with(session, since, follow, filter)
    } else {
        transport.log(session, since, follow)
    }
    .context("babysit log failed")?;
    Ok(OpenedLog { stream, filtered })
}

/// The reader of a stream from [`open_log`] ended (after `delivered` bytes
/// or none): waits for its end ([`crate::transport::StreamGuard::finish`]).
/// `Ok(true)` when it ended cleanly. `Ok(false)` when babysit rejected the
/// filter (a usage error before any output: a babysit older than 0.30.0):
/// the host is remembered ([`Transport::set_log_filter_unsupported`]) and
/// the caller reads the same again with a plain `babysit log`. Any other
/// failure is an error: what was read may be incomplete.
pub(crate) async fn finish_log<T: Transport>(
    transport: &T,
    session: &SessionRef,
    log: &mut OpenedLog,
    delivered: bool,
) -> Result<bool> {
    match log.stream.guard.finish().await {
        Ok(()) => Ok(true),
        Err(e) if log.filtered && !delivered && is_usage_error(&e) => {
            eprintln!(
                "babysit-app: {} rejects babysit log filters, reading plain output: {e:#}",
                session.host
            );
            transport.set_log_filter_unsupported(&session.host);
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// The lines of a session's output before `until`, reading from about
/// `from`: every complete line that starts at or after the first line
/// boundary at `from` and starts before `until`, but the lines a
/// transcript leaves out ([`TRANSCRIPT_SKIP`], when the host's babysit can).
///
/// A read-only view that started reading at `until` (see [`tail_start`])
/// dropped exactly the lines starting before `until`, so these frames are
/// what it lacks. Reads without `--follow`, so it ends at the current end
/// of the output even when no line starts after `until` yet. Never writes
/// to the session.
pub async fn fetch_earlier<T: Transport>(
    transport: &T,
    session: &SessionRef,
    from: u64,
    until: u64,
) -> Result<Vec<Frame>> {
    Ok(
        read_earlier(transport, session, from, until, TRANSCRIPT_SKIP)
            .await?
            .frames,
    )
}

/// What [`read_earlier`] read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Earlier {
    /// The lines, without those `skip` left out.
    pub frames: Vec<Frame>,
    /// The bytes of output it covered (those of the lines left out too).
    pub read: u64,
    /// Where the first line starting at or after `from`, and before
    /// `until`, starts: the first frame's start, or a line's left out
    /// before it.
    pub first_line: Option<u64>,
}

/// [`fetch_earlier`] leaving out the lines `skip` matches
/// ([`LogFilter::skip`]), and how many bytes of output it read. A babysit
/// that leaves out nothing (older than 0.30.0) reads them, and they are
/// returned.
///
/// Reading stops as soon as no line can start before `until` any more
/// (babysit's `--until`, or the app's check of what it reads): when the
/// partial first line it skips runs past `until`, or the line it reads
/// starts at or after `until`. Neither line is returned, and either can be
/// megabytes (a `get_messages` response): reading it whole would cost a
/// transfer the answer does not need.
pub(crate) async fn read_earlier<T: Transport>(
    transport: &T,
    session: &SessionRef,
    from: u64,
    until: u64,
    skip: &'static [&'static str],
) -> Result<Earlier> {
    let earlier = read_earlier_as(transport, session, from, until, skip, Unfiltered::Plain).await?;
    Ok(earlier.expect("read plain when babysit cannot filter"))
}

/// [`read_earlier`] only when the host's babysit filters (0.30.0):
/// `Ok(None)`, without reading, when it is known not to
/// ([`Transport::log_filter_unsupported`]), and when it rejects the filter
/// (the host is remembered, see [`finish_log`]): the same is not read
/// plain. For a read that is worth it only filtered (a deck session's
/// preview, whose plain output can hold megabytes of `get_messages`
/// responses that would compete with the snapshot).
pub(crate) async fn read_earlier_filtered<T: Transport>(
    transport: &T,
    session: &SessionRef,
    from: u64,
    until: u64,
    skip: &'static [&'static str],
) -> Result<Option<Earlier>> {
    read_earlier_as(transport, session, from, until, skip, Unfiltered::Skip).await
}

/// What [`read_earlier_as`] does when the host's babysit cannot filter.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unfiltered {
    /// Reads the plain output.
    Plain,
    /// Reads nothing (`None`).
    Skip,
}

async fn read_earlier_as<T: Transport>(
    transport: &T,
    session: &SessionRef,
    from: u64,
    until: u64,
    skip: &'static [&'static str],
    unfiltered: Unfiltered,
) -> Result<Option<Earlier>> {
    if unfiltered == Unfiltered::Skip && transport.log_filter_unsupported(&session.host) {
        return Ok(None);
    }
    let start = TailStart {
        start: from,
        since: from.saturating_sub(1),
        skip_first_line: from > 0,
    };
    let mut reader = TailReader::with_markers(start);
    let filter = LogFilter {
        until: Some(until),
        skip,
    };
    let mut log = open_log(transport, session, reader.offset(), false, &filter)?;
    let mut delivered = false;
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Vec::new();
    let done = |out: Vec<Frame>, reader: &TailReader| Earlier {
        frames: out,
        read: reader.offset() - start.since,
        first_line: reader.first_line().filter(|&s| s < until),
    };
    loop {
        let next_line = if reader.is_skipping() {
            reader.offset()
        } else {
            reader.committed()
        };
        if next_line >= until {
            return Ok(Some(done(out, &reader)));
        }
        match log.stream.reader.read(&mut buf).await {
            Ok(0) => {
                if finish_log(transport, session, &mut log, delivered)
                    .await
                    .context("reading earlier output")?
                {
                    return Ok(Some(done(out, &reader)));
                }
                if unfiltered == Unfiltered::Skip {
                    return Ok(None);
                }
                // Rejected before any output: the same, plain.
                log = open_log(
                    transport,
                    session,
                    reader.offset(),
                    false,
                    &LogFilter::default(),
                )?;
            }
            Err(e) => return Err(e).context("reading earlier output"),
            Ok(n) => {
                delivered = true;
                for frame in reader.push(&buf[..n]) {
                    if frame.start >= until {
                        return Ok(Some(done(out, &reader)));
                    }
                    out.push(frame);
                }
            }
        }
    }
}

/// What a read-only view turns lines into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailMode {
    /// pi RPC records for the reducer ([`Update::Frame`]).
    Transcript,
    /// Plain text without escapes ([`Update::LogLine`]).
    Log,
}

impl TailMode {
    /// What the view's `babysit log` leaves out: a transcript the lines
    /// its reducer ignores ([`TRANSCRIPT_SKIP`]), a Log view nothing.
    fn filter(self) -> LogFilter {
        match self {
            TailMode::Transcript => LogFilter {
                until: None,
                skip: TRANSCRIPT_SKIP,
            },
            TailMode::Log => LogFilter::default(),
        }
    }

    /// The reader of the view's output from `start`.
    fn reader(self, start: TailStart) -> TailReader {
        match self {
            TailMode::Transcript => TailReader::with_markers(start),
            TailMode::Log => TailReader::with_max_line(start, MAX_LOG_LINE_BYTES),
        }
    }
}

/// How far behind the output a transcript kept from earlier (the engine's
/// mirror) may be for its replay to read on from where it ends
/// ([`run_tail`]'s `resume`); with more, the last
/// [`TRANSCRIPT_STEP_BYTES`] are read instead, as on a first open.
pub const RESUME_MAX_BYTES: u64 = 1024 * 1024;

/// Reads a session's output read-only (or the receiver of `updates` goes
/// away): a running session until it exits, one that `end` already says
/// has ended only to the current end of its output. Reports
/// [`Update::Tail`] once reading starts, then lines, offsets and connection
/// states, as [`crate::pi::sync::run_session`] does. When the session ends
/// while it is followed (`end` fires, or `status` says so after the stream
/// ended), the rest of the output is read and the session reported as
/// exited with that status. Never writes to the session. `wake` ends the
/// pauses before trying again after a failure (see [`crate::wake`]).
///
/// `resume`: a transcript shown already ends with the line that ends at
/// this offset: reading starts there when the output is at most
/// [`RESUME_MAX_BYTES`] longer (its [`Update::Tail`] then starts there),
/// else as without it. (A Log view never resumes.)
pub async fn run_tail<T: Transport>(
    transport: &T,
    session: SessionRef,
    mode: TailMode,
    resume: Option<u64>,
    end: EndSignal,
    updates: UnboundedSender<Update>,
    wake: Wake,
) -> Result<()> {
    let timing = Timing::real(wake);
    let result = drive_tail(transport, session, mode, resume, end, &updates, &timing).await;
    if let Err(e) = &result {
        let _ = updates.unbounded_send(Update::State(ConnState::Error(format!("{e:#}"))));
    }
    result
}

/// Turns bytes into updates; false when the view went away.
fn push(
    reader: &mut TailReader,
    mode: TailMode,
    bytes: &[u8],
    send: &impl Fn(Update) -> bool,
) -> bool {
    for frame in reader.push(bytes) {
        send(match mode {
            TailMode::Transcript => Update::Frame {
                bytes: frame.bytes,
                start: frame.start,
                end: frame.end,
            },
            TailMode::Log => Update::LogLine(strip_ansi(&frame.bytes)),
        });
    }
    send(Update::Offset(reader.offset()))
}

/// The session ended with status `s`: reads the rest of its output
/// ([`read_rest`]), then reports the end with the offset read.
async fn end_tail<T: Transport>(
    transport: &T,
    session: &SessionRef,
    s: SessionStatus,
    reader: &mut TailReader,
    mode: TailMode,
    send: &impl Fn(Update) -> bool,
) -> Result<()> {
    reader.resync();
    match read_rest(transport, session, reader.offset(), &mode.filter(), |b| {
        push(reader, mode, b, send)
    })
    .await
    {
        Ok(true) => {}
        Ok(false) => return Ok(()), // the view went away
        Err(e) => {
            send(rest_unread(&e));
        }
    }
    send(exited(s, reader.offset()));
    Ok(())
}

async fn drive_tail<T: Transport>(
    transport: &T,
    session: SessionRef,
    mode: TailMode,
    resume: Option<u64>,
    mut end: EndSignal,
    updates: &UnboundedSender<Update>,
    timing: &Timing,
) -> Result<()> {
    let send = |u: Update| updates.unbounded_send(u).is_ok();
    send(Update::State(ConnState::Connecting));
    // Known to have ended (its list row): never follow it.
    let known_end = end.try_recv().ok().flatten();
    let status = status_with_retries(transport, &session, updates, timing).await;
    // Or told while `status` was asked again (which can take long).
    let known_end = known_end.or_else(|| end.try_recv().ok().flatten());
    let resume = resume.filter(|at| {
        mode == TailMode::Transcript
            && status.output_bytes >= *at
            && status.output_bytes - at <= RESUME_MAX_BYTES
    });
    let start = match (mode, resume) {
        // At the start of a line: nothing to drop.
        (_, Some(at)) => TailStart {
            start: at,
            since: at,
            skip_first_line: false,
        },
        (TailMode::Transcript, None) => {
            tail_start_within(status.output_bytes, TRANSCRIPT_STEP_BYTES)
        }
        (TailMode::Log, None) => tail_start(status.output_bytes),
    };
    let mut reader = mode.reader(start);
    let filter = mode.filter();
    let mut buf = vec![0u8; 64 * 1024];
    let tail = Update::Tail {
        start: start.start,
        output_bytes: status.output_bytes,
    };
    if let Some(s) = known_end.or_else(|| (!status.is_running()).then(|| status.clone())) {
        // Not running: read what there is, without following. A log that
        // failed part way is an error, not the whole output.
        if send(tail)
            && read_rest(transport, &session, reader.offset(), &filter, |b| {
                push(&mut reader, mode, b, &send)
            })
            .await?
        {
            send(exited(s, reader.offset()));
        }
        return Ok(());
    }
    let end = ended(end).fuse();
    pin_mut!(end);
    let mut first = Some(tail);
    let mut link = Link::new(false);
    // The host rejected the filter: follow with a plain `babysit log`.
    let mut plain = false;
    loop {
        // A later stream starts one byte early and drops that byte: one
        // that works delivers at least it, so it proves itself even when
        // the session prints nothing new. It resumes where the reader
        // counted to, so not inside a skip marker.
        reader.resync();
        let early = u64::from(first.is_none() && reader.offset() > 0);
        let filter = if plain { LogFilter::default() } else { filter };
        let mut log = open_log(transport, &session, reader.offset() - early, true, &filter)?;
        let mut skip = early as usize;
        let mut delivered = false;
        // The first stream counts as working at once: `status` just
        // answered.
        let mut proven = false;
        if let Some(tail) = first.take() {
            if !send(tail) {
                return Ok(());
            }
            link.set_live();
            proven = true;
        }
        let before = reader.offset();
        let ended = loop {
            let read = log.stream.reader.read(&mut buf);
            let event = match select(read, &mut end).await {
                Either::Left((r, _)) => Either::Left(r),
                Either::Right((s, _)) => Either::Right(s),
            };
            match event {
                Either::Left(Ok(0) | Err(_)) => break None,
                Either::Left(Ok(n)) => {
                    delivered = true;
                    if !proven {
                        proven = true;
                        if link.proved() {
                            link.set_live();
                            send(Update::State(ConnState::Live));
                        }
                    }
                    let dropped = skip.min(n);
                    skip -= dropped;
                    if !push(&mut reader, mode, &buf[dropped..n], &send) {
                        return Ok(()); // the view went away
                    }
                }
                Either::Right(s) => break Some(s),
            }
        };
        if ended.is_none() {
            match finish_log(transport, &session, &mut log, delivered).await {
                Ok(true) => {}
                // Rejected before any output: follow again at once, plain.
                Ok(false) => {
                    plain = true;
                    continue;
                }
                Err(e) => eprintln!("babysit-app: following {session:?}: {e:#}"),
            }
        }
        drop(log);
        if let Some(s) = ended {
            return end_tail(transport, &session, s, &mut reader, mode, &send).await;
        }
        let status = transport.status(&session).await;
        if let Ok(s) = &status
            && !s.is_running()
        {
            return end_tail(transport, &session, s.clone(), &mut reader, mode, &send).await;
        }
        let progressed = reader.offset() > before;
        let wait = link.lost(reader.offset(), progressed, status.as_ref().err(), |u| {
            send(u);
        });
        match pause(wait, timing, None, &mut end).await {
            Pause::Elapsed => {}
            Pause::Closed => return Ok(()),
            Pause::Ended(s) => {
                return end_tail(transport, &session, s, &mut reader, mode, &send).await;
            }
        }
    }
}

/// What test transports share to answer [`Transport::log_with`] as
/// babysit 0.30.0 does.
#[cfg(test)]
pub(crate) mod testing {
    use serde_json::Value;

    use crate::framing::skip_marker;
    use crate::transport::{LogFilter, ProcessFailed, StreamGuard};

    /// What `babysit log --raw --since since` with `filter` sends of
    /// `output` (without `--follow`): a complete line whose start is known
    /// (`since` is 0, or byte `since - 1` is a LF) that a skip rule matches
    /// is a marker line; the first partial line passes as it is; `--until`
    /// stops after the line that holds byte `until - 1`.
    pub(crate) fn filtered_log(output: &[u8], since: usize, filter: &LogFilter) -> Vec<u8> {
        let mut out = Vec::new();
        let mut pos = since.min(output.len());
        let mut known = pos == 0 || output[pos - 1] == b'\n';
        while pos < output.len() {
            if filter.until.is_some_and(|u| pos as u64 >= u) {
                break;
            }
            let lf = output[pos..].iter().position(|&b| b == b'\n');
            let end = lf.map_or(output.len(), |i| pos + i + 1);
            let line = &output[pos..end];
            if known && lf.is_some() && skipped(&line[..line.len() - 1], filter.skip) {
                out.extend(skip_marker(line.len() as u64));
                out.push(b'\n');
            } else {
                out.extend_from_slice(line);
            }
            if filter.until.is_some_and(|u| end as u64 >= u) {
                break;
            }
            pos = end;
            known = true;
        }
        out
    }

    /// Whether a skip rule (`K=V[,K=V...]`) matches `line`'s top-level
    /// string members.
    fn skipped(line: &[u8], rules: &[&str]) -> bool {
        let Ok(Value::Object(m)) = serde_json::from_slice(line) else {
            return false;
        };
        rules.iter().any(|rule| {
            rule.split(',').all(|kv| {
                let (k, v) = kv.split_once('=').expect("K=V");
                m.get(k).and_then(Value::as_str) == Some(v)
            })
        })
    }

    /// The end of a `babysit log` older than 0.30.0 given the filter flags:
    /// clap's usage error.
    pub(crate) struct Rejected;

    impl StreamGuard for Rejected {
        fn finish(
            &mut self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + '_>>
        {
            Box::pin(async {
                Err(ProcessFailed {
                    command: "babysit".into(),
                    code: Some(2),
                    stderr: "error: unexpected argument '--until' found\n\nUsage: babysit log"
                        .into(),
                }
                .into())
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pi::reducer::{Transcript, apply};
    use crate::pi::rpc::Line;
    use serde_json::json;

    fn texts(frames: &[Frame]) -> Vec<String> {
        frames
            .iter()
            .map(|f| String::from_utf8(f.bytes.clone()).unwrap())
            .collect()
    }

    #[test]
    fn tail_start_reads_the_last_window() {
        assert_eq!(
            tail_start(1000),
            TailStart {
                start: 0,
                since: 0,
                skip_first_line: false
            }
        );
        assert_eq!(tail_start(TAIL_BYTES).start, 0);
        let t = tail_start(20 * 1024 * 1024);
        assert_eq!(t.start, 20 * 1024 * 1024 - TAIL_BYTES);
        assert_eq!(t.since, t.start - 1);
        assert!(t.skip_first_line);
    }

    #[test]
    fn drops_the_partial_first_line() {
        let stream = b"first line\nsecond line\nthird\n";
        // S falls inside "second line": it is dropped, "third" stays.
        let s = 14u64;
        let start = TailStart {
            start: s,
            since: s - 1,
            skip_first_line: true,
        };
        let mut r = TailReader::new(start);
        let frames = r.push(&stream[(s - 1) as usize..]);
        assert_eq!(texts(&frames), ["third"]);
        assert_eq!(r.offset(), stream.len() as u64);

        // S right after a LF: the line starting at S is kept whole.
        let s = 11u64;
        let mut r = TailReader::new(TailStart {
            start: s,
            since: s - 1,
            skip_first_line: true,
        });
        let mut out = Vec::new();
        // Byte by byte: the skip applies to the first frame only.
        for b in &stream[(s - 1) as usize..] {
            out.extend(r.push(std::slice::from_ref(b)));
        }
        assert_eq!(texts(&out), ["second line", "third"]);

        // S = 0: nothing is dropped.
        let mut r = TailReader::new(tail_start(stream.len() as u64));
        assert_eq!(texts(&r.push(stream)).len(), 3);
    }

    #[test]
    fn strips_escapes_and_applies_carriage_returns() {
        assert_eq!(
            strip_ansi(b"\x1b[32mline 1\x1b[0m progress\r done 1\r"),
            " done 1progress"
        );
        assert_eq!(strip_ansi(b"\x1b]0;title\x07ok"), "ok");
        assert_eq!(
            strip_ansi(b"\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\"),
            "link"
        );
        assert_eq!(strip_ansi(b"\x1b(Bab\x08c\x1b[2K\x1b[?25l"), "ac");
        assert_eq!(strip_ansi(b"a\tb\x00\x07c"), "a\tbc");
        assert_eq!(strip_ansi("é".as_bytes()), "é");
        assert_eq!(strip_ansi(b"bad \xff utf8"), "bad \u{fffd} utf8");
    }

    #[test]
    fn log_buffer_caps_lines() {
        let mut b = LogBuffer::new(3);
        for i in 0..5 {
            b.push(format!("l{i}"));
        }
        let v = b.to_value();
        let lines = v["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            json!({"key": 2, "kind": "log_line", "text": "l2"})
        );
        assert_eq!(v["dropped"], 2);
        assert_eq!(v["truncated"], true);
        b.push("x".repeat(MAX_LINE_CHARS + 10));
        let last = b.to_value()["lines"][2]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(last.chars().count(), MAX_LINE_CHARS + 1);
        assert!(last.ends_with('…'));
    }

    /// A recorded pi session read read-only from the middle of a line, as a
    /// subagent seen by someone else: the other client's commands are not
    /// in the stream, only pi's events and its responses to them.
    #[test]
    fn replays_a_recorded_stream_from_a_tail() {
        let stream: &[u8] = include_bytes!("../tests/fixtures/pi-session-tools.jsonl");
        // Start in the middle of the first `message_update` line after the
        // first prompt response.
        let needle = b"\"message_update\"";
        let anchor = stream
            .windows(needle.len())
            .position(|w| w == needle)
            .unwrap();
        let s = anchor as u64 + 3;
        let start = TailStart {
            start: s,
            since: s - 1,
            skip_first_line: true,
        };
        let mut reader = TailReader::new(start);
        let mut t = Transcript::new();
        let mut lines = 0;
        // Uneven chunks.
        for chunk in stream[start.since as usize..].chunks(777) {
            for f in reader.push(chunk) {
                let line = Line::parse(&f.bytes);
                assert!(
                    matches!(line, Line::Json(_)),
                    "every kept line is whole JSON"
                );
                apply(&mut t, &line);
                lines += 1;
            }
        }
        assert_eq!(reader.offset(), stream.len() as u64);
        let full = stream
            .split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .count();
        let before = stream[..s as usize].split(|b| *b == b'\n').count();
        assert_eq!(lines, full - before, "only the cut line is dropped");

        let v = t.to_value();
        let items = v["items"].as_array().unwrap();
        // The cut assistant message was already streaming: a placeholder
        // that its message_end completed.
        let assistants: Vec<&Value> = items.iter().filter(|i| i["kind"] == "assistant").collect();
        assert!(!assistants.is_empty());
        assert!(
            assistants.iter().all(|a| a["streaming"] == false),
            "{assistants:#?}"
        );
        assert!(items.iter().any(|i| i["kind"] == "tool"));
        assert!(items.iter().any(|i| i["kind"] == "user"));
        // Nothing was misread as raw or plain text.
        assert!(
            !items.iter().any(|i| i["kind"] == "text"),
            "{:#?}",
            items
                .iter()
                .filter(|i| i["kind"] == "text")
                .collect::<Vec<_>>()
        );
        assert_eq!(v["streaming"], false, "the recording ends settled");
    }

    // -- The read-only driver, on a fake transport and a fake clock -------

    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use futures::channel::mpsc::{UnboundedReceiver, unbounded};
    use futures::channel::oneshot;
    use futures::executor::LocalPool;
    use futures::task::LocalSpawnExt as _;
    use futures::{StreamExt as _, TryStreamExt as _};

    use crate::pi::sync::RETRY_MAX;
    use crate::pi::sync::testing::Clock;
    use crate::transport::{
        Attachment, LogStream, RunSpec, SessionInfo, SessionState, StreamGuard,
    };

    /// One `log` stream of [`Logs`].
    struct Opened {
        since: u64,
        follow: bool,
        /// Opened with [`Transport::log_with`] and this filter.
        filter: Option<LogFilter>,
        /// A following stream's output (dropped: it ends).
        out: Option<futures::channel::mpsc::UnboundedSender<Vec<u8>>>,
    }

    /// A session read with `log`: a stream that follows outputs what a test
    /// sends it, one that does not reads `output` from its offset.
    #[derive(Clone, Default)]
    struct Logs {
        output: Arc<Mutex<Vec<u8>>>,
        opened: Arc<Mutex<Vec<Opened>>>,
        status_fails: Arc<AtomicBool>,
        stopped: Arc<AtomicBool>,
        /// Following streams end at once, as when the host is unreachable.
        dead: Arc<AtomicBool>,
        /// Streams that do not follow fail at their end.
        failing: Arc<AtomicBool>,
        /// Babysit older than 0.30.0: [`Transport::log_with`] fails with a
        /// usage error, before any output.
        old: Arc<AtomicBool>,
        /// [`Transport::set_log_filter_unsupported`]'s hosts.
        filterless: Arc<Mutex<Vec<String>>>,
    }

    impl Logs {
        /// A stream from `since`, with `filter` when opened with it.
        fn open(&self, since: u64, follow: bool, filter: Option<LogFilter>) -> Result<LogStream> {
            let (tx, rx) = unbounded::<Vec<u8>>();
            let dead = self.dead.load(Ordering::SeqCst);
            let rejected = filter.is_some() && self.old.load(Ordering::SeqCst);
            self.opened.lock().unwrap().push(Opened {
                since,
                follow,
                filter,
                out: (follow && !dead && !rejected).then_some(tx),
            });
            if rejected {
                return Ok(LogStream {
                    reader: Box::pin(futures::io::Cursor::new(Vec::new())),
                    guard: Box::new(testing::Rejected),
                });
            }
            if follow {
                return Ok(LogStream {
                    reader: Box::pin(rx.map(Ok::<_, std::io::Error>).into_async_read()),
                    guard: Box::new(()),
                });
            }
            let output = self.output.lock().unwrap();
            let rest = testing::filtered_log(&output, since as usize, &filter.unwrap_or_default());
            let guard: Box<dyn StreamGuard> = if self.failing.load(Ordering::SeqCst) {
                Box::new(Failed)
            } else {
                Box::new(())
            };
            Ok(LogStream {
                reader: Box::pin(futures::io::Cursor::new(rest)),
                guard,
            })
        }

        /// The filter each stream was opened with, in order.
        fn filters(&self) -> Vec<Option<LogFilter>> {
            self.opened
                .lock()
                .unwrap()
                .iter()
                .map(|o| o.filter)
                .collect()
        }
    }

    /// The end of a `babysit log` that failed.
    struct Failed;

    impl StreamGuard for Failed {
        fn finish(
            &mut self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + '_>> {
            Box::pin(async { anyhow::bail!("babysit log failed (exit status 1): no session") })
        }
    }

    impl Transport for Logs {
        async fn status(&self, _: &SessionRef) -> Result<SessionStatus> {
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
                output_bytes: self.output.lock().unwrap().len() as u64,
                exit_code: None,
            })
        }
        fn attach(&self, _: &SessionRef, _: u64) -> Result<Attachment> {
            anyhow::bail!("read-only")
        }
        fn log(&self, _: &SessionRef, since: u64, follow: bool) -> Result<LogStream> {
            self.open(since, follow, None)
        }
        fn log_with(
            &self,
            _: &SessionRef,
            since: u64,
            follow: bool,
            filter: &LogFilter,
        ) -> Result<LogStream> {
            self.open(since, follow, Some(*filter))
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

    /// A read-only driver on [`Logs`] and a [`Clock`].
    struct Tail {
        pool: LocalPool,
        logs: Logs,
        clock: Clock,
        updates: UnboundedReceiver<Update>,
        end: Option<oneshot::Sender<SessionStatus>>,
        seen: Vec<Update>,
        result: Rc<RefCell<Option<Result<()>>>>,
    }

    impl Tail {
        fn start(logs: Logs) -> Self {
            Self::start_with(logs, Wake::default())
        }

        /// [`Tail::start`] with `wake`.
        fn start_with(logs: Logs, wake: Wake) -> Self {
            let pool = LocalPool::new();
            let clock = Clock::default();
            let (up_tx, up_rx) = unbounded();
            let (end_tx, end_rx) = oneshot::channel();
            let timing = clock.timing(Duration::from_secs(3600), wake);
            let l = logs.clone();
            let result = Rc::new(RefCell::new(None));
            let done = result.clone();
            pool.spawner()
                .spawn_local(async move {
                    let session = SessionRef::new("local", "s");
                    let r = drive_tail(
                        &l,
                        session,
                        TailMode::Transcript,
                        None,
                        end_rx,
                        &up_tx,
                        &timing,
                    )
                    .await;
                    *done.borrow_mut() = Some(r);
                })
                .unwrap();
            let mut t = Self {
                pool,
                logs,
                clock,
                updates: up_rx,
                end: Some(end_tx),
                seen: Vec::new(),
                result,
            };
            t.run();
            t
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

        /// The following stream `i` outputs `bytes`.
        fn output(&mut self, i: usize, bytes: &[u8]) {
            let opened = self.logs.opened.lock().unwrap();
            opened[i]
                .out
                .as_ref()
                .unwrap()
                .unbounded_send(bytes.to_vec())
                .unwrap();
            drop(opened);
            self.run();
        }

        /// The following stream `i` ends.
        fn cut(&mut self, i: usize) {
            self.logs.opened.lock().unwrap()[i].out = None;
            self.run();
        }

        fn end(&mut self, state: &str) {
            let _ = self.end.take().unwrap().send(SessionStatus {
                state: SessionState::Stopped(state.into()),
                output_bytes: 0,
                exit_code: None,
            });
            self.run();
        }

        fn opened(&self) -> usize {
            self.logs.opened.lock().unwrap().len()
        }

        fn frames(&self) -> Vec<String> {
            self.seen
                .iter()
                .filter_map(|u| match u {
                    Update::Frame { bytes, .. } => Some(String::from_utf8(bytes.clone()).unwrap()),
                    _ => None,
                })
                .collect()
        }

        fn count(&self, f: impl Fn(&Update) -> bool) -> usize {
            self.seen.iter().filter(|u| f(u)).count()
        }

        fn exited_after_last(&self) -> bool {
            let last = self
                .seen
                .iter()
                .rposition(|u| matches!(u, Update::Frame { bytes, .. } if bytes == b"last"));
            let exited = self
                .seen
                .iter()
                .position(|u| matches!(u, Update::State(ConnState::Exited(_))));
            matches!((last, exited), (Some(l), Some(e)) if l < e)
        }
    }

    /// When a followed session ends, its last output (still on its way
    /// on the stream, or after the stream ended) is read before the end.
    #[test]
    fn a_followed_session_reads_its_rest_when_it_ends() {
        // The end signal fires during the pause after the stream ended.
        let mut t = Tail::start(Logs::default());
        assert_eq!(t.opened(), 1);
        t.output(0, b"first\n");
        *t.logs.output.lock().unwrap() = b"first\nlast\n".to_vec();
        t.cut(0);
        assert!(t.result.borrow().is_none());
        t.end("dead");
        assert_eq!(t.frames(), ["first", "last"]);
        assert!(t.exited_after_last(), "{:?}", t.seen);
        assert!(
            t.seen
                .contains(&Update::State(ConnState::Exited(SessionStatus {
                    state: SessionState::Stopped("dead".into()),
                    output_bytes: 11,
                    exit_code: None,
                })))
        );
        assert!(matches!(*t.result.borrow(), Some(Ok(()))));

        // The stream ends, and `status` says the session stopped with
        // more output than was read.
        let mut t = Tail::start(Logs::default());
        t.output(0, b"first\n");
        *t.logs.output.lock().unwrap() = b"first\nlast\n".to_vec();
        t.logs.stopped.store(true, Ordering::SeqCst);
        t.cut(0);
        assert_eq!(t.frames(), ["first", "last"]);
        assert!(t.exited_after_last(), "{:?}", t.seen);

        // The end signal fires while following.
        let mut t = Tail::start(Logs::default());
        t.output(0, b"first\n");
        *t.logs.output.lock().unwrap() = b"first\nlast\n".to_vec();
        t.end("exited");
        assert_eq!(t.frames(), ["first", "last"]);
        assert!(t.exited_after_last(), "{:?}", t.seen);
    }

    /// While the host cannot be reached, streams end at once and `status`
    /// fails: the outage is reported once, nothing says it is live. A
    /// later stream starts a byte early, so it proves itself without new
    /// output, and that byte is not read twice.
    #[test]
    fn an_outage_of_a_followed_session_is_reported_once() {
        let mut t = Tail::start(Logs::default());
        t.output(0, b"first\n");
        t.logs.dead.store(true, Ordering::SeqCst);
        t.logs.status_fails.store(true, Ordering::SeqCst);
        t.cut(0);
        for _ in 0..10 {
            t.advance(RETRY_MAX);
        }
        assert!(t.opened() >= 10, "{}", t.opened());
        let reconnecting = |u: &Update| matches!(u, Update::State(ConnState::Reconnecting { .. }));
        let live = |u: &Update| matches!(u, Update::State(ConnState::Live));
        assert_eq!(t.count(reconnecting), 1);
        assert_eq!(t.count(live), 0);
        assert_eq!(
            t.count(|u| matches!(u, Update::Notice { .. })),
            1,
            "{:?}",
            t.seen
        );

        t.logs.dead.store(false, Ordering::SeqCst);
        t.logs.status_fails.store(false, Ordering::SeqCst);
        *t.logs.output.lock().unwrap() = b"first\n".to_vec();
        t.advance(RETRY_MAX);
        let n = t.opened() - 1;
        let (since, follow) = {
            let o = &t.logs.opened.lock().unwrap()[n];
            (o.since, o.follow)
        };
        assert!(follow);
        assert_eq!(since, 5, "one byte early");
        t.output(n, b"\n");
        assert_eq!(t.count(live), 1);
        t.output(n, b"second\n");
        assert_eq!(t.frames(), ["first", "second"]);
        assert!(t.seen.contains(&Update::Offset(13)));
    }

    /// A host that cannot be reached when the session opens: the first
    /// `status` is asked again for as long as the driver runs (reported
    /// once), sooner when the wake says the network is back, and the
    /// session is read once it answers.
    #[test]
    fn the_first_status_is_asked_until_it_answers() {
        let logs = Logs::default();
        *logs.output.lock().unwrap() = b"first\n".to_vec();
        logs.status_fails.store(true, Ordering::SeqCst);
        let wake = Wake::default();
        let mut t = Tail::start_with(logs, wake.clone());
        for _ in 0..8 {
            t.advance(RETRY_MAX);
        }
        assert_eq!(t.opened(), 0);
        assert!(t.result.borrow().is_none(), "the driver runs");
        let notices = |t: &Tail| t.count(|u| matches!(u, Update::Notice { .. }));
        assert_eq!(notices(&t), 1, "{:?}", t.seen);
        // Back: the wake ends the pause at once, without the clock.
        t.logs.status_fails.store(false, Ordering::SeqCst);
        wake.notify();
        t.run();
        assert_eq!(t.opened(), 1);
        t.output(0, b"first\n");
        assert_eq!(t.frames(), ["first"]);
        assert_eq!(notices(&t), 1);
    }

    /// The wake ends the pause before following again after the stream
    /// ended; it does not end a stream that works.
    #[test]
    fn the_wake_ends_the_pause_before_following_again() {
        let wake = Wake::default();
        let mut t = Tail::start_with(Logs::default(), wake.clone());
        t.output(0, b"first\n");
        wake.notify();
        t.run();
        assert_eq!(t.opened(), 1, "a working stream stays");
        t.cut(0);
        assert_eq!(t.opened(), 1, "pausing");
        wake.notify();
        t.run();
        assert_eq!(t.opened(), 2);
    }

    /// A `babysit log` that fails part way is an error, not the whole
    /// output of a session that ended.
    #[test]
    fn a_failed_log_of_an_ended_session_is_an_error() {
        let logs = Logs::default();
        *logs.output.lock().unwrap() = b"first\n".to_vec();
        logs.stopped.store(true, Ordering::SeqCst);
        logs.failing.store(true, Ordering::SeqCst);
        let (up_tx, mut up_rx) = unbounded();
        let (_end_tx, end_rx) = oneshot::channel();
        let session = SessionRef::new("local", "s");
        let r = futures::executor::block_on(run_tail(
            &logs,
            session,
            TailMode::Transcript,
            None,
            end_rx,
            up_tx,
            Wake::default(),
        ));
        assert!(r.is_err());
        let mut seen = Vec::new();
        while let Ok(u) = up_rx.try_recv() {
            seen.push(u);
        }
        assert!(
            seen.iter().any(
                |u| matches!(u, Update::State(ConnState::Error(e)) if e.contains("no session"))
            ),
            "{seen:?}"
        );
        assert!(
            !seen
                .iter()
                .any(|u| matches!(u, Update::State(ConnState::Exited(_))))
        );
    }

    /// A session's output read in small chunks, counting the bytes read.
    struct Chunked {
        output: Arc<Vec<u8>>,
        read: Arc<AtomicUsize>,
    }

    const CHUNK: usize = 4096;

    struct ChunkReader {
        output: Arc<Vec<u8>>,
        pos: usize,
        read: Arc<AtomicUsize>,
    }

    impl futures::io::AsyncRead for ChunkReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &mut [u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let rest = &self.output[self.pos..];
            let n = rest.len().min(buf.len()).min(CHUNK);
            buf[..n].copy_from_slice(&rest[..n]);
            self.pos += n;
            self.read.fetch_add(n, Ordering::SeqCst);
            std::task::Poll::Ready(Ok(n))
        }
    }

    impl Transport for Chunked {
        async fn status(&self, _: &SessionRef) -> Result<SessionStatus> {
            anyhow::bail!("not here")
        }
        fn attach(&self, _: &SessionRef, _: u64) -> Result<Attachment> {
            anyhow::bail!("not here")
        }
        fn log(&self, _: &SessionRef, since: u64, _: bool) -> Result<LogStream> {
            Ok(LogStream {
                reader: Box::pin(ChunkReader {
                    output: self.output.clone(),
                    pos: since as usize,
                    read: self.read.clone(),
                }),
                guard: Box::new(()),
            })
        }
        async fn screenshot(&self, _: &SessionRef) -> Result<crate::screen::Screen> {
            anyhow::bail!("not here")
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
            anyhow::bail!("not here")
        }
        async fn kill(&self, _: &SessionRef) -> Result<()> {
            Ok(())
        }
    }

    /// Earlier output is read only as far as the answer needs: not to the
    /// end of a long line that starts before `from`, nor a long line that
    /// starts at or after `until`.
    #[test]
    fn earlier_output_stops_at_long_lines() {
        let s = SessionRef::new("local", "s");
        let long = |n: usize| {
            let mut l = vec![b'x'; n];
            l.push(b'\n');
            l
        };
        // `from` and `until` inside one 1 MiB line: nothing starts there.
        let fake = Chunked {
            output: Arc::new(long(1 << 20)),
            read: Arc::default(),
        };
        let (from, until) = (300_000u64, 600_000u64);
        let frames = futures::executor::block_on(fetch_earlier(&fake, &s, from, until)).unwrap();
        assert!(frames.is_empty());
        let read = fake.read.load(Ordering::SeqCst) as u64;
        assert!(read <= until - from + CHUNK as u64, "read {read}");

        // A step whose `until` is followed by a 1 MiB line.
        let mut output = b"one\ntwo\n".to_vec();
        output.extend(long(1 << 20));
        let fake = Chunked {
            output: Arc::new(output),
            read: Arc::default(),
        };
        let frames = futures::executor::block_on(fetch_earlier(&fake, &s, 0, 8)).unwrap();
        assert_eq!(texts(&frames), ["one", "two"]);
        let read = fake.read.load(Ordering::SeqCst);
        assert!(read <= CHUNK, "read {read}");
        let earlier = futures::executor::block_on(read_earlier(&fake, &s, 0, 8, &[])).unwrap();
        assert_eq!(earlier.frames.len(), 2);
        assert!(earlier.read as usize <= CHUNK, "read {}", earlier.read);
    }

    // -- Filtered output (babysit 0.30.0's `--until`, `--skip-json`) -----

    /// A JSON line of type `ty`.
    fn typed(ty: &str) -> String {
        format!("{{\"type\":\"{ty}\"}}\n")
    }

    /// A reader with markers returns the lines that are not markers, a
    /// marker that is the partial first line included, and counts the
    /// bytes of the lines they stand for.
    #[test]
    fn a_reader_with_markers_drops_them_and_counts_their_lines() {
        let lines = [
            typed("a"),
            typed("agent_end"),
            typed("b"),
            typed("turn_end"),
        ];
        let output: Vec<u8> = lines.concat().into_bytes();
        let filter = LogFilter {
            until: None,
            skip: TRANSCRIPT_SKIP,
        };
        let at = |i: usize| lines[..i].iter().map(String::len).sum::<usize>() as u64;

        // From the start of the second line: reading starts at the LF
        // before it (dropped as the partial first line), and the line is a
        // marker.
        let s = at(1);
        let start = TailStart {
            start: s,
            since: s - 1,
            skip_first_line: true,
        };
        let bytes = testing::filtered_log(&output, start.since as usize, &filter);
        for chunk in [1, 3, bytes.len()] {
            let mut r = TailReader::with_markers(start);
            let mut out = Vec::new();
            for c in bytes.chunks(chunk) {
                out.extend(r.push(c));
            }
            assert_eq!(texts(&out), [r#"{"type":"b"}"#], "chunks of {chunk}");
            assert_eq!(out[0].start, at(2));
            assert_eq!(r.offset(), output.len() as u64);
            assert_eq!(r.first_line(), Some(at(1)), "the marker's line");
        }

        // From the first byte of the second line (byte S - 1 is its
        // start, after a LF): the first line read is its marker, dropped
        // as the partial first line.
        let start = TailStart {
            start: at(1) + 1,
            since: at(1),
            skip_first_line: true,
        };
        let mut r = TailReader::with_markers(start);
        let out = r.push(&testing::filtered_log(&output, at(1) as usize, &filter));
        assert_eq!(texts(&out), [r#"{"type":"b"}"#]);
        assert_eq!(r.first_line(), Some(at(2)));
        assert_eq!(r.offset(), output.len() as u64);

        // From inside the first line: it passes whole (its start is not
        // known) and is dropped; the marker of the second is counted.
        let start = TailStart {
            start: 3,
            since: 2,
            skip_first_line: true,
        };
        let mut r = TailReader::with_markers(start);
        let out = r.push(&testing::filtered_log(&output, 2, &filter));
        assert_eq!(texts(&out), [r#"{"type":"b"}"#]);
        assert_eq!(r.first_line(), Some(at(1)), "the marker's line");
        assert_eq!(r.offset(), output.len() as u64);
    }

    /// Earlier output asks babysit to stop at `until` and to leave out
    /// what it does not need: the lines come without the skipped ones,
    /// and `read` counts the bytes those cover.
    #[test]
    fn earlier_output_is_read_filtered_up_to_until() {
        let big = format!(
            "{{\"type\":\"response\",\"command\":\"get_messages\",\"x\":\"{}\"}}\n",
            "y".repeat(10_000)
        );
        let lines = [
            typed("a"),
            big.clone(),
            typed("agent_end"),
            typed("b"),
            typed("c"),
            typed("d"),
        ];
        let output: Vec<u8> = lines.concat().into_bytes();
        let at = |i: usize| lines[..i].iter().map(String::len).sum::<usize>() as u64;
        let logs = Logs::default();
        *logs.output.lock().unwrap() = output.clone();
        let s = SessionRef::new("local", "s");

        // `until` at line d: up to c.
        let (from, until) = (2u64, at(5));
        let earlier =
            futures::executor::block_on(read_earlier(&logs, &s, from, until, TRANSCRIPT_SKIP))
                .unwrap();
        assert_eq!(
            texts(&earlier.frames),
            [r#"{"type":"b"}"#, r#"{"type":"c"}"#]
        );
        assert_eq!(earlier.first_line, Some(at(1)), "the big line's");
        // Read to the end of line c (babysit's `--until`), from byte 1.
        assert_eq!(earlier.read, at(5) - 1);
        assert_eq!(
            logs.filters(),
            [Some(LogFilter {
                until: Some(until),
                skip: TRANSCRIPT_SKIP,
            })]
        );
        assert_eq!(logs.opened.lock().unwrap()[0].since, 1);

        // From the start, without a skip list: every line before `until`.
        let earlier = futures::executor::block_on(read_earlier(&logs, &s, 0, at(3), &[])).unwrap();
        assert_eq!(earlier.frames.len(), 3);
        assert_eq!(earlier.first_line, Some(0));
    }

    /// A babysit older than 0.30.0 rejects the flags (a usage error before
    /// any output): the same is read plain at once, and the host is
    /// remembered, so the next reads are plain from the start.
    #[test]
    fn a_babysit_without_filters_is_read_plain_and_remembered() {
        let lines = [typed("a"), typed("agent_end"), typed("b")];
        let logs = Logs::default();
        *logs.output.lock().unwrap() = lines.concat().into_bytes();
        logs.old.store(true, Ordering::SeqCst);
        let s = SessionRef::new("local", "s");
        let read = || {
            futures::executor::block_on(read_earlier(&logs, &s, 0, 100, TRANSCRIPT_SKIP)).unwrap()
        };
        let earlier = read();
        // Unfiltered: the line it would have left out is there.
        assert_eq!(earlier.frames.len(), 3);
        let filter = LogFilter {
            until: Some(100),
            skip: TRANSCRIPT_SKIP,
        };
        assert_eq!(logs.filters(), [Some(filter), None]);
        assert!(logs.log_filter_unsupported("local"));
        assert_eq!(read().frames.len(), 3);
        assert_eq!(logs.filters(), [Some(filter), None, None]);

        // The rest of an ended session, the same.
        let logs = Logs::default();
        *logs.output.lock().unwrap() = lines.concat().into_bytes();
        logs.old.store(true, Ordering::SeqCst);
        let mut got = Vec::new();
        let filter = TailMode::Transcript.filter();
        let r = futures::executor::block_on(read_rest(&logs, &s, 0, &filter, |b| {
            got.extend_from_slice(b);
            true
        }));
        assert!(r.unwrap());
        assert_eq!(got, lines.concat().into_bytes());
        assert_eq!(logs.filters(), [Some(filter), None]);

        // A failure that is not a usage error stays an error.
        let logs = Logs::default();
        *logs.output.lock().unwrap() = lines.concat().into_bytes();
        logs.failing.store(true, Ordering::SeqCst);
        assert!(
            futures::executor::block_on(read_earlier(&logs, &s, 0, 100, TRANSCRIPT_SKIP)).is_err()
        );
        assert!(!logs.log_filter_unsupported("local"));
    }

    /// A read that is worth it only filtered gives up when babysit rejects
    /// the filter (the host is remembered, nothing is read plain), and
    /// reads nothing once the host is known not to filter. Filtered, it
    /// reads what `read_earlier` does.
    #[test]
    fn a_filtered_only_read_gives_up_without_filters() {
        let lines = [typed("a"), typed("agent_end"), typed("b")];
        let s = SessionRef::new("local", "s");
        let read = |logs: &Logs| {
            futures::executor::block_on(read_earlier_filtered(logs, &s, 0, 100, TRANSCRIPT_SKIP))
                .unwrap()
        };
        let filter = LogFilter {
            until: Some(100),
            skip: TRANSCRIPT_SKIP,
        };

        let logs = Logs::default();
        *logs.output.lock().unwrap() = lines.concat().into_bytes();
        let earlier = read(&logs).expect("filtered");
        let plain =
            futures::executor::block_on(read_earlier(&logs, &s, 0, 100, TRANSCRIPT_SKIP)).unwrap();
        assert_eq!(earlier, plain);
        assert_eq!(earlier.frames.len(), 2);

        let logs = Logs::default();
        *logs.output.lock().unwrap() = lines.concat().into_bytes();
        logs.old.store(true, Ordering::SeqCst);
        assert_eq!(read(&logs), None);
        assert_eq!(logs.filters(), [Some(filter)], "no plain retry");
        assert!(logs.log_filter_unsupported("local"));
        assert_eq!(read(&logs), None);
        assert_eq!(logs.filters(), [Some(filter)], "nothing read");
    }

    /// A followed transcript asks for the filter and reads markers: their
    /// lines are counted, never shown, and a stream cut inside a marker
    /// resumes at the marker's line.
    #[test]
    fn a_followed_transcript_reads_markers() {
        let mut t = Tail::start(Logs::default());
        assert_eq!(t.logs.filters(), [Some(TailMode::Transcript.filter())]);
        let mut marker = crate::framing::skip_marker(1000);
        marker.push(b'\n');
        let mut first = b"first\n".to_vec();
        first.extend(&marker[..4]);
        t.output(0, &first);
        assert_eq!(t.frames(), ["first"]);
        assert!(t.seen.contains(&Update::Offset(6)), "{:?}", t.seen);
        t.output(0, &marker[4..]);
        assert!(t.seen.contains(&Update::Offset(1006)), "{:?}", t.seen);
        t.output(0, b"second\n");
        assert_eq!(t.frames(), ["first", "second"]);
        assert!(t.seen.contains(&Update::Offset(1013)));

        // Cut inside the next marker: the next stream starts a byte before
        // its line and reads it whole.
        t.output(0, &marker[..7]);
        t.cut(0);
        t.advance(RETRY_MAX);
        assert_eq!(t.opened(), 2);
        assert_eq!(t.logs.opened.lock().unwrap()[1].since, 1012);
        let mut again = b"\n".to_vec();
        again.extend(&marker);
        again.extend(b"third\n");
        t.output(1, &again);
        assert_eq!(t.frames(), ["first", "second", "third"]);
        assert!(t.seen.contains(&Update::Offset(2019)), "{:?}", t.seen);
    }

    /// A followed transcript on a babysit without filters follows again
    /// at once, plain, and its host is remembered.
    #[test]
    fn a_followed_transcript_without_filters_follows_plain() {
        let logs = Logs::default();
        logs.old.store(true, Ordering::SeqCst);
        let mut t = Tail::start(logs);
        assert_eq!(
            t.logs.filters(),
            [Some(TailMode::Transcript.filter()), None],
            "no pause"
        );
        t.output(1, b"first\n");
        assert_eq!(t.frames(), ["first"]);
        assert!(t.logs.log_filter_unsupported("local"));
        let reconnecting = |u: &Update| matches!(u, Update::State(ConnState::Reconnecting { .. }));
        assert_eq!(t.count(reconnecting), 0, "{:?}", t.seen);
    }
}

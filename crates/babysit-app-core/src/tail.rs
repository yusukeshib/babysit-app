//! Read-only views: the replay of sessions the app does not control, or no
//! longer controls.
//!
//! `pi_rpc` sessions (pi RPC children of other sessions, or pi behind a
//! wrapper) and deck sessions that no longer run show their transcript,
//! plain processes their log, all read with `babysit log --raw --since S` ([`crate::transport::Transport::log`]),
//! which has no way to write to the session. Reading starts near the end of
//! the output. A Log view reads from S = max(0, output_bytes -
//! [`LOG_STEP_BYTES`]), dropping the partial first line when S > 0. A
//! transcript first reads a window: about [`TRANSCRIPT_STEP_BYTES`] of the
//! lines it shows before the output's end ([`read_window`]: more of the
//! output when it leaves most lines out), then reads on from where its
//! last line ends. More is read on demand, when the view is scrolled to its
//! top, with [`fetch_earlier`] and [`fetch_earlier_log`]. Every later line
//! is applied as it comes. A deck session that runs starts its transcript
//! with the same window ([`crate::agent::run_attached`]).
//!
//! Nothing here knows an agent's format: what a transcript leaves out is
//! passed in (a [`LogFilter`]'s `skip`), and its lines go to the caller as
//! read.
//!
//! A transcript is read leaving out the records its reducer ignores
//! (the transcript format's: [`crate::agent::AgentId::transcript_skip`];
//! `babysit log --skip-json`, babysit 0.30.0), which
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

use crate::driver::{
    ConnState, EndSignal, Event, Link, NoCommand, Pause, Timing, ended, exited, pause, read_rest,
    rest_unread, status_with_retries,
};
use crate::framing::{Frame, Framer};
use crate::transport::{
    LogFilter, LogFlags, LogStream, SessionRef, SessionStatus, Transport, is_usage_error,
};
use crate::ui::data::const_str;
use crate::wake::Wake;

/// Bytes of a Log line kept (the rest is dropped; the Log view shows
/// [`MAX_LINE_CHARS`] characters anyway).
pub const MAX_LOG_LINE_BYTES: usize = 64 * 1024;

/// How much a process's Log view reads first, and then per step when the
/// user scrolls to the top ([`fetch_earlier_log`]).
pub const LOG_STEP_BYTES: u64 = 256 * 1024;

/// How much a read-only transcript reads first, and then per step when the
/// user scrolls to the top ([`fetch_earlier`]). A full 6 MB log takes
/// about 8 s over ts://; 256 KiB shows within a second.
pub const TRANSCRIPT_STEP_BYTES: u64 = 256 * 1024;

/// Where a read-only view starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TailStart {
    /// S = max(0, output_bytes - window): the first byte shown. The window
    /// is [`LOG_STEP_BYTES`] for a Log view and [`TRANSCRIPT_STEP_BYTES`]
    /// for a transcript.
    pub start: u64,
    /// The offset to read from: S - 1 when S > 0 (see [`TailReader`]),
    /// else 0.
    pub since: u64,
    /// Drop everything up to and including the first LF read.
    pub skip_first_line: bool,
}

/// The start of a read-only view of a session with `output_bytes` of
/// output, reading at most `window` bytes.
///
/// When S > 0 reading starts one byte early, at S - 1, and the first line
/// read is dropped: if byte S - 1 is a LF, that line is empty and the line
/// starting at S is kept whole; otherwise the line containing S is partial
/// and goes.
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
    /// [`Framer::with_max_line`]); the partial first line it drops may be
    /// a skip marker (`--skip-partial`, see
    /// [`Framer::with_max_line_first_marker`]).
    pub fn with_max_line(start: TailStart, max: usize) -> Self {
        Self::on(Framer::with_max_line_first_marker(start.since, max), start)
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

    /// The bytes read of the line being read (no LF yet): 0 while the
    /// partial first line is dropped, or when it may be a skip marker
    /// (see [`Self::offset`]).
    pub fn unfinished(&self) -> u64 {
        if self.skip {
            0
        } else {
            self.offset() - self.committed()
        }
    }

    /// Nothing was read yet of the partial first line it drops: a stream
    /// opened at [`Self::offset`] may send it as one skip marker
    /// (`babysit log --skip-partial`, [`LogFilter::skip_partial`]).
    pub fn is_fresh(&self) -> bool {
        self.skip
            && self.framer.committed() == self.framer.offset()
            && self.framer.pending().is_empty()
    }

    /// Feeds bytes; returns the complete lines to show: not the partial
    /// first line (which can be a skip marker), nor skip markers.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Frame> {
        let mut frames = self.push_all(chunk);
        frames.retain(|f| !f.marker);
        frames
    }

    /// [`Self::push`], with the skip markers of the lines left out (not
    /// that of the partial first line).
    pub fn push_all(&mut self, chunk: &[u8]) -> Vec<Frame> {
        let mut frames = self.framer.push(chunk);
        if self.skip && !frames.is_empty() {
            frames.remove(0);
            self.skip = false;
        }
        if self.first_line.is_none() {
            self.first_line = frames.first().map(|f| f.start);
        }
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

/// The Log view's lines, each at most [`MAX_LINE_CHARS`] characters, keyed
/// by where they start in the output (their keys stay when earlier output is
/// put in front). At most [`LOG_MAX_BYTES`] are kept, each line counted
/// with its text and [`LOG_LINE_OVERHEAD`] (so a log of many short lines
/// is bounded in memory as well as one of long ones): new lines at
/// the end push the first ones out ([`Self::push`]), and of earlier output
/// put in front only the newest lines that fit ([`Self::prepend`]), so the
/// end the view follows is never what goes. Once lines were left out for
/// the bound, at either end, the buffer keeps all it can
/// ([`Self::kept_all`]) and loads no more earlier output, even when later
/// lines push some out again: loading it would push out lines again, and
/// the view at its top would load forever.
#[derive(Debug, Clone)]
pub struct LogBuffer {
    /// The lines and where each starts.
    lines: VecDeque<(u64, String)>,
    /// Unique per buffer made in the process (see [`Self::revision`]).
    id: u64,
    /// Changes with the lines.
    rev: u64,
    /// What the lines kept cost: their text and [`LOG_LINE_OVERHEAD`]
    /// each ([`Self::cost`]).
    bytes: usize,
    max_bytes: usize,
    /// Lines were left out to keep within the bound (see
    /// [`Self::kept_all`]).
    kept_all: bool,
}

/// The most a Log view keeps (bytes of text and [`LOG_LINE_OVERHEAD`] per
/// line; about 50,000 lines of a typical log): enough to scroll back
/// through a long build, bounded for a process that prints for days.
pub const LOG_MAX_BYTES: usize = 8 * 1024 * 1024;
/// What a Log line costs besides its text, as [`LogBuffer`] counts it
/// toward its bound: its entry (where it starts, and its string's pointer,
/// length and capacity, 32 bytes) and about what its allocation takes
/// beyond the text. A log of empty lines would otherwise be kept by the
/// million.
pub const LOG_LINE_OVERHEAD: usize = 48;
/// Longer lines are cut (with `…`).
pub const MAX_LINE_CHARS: usize = 2000;

impl Default for LogBuffer {
    fn default() -> Self {
        Self::new(LOG_MAX_BYTES)
    }
}

impl LogBuffer {
    /// A buffer keeping at most `max_bytes` (text and
    /// [`LOG_LINE_OVERHEAD`] per line), and at least one line.
    pub fn new(max_bytes: usize) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        Self {
            lines: VecDeque::new(),
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            rev: 0,
            bytes: 0,
            max_bytes,
            kept_all: false,
        }
    }

    /// Changes whenever the lines do; differs between buffers (a buffer
    /// and its clones aside).
    pub fn revision(&self) -> (u64, u64) {
        (self.id, self.rev)
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// It keeps all it can: lines were left out to keep within its bound
    /// ([`LOG_MAX_BYTES`]), and earlier output is not put in front any
    /// more. Stays so.
    pub fn kept_all(&self) -> bool {
        self.kept_all
    }

    /// Where the first line kept starts in the output.
    pub fn first_start(&self) -> Option<u64> {
        self.lines.front().map(|(start, _)| *start)
    }

    /// `text` cut to [`MAX_LINE_CHARS`] characters.
    fn cut(text: String) -> String {
        if text.chars().count() > MAX_LINE_CHARS {
            let mut t: String = text.chars().take(MAX_LINE_CHARS).collect();
            t.push('…');
            t
        } else {
            text
        }
    }

    /// What a line with `text` costs toward the bound.
    fn cost(text: &str) -> usize {
        text.len() + LOG_LINE_OVERHEAD
    }

    /// Adds the line starting at `start` at the end. Returns how many lines
    /// went from the front to keep within the bound.
    pub fn push(&mut self, text: String, start: u64) -> usize {
        let text = Self::cut(text);
        self.bytes += Self::cost(&text);
        self.lines.push_back((start, text));
        self.rev += 1;
        let mut dropped = 0;
        while self.bytes > self.max_bytes && self.lines.len() > 1 {
            let (_, t) = self.lines.pop_front().expect("more than one line");
            self.bytes -= Self::cost(&t);
            dropped += 1;
        }
        if dropped > 0 {
            self.kept_all = true;
        }
        dropped
    }

    /// Puts `lines` (the output before the first line, each with where it
    /// starts) in front: the newest of them that fit within the bound
    /// (nothing once it [`Self::kept_all`]). When not all fit, it keeps all
    /// it can from now on. Returns how many were put in front.
    pub fn prepend(&mut self, lines: Vec<(u64, String)>) -> usize {
        if self.kept_all {
            return 0;
        }
        let mut added = 0;
        for (start, text) in lines.into_iter().rev() {
            let text = Self::cut(text);
            if self.bytes + Self::cost(&text) > self.max_bytes {
                self.kept_all = true;
                break;
            }
            self.bytes += Self::cost(&text);
            self.lines.push_front((start, text));
            added += 1;
        }
        self.rev += 1;
        added
    }

    /// `$.log` as JSON (see [`Self::data`]).
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self.data(true, None, 0)).expect("the log serializes")
    }

    /// `$.log`, with its `lines` only when `with_lines` (else none, the
    /// counts stay), after an earlier row when `earlier` says the log does
    /// not start at the output's start (whether that output is loading),
    /// and how far the lines moved by loading it (`prepended`).
    pub fn data(&self, with_lines: bool, earlier: Option<bool>, prepended: i64) -> LogData<'_> {
        let lines = if with_lines {
            let earlier = earlier.map(|loading| {
                let kept_all = self.kept_all && !loading;
                LogRow::Earlier(LogEarlierRow {
                    key: LogEarlierKind,
                    kind: LogEarlierKind,
                    loading,
                    more: !loading && !kept_all,
                    kept_all,
                })
            });
            earlier
                .into_iter()
                .chain(self.lines.iter().map(|(key, text)| {
                    LogRow::Line(LogLineData {
                        key: *key,
                        kind: LogLineKind,
                        text,
                    })
                }))
                .collect()
        } else {
            Vec::new()
        };
        LogData {
            lines,
            count: self.lines.len(),
            prepended,
        }
    }
}

const_str!(LogLineKind = "log_line");
const_str!(LogEarlierKind = "log_earlier");

/// `$.log`: the open process session's Log view.
#[derive(Debug, Serialize, JsonSchema)]
pub struct LogData<'a> {
    /// The lines kept, escapes stripped; first a `log_earlier` row when they
    /// do not start at the beginning of the output (loaded on scrolling
    /// up). Keys stay the same when earlier output is loaded.
    lines: Vec<LogRow<'a>>,
    /// Lines kept.
    count: usize,
    /// How far the lines moved down in `lines` since the view opened, by
    /// loading earlier output (negative when lines went from the front):
    /// clients keep their scroll position with it.
    prepended: i64,
}

impl LogData<'static> {
    /// No log (no process is open).
    pub fn empty() -> Self {
        Self {
            lines: Vec::new(),
            count: 0,
            prepended: 0,
        }
    }
}

/// A row of `$.log.lines`.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum LogRow<'a> {
    Earlier(LogEarlierRow),
    Line(LogLineData<'a>),
}

/// Output not loaded before the Log view's lines (the first row; loaded
/// when scrolled to).
#[derive(Debug, Serialize, JsonSchema)]
pub struct LogEarlierRow {
    /// Always `log_earlier`.
    key: LogEarlierKind,
    kind: LogEarlierKind,
    /// The earlier output is being read.
    loading: bool,
    /// It loads on scrolling up (not loading, and not `kept_all`).
    more: bool,
    /// The view keeps all it can ([`LOG_MAX_BYTES`]): scrolling up loads
    /// nothing more (not while loading).
    kept_all: bool,
}

/// A line of a process's output, keyed by where it starts in the output.
#[derive(Debug, Serialize, JsonSchema)]
pub struct LogLineData<'a> {
    key: u64,
    kind: LogLineKind,
    text: &'a str,
}

/// A `babysit log` opened by [`open_log`].
pub(crate) struct OpenedLog {
    pub stream: LogStream,
    /// The flags it was opened with (what of the asked filter the host's
    /// babysit takes): babysit may reject them ([`finish_log`]).
    filter: LogFilter,
}

impl OpenedLog {
    /// `filter` at the level below the one this log was opened with
    /// ([`LogFlags::below`]): what to open again with after [`finish_log`]
    /// says babysit rejected the flags. Lowered here too, not only in
    /// [`Transport::set_log_flags`], so a transport that does not remember
    /// levels (the default) still steps down, at most twice, to a plain
    /// `babysit log`, instead of being rejected again and again.
    pub(crate) fn fewer(&self, filter: &LogFilter) -> LogFilter {
        filter.within(LogFlags::below(&self.filter))
    }
}

/// Opens `babysit log --raw` of `session` from `since` (following with
/// `follow`) with what of `filter` the session's host takes
/// ([`Transport::log_flags`], [`LogFilter::within`]), plain when that is
/// nothing. Read it with a reader that knows skip markers
/// ([`TailReader::with_markers`]) and end it with [`finish_log`].
pub(crate) fn open_log<T: Transport>(
    transport: &T,
    session: &SessionRef,
    since: u64,
    follow: bool,
    filter: &LogFilter,
) -> Result<OpenedLog> {
    let filter = filter.within(transport.log_flags(&session.host));
    let stream = if filter.is_empty() {
        transport.log(session, since, follow)
    } else {
        transport.log_with(session, since, follow, &filter)
    }
    .context("babysit log failed")?;
    Ok(OpenedLog { stream, filter })
}

/// The reader of a stream from [`open_log`] ended (after `delivered` bytes
/// or none): waits for its end ([`crate::transport::StreamGuard::finish`]).
/// `Ok(true)` when it ended cleanly. `Ok(false)` when babysit rejected the
/// flags (a usage error before any output: `--skip-partial` before 0.31.0,
/// `--until`/`--skip-json` before 0.30.0): the host is remembered at the
/// level below ([`LogFlags::below`], [`Transport::set_log_flags`]) and the
/// caller opens the same again with [`open_log`] and [`OpenedLog::fewer`]
/// of its filter, which gives fewer flags (at most twice, down to a plain
/// `babysit log`). Any other failure
/// is an error: what was read may be incomplete.
pub(crate) async fn finish_log<T: Transport>(
    transport: &T,
    session: &SessionRef,
    log: &mut OpenedLog,
    delivered: bool,
) -> Result<bool> {
    match log.stream.guard.finish().await {
        Ok(()) => Ok(true),
        Err(e) if !log.filter.is_empty() && !delivered && is_usage_error(&e) => {
            let flags = LogFlags::below(&log.filter);
            eprintln!(
                "babysit-app: {} rejects babysit log flags, reading with {flags:?}: {e:#}",
                session.host
            );
            transport.set_log_flags(&session.host, flags);
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// The lines of a session's output before `until` that a transcript
/// shows, about `step` bytes of them ([`read_window`]): every complete
/// line that starts at or after the first line boundary at where reading
/// started and starts before `until`, but the lines `skip` matches
/// ([`LogFilter::skip`], when the host's babysit can: a transcript's
/// format says which, e.g. [`crate::agent::AgentId::transcript_skip`]).
///
/// A read-only view whose lines start at `until` dropped exactly the
/// lines starting before `until`, so these frames are what it lacks.
/// Reads without `--follow`, so it ends at the current end of the output
/// even when no line starts after `until` yet. Never writes to the
/// session. Returns the frames and where reading started.
pub async fn fetch_earlier<T: Transport>(
    transport: &T,
    session: &SessionRef,
    until: u64,
    step: u64,
    skip: &'static [&'static str],
) -> Result<(Vec<Frame>, u64)> {
    let earlier = read_window(transport, session, until, step, skip).await?;
    Ok((earlier.frames, earlier.from))
}

/// What [`read_earlier`] read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Earlier {
    /// Where reading started (see [`read_window`]).
    pub from: u64,
    /// The lines, without those `skip` left out.
    pub frames: Vec<Frame>,
    /// The lengths of the lines `skip` left out (their skip markers), in
    /// order; empty where babysit leaves out nothing.
    pub skipped: Vec<u64>,
    /// The bytes of output it covered (those of the lines left out too).
    pub read: u64,
    /// Where the first line starting at or after `from`, and before
    /// `until`, starts: the first frame's start, or a line's left out
    /// before it.
    pub first_line: Option<u64>,
    /// It was read with `skip` given to babysit (`--skip-json`): babysit
    /// left out the lines it matches. False for a plain read (no `skip`,
    /// or a host whose babysit does not take it).
    pub filtered: bool,
    /// Where the last line it read that starts before `until` ends (a line
    /// left out too): the next line starts there. `from` when there was
    /// none.
    pub end: u64,
    /// The end of the first line it read when that is a skip marker (not
    /// the partial first line it drops): with `--last-kept`, where the
    /// lines babysit sends start when it read from the output's start.
    head_marker_end: Option<u64>,
    /// The bytes of the unfinished last line it read (no LF yet, so not a
    /// frame): babysit's `--last-kept` counts them among the lines kept.
    unfinished: u64,
}

impl Earlier {
    /// The bytes of output of the lines it returns (not those left out),
    /// as babysit's `--last-kept` counts them: each line whole, its LF and
    /// the CR before it included (a frame's bytes have neither; a pi
    /// session's output, written to a PTY, ends every line with CR LF).
    pub(crate) fn kept(&self) -> u64 {
        self.frames.iter().map(|f| f.end - f.start).sum()
    }

    /// A `--last-kept` read of `step` bytes: when its lines hold them,
    /// babysit sent everything before the line start `S` it found as one
    /// marker, and the window starts at `S` (what is before it is earlier
    /// output, loaded as such). That marker is the partial first line the
    /// reader drops (`S` is the first line after it), or, read from the
    /// output's start, the first line read. With fewer lines, `S` is where
    /// reading started.
    ///
    /// The lines are counted as babysit counts them, the unfinished last
    /// line included (babysit sends it without its LF while the session
    /// writes it): counted short, a window read from the output's start
    /// would start at 0 although its marker stands for the output before
    /// `S`, and earlier output could never be loaded. So is each line's
    /// CR before its LF (see [`Self::kept`]).
    fn started_at_last_kept(mut self, step: u64) -> Earlier {
        if self.kept() + self.unfinished < step {
            return self;
        }
        let start = if self.from > 0 {
            self.first_line
        } else {
            self.head_marker_end
        };
        if let Some(start) = start {
            self.from = start;
            self.first_line = Some(start);
        }
        self
    }

    /// This read (of the output up to `later`'s first line) followed by
    /// `later`, which has a line: one read from this one's `from`.
    fn then(mut self, later: Earlier) -> Earlier {
        self.frames.extend(later.frames);
        self.skipped.extend(later.skipped);
        Earlier {
            read: self.read + later.read,
            first_line: self.first_line.or(later.first_line),
            end: later.end,
            unfinished: later.unfinished,
            ..self
        }
    }
}

/// The most of the output one [`read_window`] covers while it reads
/// earlier for lines to show (the lines left out included): it bounds
/// what reading the skip markers of a long run of left-out lines costs.
pub const MAX_WINDOW_SPAN: u64 = 64 * 1024 * 1024;

/// The lines a transcript shows that start before `until`, about `step`
/// bytes of them: a window ([`crate::agent::run_attached`], [`drive_tail`]) or one
/// step of loading earlier output ([`fetch_earlier`]).
///
/// It reads the last `step` bytes before `until` ([`read_earlier`]), then
/// earlier output, the range from `until` twice as long each time (only
/// the part not read yet is read, up to the first line read so far):
/// - while no line starts in what it read (one left out counts), as for
///   a plain read: a window inside one long line would otherwise read
///   nothing to show;
/// - when babysit leaves lines out (a read with `skip`, see
///   [`Earlier::filtered`]), until the lines it returns
///   ([`Earlier::kept`]) hold `step` bytes, or the range covers
///   [`MAX_WINDOW_SPAN`]: output whose end is mostly lines left out (pi's
///   multi-megabyte `get_messages` responses) would otherwise show almost
///   nothing, and fill a screen only after dozens of steps. The partial
///   line a read drops does not count: it may be one of those.
///
/// It stops at the output's start. What it returns is one read from its
/// `from`: the lines in order, each once.
///
/// A host whose babysit takes `--last-kept` (0.34.0, [`LogFlags::LastKept`])
/// is asked for the same in one read instead: the span before `until`, of
/// which babysit sends only the lines from the latest line start from
/// which the lines kept hold `step`, everything before it as one marker
/// (see [`Earlier::started_at_last_kept`]). One that rejects it is read in the
/// steps above (and remembered so).
pub(crate) async fn read_window<T: Transport>(
    transport: &T,
    session: &SessionRef,
    until: u64,
    step: u64,
    skip: &'static [&'static str],
) -> Result<Earlier> {
    read_window_within(transport, session, until, step, MAX_WINDOW_SPAN, skip).await
}

/// [`read_window`], covering at most `max_span` of the output while it
/// reads earlier for lines to show.
async fn read_window_within<T: Transport>(
    transport: &T,
    session: &SessionRef,
    until: u64,
    step: u64,
    max_span: u64,
    skip: &'static [&'static str],
) -> Result<Earlier> {
    // babysit 0.34.0 finds where the lines shown hold `step` itself: one
    // read of the end of the span, the rest before it one marker.
    if transport.log_flags(&session.host) >= LogFlags::LastKept {
        let from = until.saturating_sub(max_span);
        let read = read_earlier_with(
            transport,
            session,
            from,
            until,
            skip,
            Some(step),
            TailReader::with_markers,
        )
        .await?;
        if let Some(w) = read {
            return Ok(w.started_at_last_kept(step));
        }
        // Rejected (an older babysit): in growing steps.
    }
    let mut from = until.saturating_sub(step);
    let mut window: Option<Earlier> = None;
    loop {
        // Up to the first line read so far (it ends where that one
        // starts), or everything again while no line started.
        let later = window.filter(|w| w.first_line.is_some());
        let to = later.as_ref().and_then(|w| w.first_line).unwrap_or(until);
        let earlier = read_earlier(transport, session, from, to, skip).await?;
        let w = match later {
            Some(later) => earlier.then(later),
            None => earlier,
        };
        let filtered = w.filtered;
        let enough = if filtered {
            w.kept() >= step || until - from >= max_span
        } else {
            w.first_line.is_some()
        };
        if enough || from == 0 {
            return Ok(w);
        }
        let span = (until - from).max(1);
        from = until.saturating_sub(span.saturating_mul(2));
        if filtered {
            from = from.max(until.saturating_sub(max_span));
        }
        window = Some(w);
    }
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
/// megabytes: reading it whole would cost a transfer the answer does not
/// need.
pub(crate) async fn read_earlier<T: Transport>(
    transport: &T,
    session: &SessionRef,
    from: u64,
    until: u64,
    skip: &'static [&'static str],
) -> Result<Earlier> {
    let read = read_earlier_with(
        transport,
        session,
        from,
        until,
        skip,
        None,
        TailReader::with_markers,
    );
    Ok(read.await?.expect("read without --last-kept"))
}

/// The lines of a process's output before `until`, reading from about
/// `from`, as [`fetch_earlier`] reads a transcript's but leaving out
/// nothing and keeping at most [`MAX_LOG_LINE_BYTES`] of a line: what a Log
/// view that starts at `until` lacks.
pub async fn fetch_earlier_log<T: Transport>(
    transport: &T,
    session: &SessionRef,
    from: u64,
    until: u64,
) -> Result<Vec<Frame>> {
    let reader = |start| TailReader::with_max_line(start, MAX_LOG_LINE_BYTES);
    let read = read_earlier_with(transport, session, from, until, &[], None, reader);
    Ok(read.await?.expect("read without --last-kept").frames)
}

/// Where reading from `from` starts: one byte early, dropping the partial
/// first line (see [`tail_start_within`]).
fn start_at(from: u64) -> TailStart {
    TailStart {
        start: from,
        since: from.saturating_sub(1),
        skip_first_line: from > 0,
    }
}

/// [`read_earlier`] with the reader `reader` makes from where reading
/// starts, and `--last-kept` when `last_kept` says so (see
/// [`LogFilter::last_kept`]). `None` when a `--last-kept` read cannot be
/// made: the host's babysit is known not to take it, or rejected it
/// (nothing was read then): the caller reads otherwise.
async fn read_earlier_with<T: Transport>(
    transport: &T,
    session: &SessionRef,
    from: u64,
    until: u64,
    skip: &'static [&'static str],
    last_kept: Option<u64>,
    reader: fn(TailStart) -> TailReader,
) -> Result<Option<Earlier>> {
    let start = start_at(from);
    let mut reader = reader(start);
    // The partial first line is dropped: babysit 0.31.0 sends it as one
    // marker (a re-open after a rejection starts fresh again).
    let mut filter = LogFilter {
        until: Some(until),
        skip,
        skip_partial: reader.is_fresh(),
        last_kept,
    };
    let taken = |f: &LogFilter| f.within(transport.log_flags(&session.host));
    if last_kept.is_some() && taken(&filter).last_kept.is_none() {
        return Ok(None);
    }
    let mut log = open_log(transport, session, reader.offset(), false, &filter)?;
    let mut delivered = false;
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Earlier {
        from,
        end: from,
        ..Earlier::default()
    };
    let done = |mut out: Earlier, reader: &TailReader, log: &OpenedLog| {
        out.filtered = !log.filter.skip.is_empty();
        out.read = reader.offset() - start.since;
        out.first_line = reader.first_line().filter(|&s| s < until);
        out.unfinished = reader.unfinished();
        out
    };
    loop {
        let next_line = if reader.is_skipping() {
            reader.offset()
        } else {
            reader.committed()
        };
        if next_line >= until {
            return Ok(Some(done(out, &reader, &log)));
        }
        match log.stream.reader.read(&mut buf).await {
            Ok(0) => {
                if finish_log(transport, session, &mut log, delivered)
                    .await
                    .context("reading earlier output")?
                {
                    return Ok(Some(done(out, &reader, &log)));
                }
                // Rejected before any output: the same with fewer flags
                // (a `--last-kept` read is the caller's to make otherwise:
                // without it, it would read the whole range).
                filter = log.fewer(&filter);
                if last_kept.is_some() && filter.last_kept.is_none() {
                    return Ok(None);
                }
                log = open_log(transport, session, reader.offset(), false, &filter)?;
            }
            Err(e) => return Err(e).context("reading earlier output"),
            Ok(n) => {
                delivered = true;
                for frame in reader.push_all(&buf[..n]) {
                    if frame.start >= until {
                        return Ok(Some(done(out, &reader, &log)));
                    }
                    if out.end == from && frame.marker {
                        out.head_marker_end = Some(frame.end);
                    }
                    out.end = frame.end;
                    if frame.marker {
                        out.skipped.push(frame.end - frame.start);
                    } else {
                        out.frames.push(frame);
                    }
                }
            }
        }
    }
}

/// What a read-only view turns lines into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailMode {
    /// Records of the transcript's format, as read ([`Event::Line`]),
    /// leaving out the lines `skip` matches ([`LogFilter::skip`]): those
    /// the format's reducer ignores, chosen by the caller (e.g.
    /// [`crate::agent::AgentId::transcript_skip`]).
    Transcript { skip: &'static [&'static str] },
    /// Plain text without escapes ([`Event::LogLine`]).
    Log,
}

impl TailMode {
    /// What the view's `babysit log` leaves out: a transcript what its
    /// format says, a Log view nothing. `fresh`: the read starts with the
    /// partial line the reader drops ([`TailReader::is_fresh`]).
    fn filter(self, fresh: bool) -> LogFilter {
        let skip = match self {
            TailMode::Transcript { skip } => skip,
            TailMode::Log => &[],
        };
        LogFilter {
            until: None,
            skip,
            skip_partial: fresh,
            last_kept: None,
        }
    }

    /// The reader of the view's output from `start`.
    fn reader(self, start: TailStart) -> TailReader {
        match self {
            TailMode::Transcript { .. } => TailReader::with_markers(start),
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
/// [`Event::Tail`] once reading starts, then lines, offsets and connection
/// states, as the attached driver ([`crate::agent::run_attached`]) does. A transcript starts
/// with its window ([`read_window`]: [`Event::Tail`] says where it starts,
/// its lines follow), and reading goes on from where its last line ends,
/// so no line is lost or sent twice at the join. When the session ends
/// while it is followed (`end` fires, or `status` says so after the stream
/// ended), the rest of the output is read and the session reported as
/// exited with that status. Never writes to the session. `wake` ends the
/// pauses before trying again after a failure (see [`crate::wake`]).
///
/// `resume`: a transcript shown already ends with the line that ends at
/// this offset: reading starts there, without a window, when the output
/// is at most [`RESUME_MAX_BYTES`] longer (its [`Event::Tail`] then starts
/// there), else as without it. (A Log view never resumes.)
pub async fn run_tail<T: Transport, U: From<Event>>(
    transport: &T,
    session: SessionRef,
    mode: TailMode,
    resume: Option<u64>,
    end: EndSignal,
    updates: UnboundedSender<U>,
    wake: Wake,
) -> Result<()> {
    let timing = Timing::real(wake);
    let send = |e: Event| updates.unbounded_send(U::from(e)).is_ok();
    let result = drive_tail(transport, session, mode, resume, end, &send, &timing).await;
    if let Err(e) = &result {
        send(Event::State(ConnState::Error(format!("{e:#}"))));
    }
    result
}

/// Turns bytes into events; false when the view went away.
fn push(
    reader: &mut TailReader,
    mode: TailMode,
    bytes: &[u8],
    send: &impl Fn(Event) -> bool,
) -> bool {
    for frame in reader.push(bytes) {
        send(match mode {
            TailMode::Transcript { .. } => Event::Line {
                bytes: frame.bytes,
                start: frame.start,
                end: frame.end,
            },
            TailMode::Log => Event::LogLine {
                text: strip_ansi(&frame.bytes),
                start: frame.start,
            },
        });
    }
    send(Event::Offset(reader.offset()))
}

/// The session ended with status `s`: reads the rest of its output
/// ([`read_rest`]), then reports the end with the offset read.
async fn end_tail<T: Transport>(
    transport: &T,
    session: &SessionRef,
    s: SessionStatus,
    reader: &mut TailReader,
    mode: TailMode,
    send: &impl Fn(Event) -> bool,
) -> Result<()> {
    reader.resync();
    let filter = mode.filter(reader.is_fresh());
    match read_rest(transport, session, reader.offset(), &filter, |b| {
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
    send: &impl Fn(Event) -> bool,
    timing: &Timing,
) -> Result<()> {
    send(Event::State(ConnState::Connecting));
    // Known to have ended (its list row): never follow it.
    let known_end = end.try_recv().ok().flatten();
    let status = status_with_retries(
        transport,
        &session,
        &|e| {
            send(e);
        },
        timing,
    )
    .await;
    // Or told while `status` was asked again (which can take long).
    let known_end = known_end.or_else(|| end.try_recv().ok().flatten());
    let resume = resume.filter(|at| {
        matches!(mode, TailMode::Transcript { .. })
            && status.output_bytes >= *at
            && status.output_bytes - at <= RESUME_MAX_BYTES
    });
    // A transcript's window: about TRANSCRIPT_STEP_BYTES of the lines it
    // shows before the output's end (`read_window`), and reading goes on
    // after its last line. A Log view reads from LOG_STEP_BYTES before
    // the end.
    let (start, window) = match (mode, resume) {
        // Reading goes on after the transcript shown.
        (TailMode::Transcript { .. }, Some(at)) => (start_at(at), None),
        (TailMode::Transcript { .. }, None) if status.output_bytes == 0 => (start_at(0), None),
        (TailMode::Transcript { skip }, None) => {
            let o = status.output_bytes;
            match read_window(transport, &session, o, TRANSCRIPT_STEP_BYTES, skip).await {
                Ok(w) => (start_at(w.end), Some(w)),
                Err(e) => {
                    // Read from the last step's start, as without one.
                    eprintln!("babysit-app: reading the window of {session:?}: {e:#}");
                    (tail_start_within(o, TRANSCRIPT_STEP_BYTES), None)
                }
            }
        }
        (TailMode::Log, _) => (tail_start_within(status.output_bytes, LOG_STEP_BYTES), None),
    };
    let mut reader = mode.reader(start);
    let mut buf = vec![0u8; 64 * 1024];
    // The view starts with its window's lines, then those read after it.
    let shown = |window: Option<Earlier>| {
        let tail = Event::Tail {
            start: window.as_ref().map_or(start.start, |w| w.from),
            output_bytes: status.output_bytes,
        };
        if !send(tail) {
            return false;
        }
        let Some(w) = window else { return true };
        for f in w.frames {
            if !send(Event::Line {
                bytes: f.bytes,
                start: f.start,
                end: f.end,
            }) {
                return false;
            }
        }
        send(Event::Offset(w.end))
    };
    if let Some(s) = known_end.or_else(|| (!status.is_running()).then(|| status.clone())) {
        // Not running: read what there is, without following. A log that
        // failed part way is an error, not the whole output.
        let filter = mode.filter(reader.is_fresh());
        if shown(window)
            && read_rest(transport, &session, reader.offset(), &filter, |b| {
                push(&mut reader, mode, b, send)
            })
            .await?
        {
            send(exited(s, reader.offset()));
        }
        return Ok(());
    }
    let end = ended(end).fuse();
    pin_mut!(end);
    let mut first = Some(window);
    let mut link = Link::new(false);
    // The flags the host's babysit takes, lowered when it rejects some
    // (see `OpenedLog::fewer`).
    let mut flags = LogFlags::NEWEST;
    loop {
        // A later stream starts one byte early and drops that byte: one
        // that works delivers at least it, so it proves itself even when
        // the session prints nothing new. It resumes where the reader
        // counted to, so not inside a skip marker.
        reader.resync();
        let early = u64::from(first.is_none() && reader.offset() > 0);
        // Only a stream that starts with the partial line the reader drops
        // may have it sent as a marker; never one that resumes inside a
        // line, or one byte early.
        let filter = mode.filter(early == 0 && reader.is_fresh()).within(flags);
        let mut log = open_log(transport, &session, reader.offset() - early, true, &filter)?;
        let mut skip = early as usize;
        let mut delivered = false;
        // The first stream counts as working at once: `status` just
        // answered.
        let mut proven = false;
        if let Some(window) = first.take() {
            if !shown(window) {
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
                            send(Event::State(ConnState::Live));
                        }
                    }
                    let dropped = skip.min(n);
                    skip -= dropped;
                    if !push(&mut reader, mode, &buf[dropped..n], send) {
                        return Ok(()); // the view went away
                    }
                }
                Either::Right(s) => break Some(s),
            }
        };
        if ended.is_none() {
            match finish_log(transport, &session, &mut log, delivered).await {
                Ok(true) => {}
                // Rejected before any output: follow again at once, with
                // fewer flags.
                Ok(false) => {
                    flags = flags.min(LogFlags::below(&log.filter));
                    continue;
                }
                Err(e) => eprintln!("babysit-app: following {session:?}: {e:#}"),
            }
        }
        drop(log);
        if let Some(s) = ended {
            return end_tail(transport, &session, s, &mut reader, mode, send).await;
        }
        let status = transport.status(&session).await;
        if let Ok(s) = &status
            && !s.is_running()
        {
            return end_tail(transport, &session, s.clone(), &mut reader, mode, send).await;
        }
        let progressed = reader.offset() > before;
        let wait = link.lost(reader.offset(), progressed, status.as_ref().err(), |e| {
            send(e);
        });
        match pause::<NoCommand>(wait, timing, None, &mut end).await {
            Pause::Elapsed => {}
            Pause::Closed => return Ok(()),
            Pause::Ended(s) => {
                return end_tail(transport, &session, s, &mut reader, mode, send).await;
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
    /// is a marker line; the first partial line passes as it is (is one
    /// marker with `--skip-partial`); `--until`
    /// stops after the line that holds byte `until - 1`; `--last-kept`
    /// (babysit 0.34.0) sends only the end of the range from the latest
    /// line start from which the lines kept hold its bytes, the bytes
    /// before it as one marker. An unfinished last line counts among the
    /// lines kept when its head says no rule can match it (see
    /// [`unfinished_kept`]), as babysit's does.
    pub(crate) fn filtered_log(output: &[u8], since: usize, filter: &LogFilter) -> Vec<u8> {
        if let (Some(bytes), Some(until)) = (filter.last_kept, filter.until) {
            let rest = LogFilter {
                last_kept: None,
                skip_partial: true,
                ..*filter
            };
            let until = (until as usize).min(output.len());
            let is_start = |i: usize| i == 0 || output[i - 1] == b'\n';
            // The kept bytes of the lines from each line start, scanning
            // backwards from `until`.
            let starts: Vec<usize> = (since..until).filter(|&i| is_start(i)).collect();
            let mut kept = 0u64;
            let mut found = starts.first().copied();
            for &start in starts.iter().rev() {
                let lf = output[start..].iter().position(|&b| b == b'\n');
                let end = lf.map_or(output.len(), |i| start + i + 1);
                let line = &output[start..end];
                let counts = match lf {
                    Some(_) => !skipped(&line[..line.len() - 1], filter.skip),
                    None => unfinished_kept(line, filter.skip),
                };
                if counts {
                    kept += line.len() as u64;
                }
                if kept >= bytes {
                    found = Some(start);
                    break;
                }
            }
            return match found {
                Some(s) if s > since => {
                    let mut out = skip_marker((s - since) as u64);
                    out.push(b'\n');
                    out.extend(filtered_log(output, s, &rest));
                    out
                }
                _ => filtered_log(output, since, &rest),
            };
        }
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
            let partial = !known && filter.skip_partial && lf.is_some();
            if partial || known && lf.is_some() && skipped(&line[..line.len() - 1], filter.skip) {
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

    /// Whether babysit 0.34.0's `--last-kept` counts `line`, an unfinished
    /// last line, among the lines kept: when its head decides that no rule
    /// matches it. Emulated for the lines of these tests: a line that
    /// starts `{"type":"T"` counts when no rule names `type=T`.
    pub(crate) fn unfinished_kept(line: &[u8], rules: &[&str]) -> bool {
        let Some(rest) = line.strip_prefix(b"{\"type\":\"") else {
            return false;
        };
        let Some(end) = rest.iter().position(|&b| b == b'"') else {
            return false;
        };
        let ty = String::from_utf8_lossy(&rest[..end]);
        !rules.iter().any(|rule| {
            rule.split(',')
                .any(|kv| kv.split_once('=') == Some(("type", ty.as_ref())))
        })
    }

    /// Whether a skip rule (`K=V[,K=V...]`) matches `line`'s string
    /// members; a dotted `K` is a path into nested objects (babysit
    /// 0.34.0).
    pub(crate) fn skipped(line: &[u8], rules: &[&str]) -> bool {
        let Ok(v @ Value::Object(_)) = serde_json::from_slice::<Value>(line) else {
            return false;
        };
        rules.iter().any(|rule| {
            rule.split(',').all(|kv| {
                let (k, want) = kv.split_once('=').expect("K=V");
                let found = k.split('.').try_fold(&v, |v, key| v.get(key));
                found.and_then(Value::as_str) == Some(want)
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
    use crate::pi::TRANSCRIPT_SKIP;
    use crate::pi::reducer::apply;
    use crate::pi::rpc::Line;
    use crate::transcript::Transcript;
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
            tail_start_within(1000, LOG_STEP_BYTES),
            TailStart {
                start: 0,
                since: 0,
                skip_first_line: false
            }
        );
        assert_eq!(tail_start_within(LOG_STEP_BYTES, LOG_STEP_BYTES).start, 0);
        let t = tail_start_within(20 * 1024 * 1024, LOG_STEP_BYTES);
        assert_eq!(t.start, 20 * 1024 * 1024 - LOG_STEP_BYTES);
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
        let mut r = TailReader::new(tail_start_within(stream.len() as u64, LOG_STEP_BYTES));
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

    /// New lines push the first ones out past the bound; earlier lines go
    /// in front only while it is not reached, so the end is never what
    /// goes. Lines are keyed by where they start, and cut to
    /// [`MAX_LINE_CHARS`].
    #[test]
    fn log_buffer_keeps_its_end_within_its_bound() {
        // Three lines of two characters.
        let mut b = LogBuffer::new(3 * (2 + LOG_LINE_OVERHEAD));
        for i in 0..5u64 {
            let dropped = b.push(format!("l{i}"), 10 * i);
            assert_eq!(dropped, usize::from(i == 3 || i == 4), "{i}");
        }
        assert!(b.kept_all());
        assert_eq!(b.first_start(), Some(20));
        let v = b.to_value();
        let lines = v["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            json!({"key": 20, "kind": "log_line", "text": "l2"})
        );
        assert_eq!(v["count"], 3);
        // Full: nothing goes in front.
        let rev = b.revision();
        assert_eq!(b.prepend(vec![(10, "l1".into())]), 0);
        assert_eq!(b.revision(), rev);

        let mut b = LogBuffer::new(100_000);
        b.push("c".into(), 20);
        assert_eq!(b.prepend(vec![(0, "a".into()), (10, "b".into())]), 2);
        let keys: Vec<u64> = b.to_value()["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["key"].as_u64().unwrap())
            .collect();
        assert_eq!(keys, [0, 10, 20]);
        // With an earlier row first, and how far the lines moved.
        let d = serde_json::to_value(b.data(true, Some(false), 2)).unwrap();
        assert_eq!(
            d["lines"][0],
            json!({"key": "log_earlier", "kind": "log_earlier", "loading": false,
                "more": true, "kept_all": false})
        );
        assert_eq!(d["prepended"], 2);
        b.push("x".repeat(MAX_LINE_CHARS + 10), 30);
        let last = b.to_value()["lines"][3]["text"]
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

    use crate::driver::RETRY_MAX;
    use crate::driver::testing::Clock;
    use crate::transport::LogFlags;
    use crate::transport::{
        Attachment, LogStream, RunSpec, SessionInfo, SessionState, StreamGuard,
    };
    use crate::update::Update;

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
        /// Babysit 0.30.0: [`Transport::log_with`] with `--skip-partial`
        /// fails with a usage error, before any output.
        no_skip_partial: Arc<AtomicBool>,
        /// Babysit 0.31.0 to 0.33.0: [`Transport::log_with`] with
        /// `--last-kept` fails with a usage error, before any output.
        no_last_kept: Arc<AtomicBool>,
        /// [`Transport::set_log_flags`]'s levels.
        flags: Arc<Mutex<Vec<(String, LogFlags)>>>,
        /// [`Transport::set_log_flags`] remembers nothing (the default).
        forgetful: Arc<AtomicBool>,
    }

    impl Logs {
        /// A stream from `since`, with `filter` when opened with it.
        fn open(&self, since: u64, follow: bool, filter: Option<LogFilter>) -> Result<LogStream> {
            let (tx, rx) = unbounded::<Vec<u8>>();
            let dead = self.dead.load(Ordering::SeqCst);
            let rejected = filter.is_some_and(|f| {
                self.old.load(Ordering::SeqCst)
                    || f.skip_partial && self.no_skip_partial.load(Ordering::SeqCst)
                    || f.last_kept.is_some() && self.no_last_kept.load(Ordering::SeqCst)
            });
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
        fn log_flags(&self, host: &str) -> LogFlags {
            let flags = self.flags.lock().unwrap();
            flags
                .iter()
                .filter(|(h, _)| h == host)
                .map(|(_, f)| *f)
                .min()
                .unwrap_or(LogFlags::NEWEST)
        }
        fn set_log_flags(&self, host: &str, flags: LogFlags) {
            if !self.forgetful.load(Ordering::SeqCst) {
                self.flags.lock().unwrap().push((host.to_owned(), flags));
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
                    let mode = TailMode::Transcript {
                        skip: TRANSCRIPT_SKIP,
                    };
                    let send = |e: Event| up_tx.unbounded_send(Update::from(e)).is_ok();
                    let r = drive_tail(&l, session, mode, None, end_rx, &send, &timing).await;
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
            t.count(|u| matches!(u, Update::Status(_))),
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
        let notices = |t: &Tail| t.count(|u| matches!(u, Update::Status(_)));
        assert_eq!(notices(&t), 1, "{:?}", t.seen);
        // Back: the wake ends the pause at once, without the clock.
        t.logs.status_fails.store(false, Ordering::SeqCst);
        wake.notify();
        t.run();
        // Its window, then following from the window's end.
        assert_eq!(t.opened(), 2);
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
            TailMode::Transcript {
                skip: crate::pi::TRANSCRIPT_SKIP,
            },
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
        async fn hosts(&self, _known: &[String]) -> Result<Vec<crate::transport::RemoteHost>> {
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
        let earlier =
            futures::executor::block_on(read_earlier(&fake, &s, from, until, TRANSCRIPT_SKIP))
                .unwrap();
        assert!(earlier.frames.is_empty());
        assert_eq!(earlier.first_line, None);
        let read = fake.read.load(Ordering::SeqCst) as u64;
        assert!(read <= until - from + CHUNK as u64, "read {read}");
        // Fetched for a view, it starts earlier until a line starts: here
        // the output's start.
        let (frames, start) = futures::executor::block_on(fetch_earlier(
            &fake,
            &s,
            until,
            until - from,
            TRANSCRIPT_SKIP,
        ))
        .unwrap();
        assert_eq!(start, 0);
        assert_eq!(frames.len(), 1, "the long line, whole");

        // A step whose `until` is followed by a 1 MiB line.
        let mut output = b"one\ntwo\n".to_vec();
        output.extend(long(1 << 20));
        let fake = Chunked {
            output: Arc::new(output),
            read: Arc::default(),
        };
        let (frames, _) =
            futures::executor::block_on(fetch_earlier(&fake, &s, 8, 8, TRANSCRIPT_SKIP)).unwrap();
        assert_eq!(texts(&frames), ["one", "two"]);
        let read = fake.read.load(Ordering::SeqCst);
        assert!(read <= CHUNK, "read {read}");
        let earlier = futures::executor::block_on(read_earlier(&fake, &s, 0, 8, &[])).unwrap();
        assert_eq!(earlier.frames.len(), 2);
        assert!(earlier.read as usize <= CHUNK, "read {}", earlier.read);
    }

    // -- Filtered output (babysit 0.30.0's `--until`, `--skip-json`) -----

    /// What a followed transcript asks for.
    fn transcript_filter(fresh: bool) -> LogFilter {
        TailMode::Transcript {
            skip: TRANSCRIPT_SKIP,
        }
        .filter(fresh)
    }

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
            skip_partial: false,
            last_kept: None,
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
                skip_partial: true,
                last_kept: None,
            })]
        );
        assert_eq!(logs.opened.lock().unwrap()[0].since, 1);

        // From the start, without a skip list: every line before `until`.
        let earlier = futures::executor::block_on(read_earlier(&logs, &s, 0, at(3), &[])).unwrap();
        assert_eq!(earlier.frames.len(), 3);
        assert_eq!(earlier.first_line, Some(0));
    }

    /// A pi output whose end is mostly lines a transcript leaves out:
    /// about `kept` bytes of `message_end` lines, then `huge` `get_messages`
    /// responses of `size` bytes each, each followed by an `agent_end` (also
    /// left out) and one short `message_end`.
    fn mostly_skipped(kept: usize, huge: usize, size: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut n = 0;
        while out.len() < kept {
            let pad = "p".repeat(1000);
            out.extend(
                format!("{{\"type\":\"message_end\",\"n\":{n},\"pad\":\"{pad}\"}}\n").bytes(),
            );
            n += 1;
        }
        for i in 0..huge {
            let data = "m".repeat(size);
            out.extend(
                format!(
                    "{{\"type\":\"response\",\"command\":\"get_messages\",\"data\":\"{data}\"}}\n"
                )
                .bytes(),
            );
            out.extend(typed("agent_end").bytes());
            out.extend(format!("{{\"type\":\"message_end\",\"late\":{i}}}\n").bytes());
        }
        out
    }

    /// The lines of `output` a transcript shows that start in
    /// `from..until`, with where each starts.
    fn shown_lines(output: &[u8], from: u64, until: u64) -> Vec<(u64, Vec<u8>)> {
        let mut pos = 0u64;
        let mut shown = Vec::new();
        for line in output.split_inclusive(|&b| b == b'\n') {
            let start = pos;
            pos += line.len() as u64;
            let text = &line[..line.len() - 1];
            if (from..until).contains(&start)
                && line.ends_with(b"\n")
                && !testing::skipped(text, TRANSCRIPT_SKIP)
            {
                shown.push((start, text.to_vec()));
            }
        }
        shown
    }

    /// The bytes the non-following `babysit log` streams opened on `logs`
    /// sent.
    fn sent(logs: &Logs) -> usize {
        let output = logs.output.lock().unwrap();
        logs.opened
            .lock()
            .unwrap()
            .iter()
            .filter(|o| !o.follow)
            .map(|o| {
                testing::filtered_log(&output, o.since as usize, &o.filter.unwrap_or_default())
                    .len()
            })
            .sum()
    }

    /// A window over output whose end is mostly lines left out (pi's
    /// `get_messages` responses) holds a step of lines shown, each part of
    /// the output read once: what it sends is those lines and the skip
    /// markers, not the lines left out. babysit 0.34.0 finds where they
    /// start itself (`--last-kept`, one read); an older one is read earlier
    /// and earlier until they do (`flags`). Loading earlier output from
    /// inside that end does the same.
    #[test]
    fn a_window_holds_a_step_of_lines_shown() {
        for flags in [LogFlags::LastKept, LogFlags::SkipPartial] {
            a_window_holds_a_step_of_lines_shown_at(flags);
        }
    }

    fn a_window_holds_a_step_of_lines_shown_at(flags: LogFlags) {
        let step = TRANSCRIPT_STEP_BYTES;
        let output = mostly_skipped(3 << 20, 12, 512 << 10);
        let o = output.len() as u64;
        let logs = Logs::default();
        *logs.output.lock().unwrap() = output.clone();
        logs.set_log_flags("local", flags);
        let s = SessionRef::new("local", "s");

        let w =
            futures::executor::block_on(read_window(&logs, &s, o, step, TRANSCRIPT_SKIP)).unwrap();
        assert!(w.kept() >= step, "kept {}", w.kept());
        assert!(w.from > 0, "it did not need the whole output");
        let got: Vec<(u64, Vec<u8>)> = w
            .frames
            .iter()
            .map(|f| (f.start, f.bytes.clone()))
            .collect();
        assert!(
            got == shown_lines(&output, w.from, o),
            "every line once, in order"
        );
        assert_eq!(w.first_line, got.first().map(|l| l.0));
        assert_eq!(w.end, o);
        let bytes = sent(&logs);
        assert!(
            bytes as u64 <= w.kept() + 4096,
            "sent {bytes}, kept {}",
            w.kept()
        );
        // Each part once: from the last step, twice as far each time; or
        // one read.
        let reads = logs.opened.lock().unwrap().len();
        if flags == LogFlags::LastKept {
            assert_eq!(reads, 1);
            assert_eq!(logs.filters()[0].unwrap().last_kept, Some(step));
            // The whole span, from the output's start here.
            let since = o.saturating_sub(MAX_WINDOW_SPAN).saturating_sub(1);
            assert_eq!(logs.opened.lock().unwrap()[0].since, since);
        } else {
            assert!(reads <= 7, "{reads} reads");
            assert!(
                logs.filters()
                    .iter()
                    .all(|f| f.unwrap().last_kept.is_none())
            );
        }

        // Loading earlier output from the start of the third last huge
        // line (inside the output left out).
        let all = shown_lines(&output, 0, o);
        let until = all[all.len() - 3].0;
        let logs = Logs::default();
        *logs.output.lock().unwrap() = output.clone();
        logs.set_log_flags("local", flags);
        let (frames, from) =
            futures::executor::block_on(fetch_earlier(&logs, &s, until, step, TRANSCRIPT_SKIP))
                .unwrap();
        let got: Vec<(u64, Vec<u8>)> = frames.iter().map(|f| (f.start, f.bytes.clone())).collect();
        assert!(got == shown_lines(&output, from, until));
        let kept: u64 = frames.iter().map(|f| f.bytes.len() as u64 + 1).sum();
        assert!(kept >= step, "kept {kept}");
        assert!(sent(&logs) as u64 <= kept + 4096);

        // Plain (nothing left out): the last step, as before.
        let logs = Logs::default();
        *logs.output.lock().unwrap() = output.clone();
        logs.old.store(true, Ordering::SeqCst);
        let w =
            futures::executor::block_on(read_window(&logs, &s, o, step, TRANSCRIPT_SKIP)).unwrap();
        assert_eq!(w.from, o - step);
        assert!(w.skipped.is_empty());
    }

    /// A window over output that is all lines left out stops reading
    /// earlier once it covers its bound ([`MAX_WINDOW_SPAN`]), showing
    /// nothing; one that reaches the output's start stops there.
    #[test]
    fn a_window_covers_at_most_its_span() {
        let line = format!(
            "{{\"type\":\"agent_end\",\"x\":\"{}\"}}\n",
            "a".repeat(1000)
        );
        let output = line.repeat(300).into_bytes();
        let o = output.len() as u64;
        let logs = Logs::default();
        *logs.output.lock().unwrap() = output.clone();
        // Before babysit 0.34.0 (see below for `--last-kept`).
        logs.set_log_flags("local", LogFlags::SkipPartial);
        let s = SessionRef::new("local", "s");
        let span = 64 * 1024;
        let w = futures::executor::block_on(read_window_within(
            &logs,
            &s,
            o,
            1024,
            span,
            TRANSCRIPT_SKIP,
        ))
        .unwrap();
        assert_eq!(w.from, o - span);
        assert!(w.frames.is_empty());
        assert!(w.first_line.is_some());
        assert_eq!(w.end, o);
        let read: u64 = w.skipped.iter().sum();
        assert!(read <= span + line.len() as u64);
        // 1, 2, 4, ..., 64 KiB.
        assert_eq!(logs.opened.lock().unwrap().len(), 7);

        // A shorter output: to its start.
        let output = line.repeat(10).into_bytes();
        let o = output.len() as u64;
        *logs.output.lock().unwrap() = output;
        let w = futures::executor::block_on(read_window_within(
            &logs,
            &s,
            o,
            1024,
            span,
            TRANSCRIPT_SKIP,
        ))
        .unwrap();
        assert_eq!(w.from, 0);
        assert_eq!(w.skipped.len(), 10);

        // babysit 0.34.0: one read of the span, the same.
        let output = line.repeat(300).into_bytes();
        let o = output.len() as u64;
        let logs = Logs::default();
        *logs.output.lock().unwrap() = output;
        let w = futures::executor::block_on(read_window_within(
            &logs,
            &s,
            o,
            1024,
            span,
            TRANSCRIPT_SKIP,
        ))
        .unwrap();
        assert_eq!(w.from, o - span);
        assert!(w.frames.is_empty());
        assert_eq!(w.end, o);
        assert_eq!(logs.opened.lock().unwrap().len(), 1);
    }

    /// A babysit older than 0.34.0 rejects `--last-kept`: the window is
    /// read in growing steps instead, the host is remembered at the level
    /// below, and the lines are the same as babysit 0.34.0 gives. From the
    /// output's start, the lines babysit sends after its marker start the
    /// window; with fewer lines than a step, it starts where reading did.
    #[test]
    fn a_window_steps_down_started_at_last_kept() {
        let step = 4096;
        let mut output = Vec::new();
        for i in 0..40 {
            output.extend(typed("agent_end").bytes());
            output.extend(
                format!(
                    "{{\"type\":\"message_end\",\"i\":{i},\"p\":\"{}\"}}\n",
                    "x".repeat(400)
                )
                .bytes(),
            );
        }
        let o = output.len() as u64;
        let s = SessionRef::new("local", "s");
        let window = |logs: &Logs| {
            futures::executor::block_on(read_window(logs, &s, o, step, TRANSCRIPT_SKIP)).unwrap()
        };
        let logs = Logs::default();
        *logs.output.lock().unwrap() = output.clone();
        let new = window(&logs);
        assert_eq!(logs.opened.lock().unwrap().len(), 1);
        assert!(new.kept() >= step);
        assert!(new.from > 0, "the lines before it are earlier output");
        assert_eq!(new.first_line, Some(new.from));
        assert_eq!(new.frames[0].start, new.from);
        assert!(
            new.kept() - (new.frames[0].bytes.len() as u64 + 1) < step,
            "the latest start"
        );

        let logs = Logs::default();
        *logs.output.lock().unwrap() = output.clone();
        logs.no_last_kept.store(true, Ordering::SeqCst);
        let old = window(&logs);
        assert_eq!(logs.log_flags("local"), LogFlags::SkipPartial);
        let filters = logs.filters();
        assert_eq!(filters[0].unwrap().last_kept, Some(step));
        assert!(filters[1..].iter().all(|f| f.unwrap().last_kept.is_none()));
        // In steps it reads a little more, never less.
        assert!(old.from <= new.from);
        let got = |w: &Earlier| -> Vec<u64> {
            w.frames
                .iter()
                .map(|f| f.start)
                .filter(|&s| s >= new.from)
                .collect()
        };
        assert_eq!(got(&old), got(&new));
        assert_eq!(window(&logs).frames, old.frames, "remembered");

        // Fewer lines than a step: all of them, from the start.
        let logs = Logs::default();
        *logs.output.lock().unwrap() = output.clone();
        let w = futures::executor::block_on(read_window(&logs, &s, o, 1 << 20, TRANSCRIPT_SKIP))
            .unwrap();
        assert_eq!(w.from, 0);
        assert_eq!(w.frames.len(), 40);
    }

    /// A session writing its last line: babysit 0.34.0 counts the bytes
    /// of that unfinished line among the lines kept (and sends them
    /// without an LF). The window read from the output's start still
    /// starts where babysit's marker ends, so earlier output loads: counted
    /// without them, it started at 0 although its lines start much later.
    #[test]
    fn a_window_counts_the_unfinished_last_line_as_babysit_does() {
        let step = 4096;
        let mut output = Vec::new();
        for i in 0..40 {
            output.extend(
                format!(
                    "{{\"type\":\"message_end\",\"i\":{i},\"p\":\"{}\"}}\n",
                    "x".repeat(400)
                )
                .bytes(),
            );
        }
        // Unfinished: no LF yet.
        output.extend(format!("{{\"type\":\"message_update\",\"p\":\"{}", "y".repeat(300)).bytes());
        let o = output.len() as u64;
        let s = SessionRef::new("local", "s");
        let logs = Logs::default();
        *logs.output.lock().unwrap() = output.clone();
        let w =
            futures::executor::block_on(read_window(&logs, &s, o, step, TRANSCRIPT_SKIP)).unwrap();
        assert!(w.kept() < step, "the complete lines alone hold less");
        assert!(w.kept() + w.unfinished >= step);
        assert!(w.from > 0, "the lines before it are earlier output");
        assert_eq!(w.frames[0].start, w.from);
        assert_eq!(w.first_line, Some(w.from));
    }

    /// Lines that end with CR LF (a pi session's output, written to a
    /// PTY): babysit 0.34.0's `--last-kept` counts each CR among the lines
    /// kept, and so does the window. Counted without them (a frame's
    /// bytes have no CR), ten lines that hold the step by four bytes held
    /// six bytes less than it, and the window read from the output's start
    /// started at 0: earlier output could never be loaded.
    #[test]
    fn a_window_counts_the_cr_of_each_line_as_babysit_does() {
        let step = 4096;
        let line = |i: usize| {
            format!(
                "{{\"type\":\"message_end\",\"i\":{i},\"p\":\"{}\"}}\r\n",
                "x".repeat(372)
            )
        };
        assert_eq!(line(10).len(), 410, "ten lines hold the step by 4 bytes");
        let mut output = Vec::new();
        for i in 10..50 {
            output.extend(line(i).bytes());
        }
        let o = output.len() as u64;
        let s = SessionRef::new("local", "s");
        let logs = Logs::default();
        *logs.output.lock().unwrap() = output.clone();
        let w =
            futures::executor::block_on(read_window(&logs, &s, o, step, TRANSCRIPT_SKIP)).unwrap();
        assert_eq!(w.frames.len(), 10);
        assert_eq!(w.kept(), 4100);
        assert_eq!(w.from, o - 4100, "the lines before it are earlier output");
        assert_eq!(w.frames[0].start, w.from);
        assert_eq!(w.first_line, Some(w.from));
    }

    /// A followed transcript starts with its window (about a step of lines
    /// shown, read earlier past the lines left out at the output's end)
    /// and follows from where its last line ends: the next line comes
    /// once.
    #[test]
    fn a_followed_transcript_starts_with_its_window() {
        let output = mostly_skipped(3 << 20, 12, 512 << 10);
        let o = output.len() as u64;
        let logs = Logs::default();
        *logs.output.lock().unwrap() = output.clone();
        let mut t = Tail::start(logs);
        let Some(Update::Tail {
            start,
            output_bytes,
        }) = t
            .seen
            .iter()
            .find(|u| matches!(u, Update::Tail { .. }))
            .cloned()
        else {
            panic!("no tail: {:?}", t.seen)
        };
        assert_eq!(output_bytes, o);
        assert!(start > 0);
        let frames: Vec<(u64, Vec<u8>)> = t
            .seen
            .iter()
            .filter_map(|u| match u {
                Update::Frame { bytes, start, .. } => Some((*start, bytes.clone())),
                _ => None,
            })
            .collect();
        assert!(frames == shown_lines(&output, start, o));
        let kept: u64 = frames.iter().map(|f| f.1.len() as u64 + 1).sum();
        assert!(kept >= TRANSCRIPT_STEP_BYTES, "kept {kept}");
        assert!(t.seen.contains(&Update::Offset(o)));
        // Following from the window's end: a byte before it, that LF
        // dropped.
        let follow = {
            let opened = t.logs.opened.lock().unwrap();
            let last = opened.last().unwrap();
            assert!(last.follow);
            assert_eq!(last.since, o - 1);
            opened.len() - 1
        };
        t.output(follow, b"\n{\"type\":\"next\"}\n");
        let next: Vec<&Update> = t
            .seen
            .iter()
            .filter(|u| matches!(u, Update::Frame { start, .. } if *start >= o))
            .collect();
        assert_eq!(
            next,
            [&Update::Frame {
                bytes: br#"{"type":"next"}"#.to_vec(),
                start: o,
                end: o + 16,
            }]
        );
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
            skip_partial: false,
            last_kept: None,
        };
        assert_eq!(logs.filters(), [Some(filter), None]);
        assert_eq!(logs.log_flags("local"), LogFlags::Plain);
        assert_eq!(read().frames.len(), 3);
        assert_eq!(logs.filters(), [Some(filter), None, None]);

        // The rest of an ended session, the same.
        let logs = Logs::default();
        *logs.output.lock().unwrap() = lines.concat().into_bytes();
        logs.old.store(true, Ordering::SeqCst);
        let mut got = Vec::new();
        let filter = TailMode::Transcript {
            skip: TRANSCRIPT_SKIP,
        }
        .filter(false);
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
        assert_eq!(logs.log_flags("local"), LogFlags::NEWEST);
    }

    /// A followed transcript asks for the filter and reads markers: their
    /// lines are counted, never shown, and a stream cut inside a marker
    /// resumes at the marker's line.
    #[test]
    fn a_followed_transcript_reads_markers() {
        let mut t = Tail::start(Logs::default());
        assert_eq!(t.logs.filters(), [Some(transcript_filter(false))]);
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
            [Some(transcript_filter(false)), None],
            "no pause"
        );
        t.output(1, b"first\n");
        assert_eq!(t.frames(), ["first"]);
        assert_eq!(t.logs.log_flags("local"), LogFlags::Plain);
        let reconnecting = |u: &Update| matches!(u, Update::State(ConnState::Reconnecting { .. }));
        assert_eq!(t.count(reconnecting), 0, "{:?}", t.seen);
    }

    /// A buffer that left lines out for its bound keeps all it can for
    /// good, even when later lines push more out (lines of uneven sizes):
    /// the view at its top does not load forever. Earlier output put in
    /// front keeps only its newest lines that fit.
    #[test]
    fn a_log_buffer_that_left_lines_out_loads_no_more() {
        // 100 bytes of text in three lines.
        let mut b = LogBuffer::new(100 + 3 * LOG_LINE_OVERHEAD);
        b.push("x".repeat(60), 100);
        b.push("y".repeat(30), 200);
        assert!(!b.kept_all());
        // Of the earlier lines, only the newest that fit (10 bytes).
        let added = b.prepend(vec![
            (0, "a".repeat(5)),
            (10, "b".repeat(20)),
            (50, "c".repeat(8)),
        ]);
        assert_eq!(added, 1);
        assert!(b.kept_all());
        assert_eq!(b.first_start(), Some(50));
        assert_eq!(b.prepend(vec![(0, "a".into())]), 0);
        // A long line pushes out several; a short one then leaves room,
        // but it still keeps all it can.
        assert_eq!(b.push("z".repeat(70), 300), 2);
        b.push("w".into(), 400);
        assert!(b.kept_all());
        let v = serde_json::to_value(b.data(true, Some(false), 0)).unwrap();
        assert_eq!(v["lines"][0]["kept_all"], true);
        assert_eq!(v["lines"][0]["more"], false);

        // Pushed out at the end first: the same.
        let mut b = LogBuffer::new(10 + 2 * LOG_LINE_OVERHEAD);
        b.push("12345678".into(), 0);
        assert_eq!(b.push("abc".into(), 9), 1);
        assert!(b.kept_all());
        assert_eq!(b.prepend(vec![(0, "1".into())]), 0);
    }

    /// Every line counts [`LOG_LINE_OVERHEAD`] beside its text: a log of
    /// empty lines is bounded too, not only one of long lines.
    #[test]
    fn a_log_buffer_counts_each_line_beside_its_text() {
        let mut b = LogBuffer::new(10 * LOG_LINE_OVERHEAD);
        for i in 0..1000u64 {
            b.push(String::new(), i);
        }
        assert_eq!(b.len(), 10);
        assert_eq!(b.first_start(), Some(990));
        assert!(b.kept_all());

        let mut b = LogBuffer::new(10 * LOG_LINE_OVERHEAD);
        b.push("z".into(), 100);
        let earlier = (0..20u64).map(|i| (i, String::new())).collect();
        // Eight empty lines fit beside the one of a single character (nine
        // would be a byte too many).
        assert_eq!(b.prepend(earlier), 8);
        assert_eq!(b.first_start(), Some(12));
    }

    /// Flags a host's babysit rejects are dropped a level at a time and
    /// remembered: `--skip-partial` (0.30.0), then every flag (older).
    #[test]
    fn rejected_log_flags_go_down_a_level_at_a_time() {
        let lines = [typed("a"), typed("agent_end"), typed("b"), typed("c")];
        let output = lines.concat().into_bytes();
        let s = SessionRef::new("local", "s");
        let read = |logs: &Logs| {
            futures::executor::block_on(read_earlier(
                logs,
                &s,
                3,
                output.len() as u64,
                TRANSCRIPT_SKIP,
            ))
            .unwrap()
        };
        // 0.31.0: the partial first line as one marker, and filters.
        let logs = Logs::default();
        *logs.output.lock().unwrap() = output.clone();
        let earlier = read(&logs);
        assert_eq!(
            texts(&earlier.frames),
            [r#"{"type":"b"}"#, r#"{"type":"c"}"#]
        );
        assert!(logs.filters()[0].is_some_and(|f| f.skip_partial));
        // 0.30.0: rejects `--skip-partial`; filters still.
        let logs = Logs::default();
        *logs.output.lock().unwrap() = output.clone();
        logs.no_skip_partial.store(true, Ordering::SeqCst);
        let earlier = read(&logs);
        assert_eq!(
            texts(&earlier.frames),
            [r#"{"type":"b"}"#, r#"{"type":"c"}"#]
        );
        let filters = logs.filters();
        assert_eq!(filters.len(), 2);
        assert!(filters[1].is_some_and(|f| !f.skip_partial && !f.skip.is_empty()));
        assert_eq!(logs.log_flags("local"), LogFlags::Filters);
        read(&logs);
        assert_eq!(logs.filters().len(), 3, "remembered");
        // Older: rejects both levels, then plain.
        let logs = Logs::default();
        *logs.output.lock().unwrap() = output.clone();
        logs.old.store(true, Ordering::SeqCst);
        let earlier = read(&logs);
        assert_eq!(earlier.frames.len(), 3, "agent_end is not left out");
        assert_eq!(logs.filters().len(), 3);
        assert_eq!(logs.filters()[2], None);
        assert_eq!(logs.log_flags("local"), LogFlags::Plain);
    }

    /// A transport that does not remember levels (the default
    /// `set_log_flags`) still steps down to a plain `babysit log` for each
    /// read: rejected flags are lowered locally too, so nothing loops.
    #[test]
    fn rejected_log_flags_step_down_without_a_memory() {
        let lines = [typed("a"), typed("agent_end"), typed("b")];
        let output = lines.concat().into_bytes();
        let s = SessionRef::new("local", "s");
        let logs = Logs::default();
        *logs.output.lock().unwrap() = output.clone();
        logs.old.store(true, Ordering::SeqCst);
        logs.forgetful.store(true, Ordering::SeqCst);
        let earlier = futures::executor::block_on(read_earlier(
            &logs,
            &s,
            0,
            output.len() as u64,
            TRANSCRIPT_SKIP,
        ))
        .unwrap();
        assert_eq!(earlier.frames.len(), 3);
        let filters = logs.filters();
        assert_eq!(filters.len(), 2, "{filters:?}");
        assert_eq!(filters[1], None);
        assert_eq!(logs.log_flags("local"), LogFlags::NEWEST, "not remembered");

        // The rest of an ended session.
        let logs = Logs::default();
        *logs.output.lock().unwrap() = output.clone();
        logs.old.store(true, Ordering::SeqCst);
        logs.forgetful.store(true, Ordering::SeqCst);
        let filter = TailMode::Transcript {
            skip: TRANSCRIPT_SKIP,
        }
        .filter(true);
        let mut got = Vec::new();
        let r = futures::executor::block_on(read_rest(&logs, &s, 0, &filter, |b| {
            got.extend_from_slice(b);
            true
        }));
        assert!(r.unwrap());
        assert_eq!(got, output);
        assert_eq!(logs.filters().len(), 3, "{:?}", logs.filters());
        assert_eq!(logs.filters()[2], None);

        // A followed transcript.
        let logs = Logs::default();
        logs.old.store(true, Ordering::SeqCst);
        logs.forgetful.store(true, Ordering::SeqCst);
        let mut t = Tail::start(logs);
        assert_eq!(t.logs.filters(), [Some(transcript_filter(false)), None]);
        t.output(1, b"first\n");
        assert_eq!(t.frames(), ["first"]);
    }

    /// A Log view's reader reads the partial first line as one marker
    /// (`--skip-partial`) and counts its bytes, while later lines that
    /// start with ESC (colours) are plain lines, counted as read.
    #[test]
    fn a_log_reader_reads_only_its_first_line_as_a_marker() {
        let start = tail_start_within(1000, 990);
        let mut r = TailReader::with_max_line(start, MAX_LOG_LINE_BYTES);
        let mut bytes = crate::framing::skip_marker(20);
        bytes.push(b'\n');
        bytes.extend(b"\x1b[31mred\x1b[0m\n\x1b[1mpartial");
        let frames = r.push(&bytes);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].start, start.since + 20);
        assert_eq!(strip_ansi(&frames[0].bytes), "red");
        let red_len = "\x1b[31mred\x1b[0m\n".len() as u64;
        assert_eq!(
            r.offset(),
            start.since + 20 + red_len + "\x1b[1mpartial".len() as u64
        );
    }
}

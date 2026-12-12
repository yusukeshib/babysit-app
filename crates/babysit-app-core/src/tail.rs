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
use crate::transport::{SessionRef, SessionStatus, Transport};
use crate::ui::data::const_str;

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
}

impl TailReader {
    pub fn new(start: TailStart) -> Self {
        Self {
            framer: Framer::new(start.since),
            skip: start.skip_first_line,
        }
    }

    /// A reader that keeps at most `max` bytes of a line (see
    /// [`Framer::with_max_line`]).
    pub fn with_max_line(start: TailStart, max: usize) -> Self {
        Self {
            framer: Framer::with_max_line(start.since, max),
            skip: start.skip_first_line,
        }
    }

    /// Offset after every byte pushed so far; resume reading here.
    pub fn offset(&self) -> u64 {
        self.framer.offset()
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

    /// Feeds bytes; returns the complete lines to show.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Frame> {
        let mut frames = self.framer.push(chunk);
        if self.skip && !frames.is_empty() {
            frames.remove(0);
            self.skip = false;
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

/// The lines of a session's output before `until`, reading from about
/// `from`: every complete line that starts at or after the first line
/// boundary at `from` and starts before `until`.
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
    Ok(read_earlier(transport, session, from, until).await?.0)
}

/// [`fetch_earlier`], and how many bytes of output it read.
///
/// Reading stops as soon as no line can start before `until` any more:
/// when the partial first line it skips runs past `until`, or the line it
/// reads starts at or after `until`. Neither line is returned, and either
/// can be megabytes (a `get_messages` response): reading it whole would
/// cost a transfer the answer does not need.
pub(crate) async fn read_earlier<T: Transport>(
    transport: &T,
    session: &SessionRef,
    from: u64,
    until: u64,
) -> Result<(Vec<Frame>, u64)> {
    let start = TailStart {
        start: from,
        since: from.saturating_sub(1),
        skip_first_line: from > 0,
    };
    let mut reader = TailReader::new(start);
    let mut log = transport
        .log(session, reader.offset(), false)
        .context("babysit log failed")?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Vec::new();
    loop {
        let next_line = if reader.is_skipping() {
            reader.offset()
        } else {
            reader.committed()
        };
        if next_line >= until {
            return Ok((out, reader.offset() - start.since));
        }
        match log.reader.read(&mut buf).await {
            Ok(0) => {
                log.guard.finish().await.context("reading earlier output")?;
                return Ok((out, reader.offset() - start.since));
            }
            Err(e) => return Err(e).context("reading earlier output"),
            Ok(n) => {
                for frame in reader.push(&buf[..n]) {
                    if frame.start >= until {
                        return Ok((out, reader.offset() - start.since));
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

/// Reads a session's output read-only (or the receiver of `updates` goes
/// away): a running session until it exits, one that `end` already says
/// has ended only to the current end of its output. Reports
/// [`Update::Tail`] once reading starts, then lines, offsets and connection
/// states, as [`crate::pi::sync::run_session`] does. When the session ends
/// while it is followed (`end` fires, or `status` says so after the stream
/// ended), the rest of the output is read and the session reported as
/// exited with that status. Never writes to the session.
pub async fn run_tail<T: Transport>(
    transport: &T,
    session: SessionRef,
    mode: TailMode,
    end: EndSignal,
    updates: UnboundedSender<Update>,
) -> Result<()> {
    let timing = Timing::real();
    let result = drive_tail(transport, session, mode, end, &updates, &timing).await;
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
    match read_rest(transport, session, reader.offset(), |b| {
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
    mut end: EndSignal,
    updates: &UnboundedSender<Update>,
    timing: &Timing,
) -> Result<()> {
    let send = |u: Update| updates.unbounded_send(u).is_ok();
    send(Update::State(ConnState::Connecting));
    // Known to have ended (its list row): never follow it.
    let known_end = end.try_recv().ok().flatten();
    let status = status_with_retries(transport, &session, updates, timing).await?;
    let start = match mode {
        TailMode::Transcript => tail_start_within(status.output_bytes, TRANSCRIPT_STEP_BYTES),
        TailMode::Log => tail_start(status.output_bytes),
    };
    let mut reader = match mode {
        TailMode::Transcript => TailReader::new(start),
        TailMode::Log => TailReader::with_max_line(start, MAX_LOG_LINE_BYTES),
    };
    let mut buf = vec![0u8; 64 * 1024];
    let tail = Update::Tail {
        start: start.start,
        output_bytes: status.output_bytes,
    };
    if let Some(s) = known_end.or_else(|| (!status.is_running()).then(|| status.clone())) {
        // Not running: read what there is, without following. A log that
        // failed part way is an error, not the whole output.
        if send(tail)
            && read_rest(transport, &session, reader.offset(), |b| {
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
    loop {
        // A later stream starts one byte early and drops that byte: one
        // that works delivers at least it, so it proves itself even when
        // the session prints nothing new.
        let early = u64::from(first.is_none() && reader.offset() > 0);
        let mut log = transport
            .log(&session, reader.offset() - early, true)
            .context("babysit log failed")?;
        let mut skip = early as usize;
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
            let read = log.reader.read(&mut buf);
            let event = match select(read, &mut end).await {
                Either::Left((r, _)) => Either::Left(r),
                Either::Right((s, _)) => Either::Right(s),
            };
            match event {
                Either::Left(Ok(0) | Err(_)) => break None,
                Either::Left(Ok(n)) => {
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
        if ended.is_none()
            && let Err(e) = log.guard.finish().await
        {
            eprintln!("babysit-app: following {session:?}: {e:#}");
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
            let (tx, rx) = unbounded::<Vec<u8>>();
            let dead = self.dead.load(Ordering::SeqCst);
            self.opened.lock().unwrap().push(Opened {
                since,
                follow,
                out: (follow && !dead).then_some(tx),
            });
            if follow {
                return Ok(LogStream {
                    reader: Box::pin(rx.map(Ok::<_, std::io::Error>).into_async_read()),
                    guard: Box::new(()),
                });
            }
            let output = self.output.lock().unwrap();
            let rest = output[(since as usize).min(output.len())..].to_vec();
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
            let pool = LocalPool::new();
            let clock = Clock::default();
            let (up_tx, up_rx) = unbounded();
            let (end_tx, end_rx) = oneshot::channel();
            let (l, timing) = (logs.clone(), clock.timing(Duration::from_secs(3600)));
            let result = Rc::new(RefCell::new(None));
            let done = result.clone();
            pool.spawner()
                .spawn_local(async move {
                    let session = SessionRef::new("local", "s");
                    let r = drive_tail(&l, session, TailMode::Transcript, end_rx, &up_tx, &timing)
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
            end_rx,
            up_tx,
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
        let (frames, counted) = futures::executor::block_on(read_earlier(&fake, &s, 0, 8)).unwrap();
        assert_eq!(frames.len(), 2);
        assert!(counted as usize <= CHUNK, "counted {counted}");
    }
}

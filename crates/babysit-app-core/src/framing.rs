//! Strict line framing of a session's output byte stream (JSONL records,
//! or a process's terminal output).
//!
//! Records end at LF (`\n`) only. A carriage return directly before the LF is
//! stripped. Unicode line and paragraph separators (U+2028, U+2029) are
//! multi-byte UTF-8 sequences and never match the LF byte, so they stay inside
//! records. Input may arrive in arbitrary chunks; an incomplete trailing line
//! is buffered until its LF arrives.
//!
//! The framer counts every byte it is given (including non-JSON lines and the
//! buffered partial line) so the caller can resume a byte stream at
//! [`Framer::offset`] without losing or duplicating bytes.
//!
//! A framer made with [`Framer::with_max_line`] keeps at most that many bytes
//! of a line (the rest is counted and dropped), so terminal output that
//! redraws with `\r` and never ends a line cannot grow memory without bound.
//! Of a line over that bound, what follows its last `\r` is kept (its last
//! redraw, as a terminal shows it), not its first bytes.
//!
//! A framer made with [`Framer::with_markers`] reads the output of a
//! filtered `babysit log` ([`crate::transport::LogFilter`]): a line that is
//! exactly a skip marker ([`skip_marker`]) stands for a line of the original
//! output that babysit left out. Its frame and the framer's offsets are
//! those of the original line, so offsets stay those of the session's
//! output.

/// What a skip marker line starts with: an APC string (`ESC _`).
const MARKER_HEAD: &[u8] = b"\x1b_babysit-skip:";
/// What a skip marker line ends with (before its LF): the string
/// terminator `ESC \`.
const MARKER_TAIL: &[u8] = b"\x1b\\";

/// The marker line (without its LF) a filtered `babysit log` sends in
/// place of a line it skipped that was `len` bytes long, its LF included.
pub fn skip_marker(len: u64) -> Vec<u8> {
    let mut m = MARKER_HEAD.to_vec();
    m.extend_from_slice(len.to_string().as_bytes());
    m.extend_from_slice(MARKER_TAIL);
    m
}

/// The length of the original line a marker line (without its LF) stands
/// for; `None` when the line is not exactly a marker.
pub fn parse_skip_marker(line: &[u8]) -> Option<u64> {
    let digits = line.strip_prefix(MARKER_HEAD)?.strip_suffix(MARKER_TAIL)?;
    if digits.is_empty() || digits.len() > 20 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits)
        .ok()?
        .parse()
        .ok()
        .filter(|&n| n >= 1)
}

/// One complete line from the stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Stream offset of the first byte of the line.
    pub start: u64,
    /// Stream offset just after the terminating LF.
    pub end: u64,
    /// Line content without the LF and without a trailing CR. For a skip
    /// marker, the marker's text.
    pub bytes: Vec<u8>,
    /// The line is a skip marker: `start..end` is the original line that
    /// babysit left out (see [`Framer::with_markers`]).
    pub marker: bool,
}

/// Which lines a [`Framer`] reads as skip markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Markers {
    Off,
    /// The first line only.
    First,
    All,
}

#[derive(Debug, Clone)]
pub struct Framer {
    /// The kept bytes of the incomplete line.
    buf: Vec<u8>,
    /// Offset of the incomplete line's first byte in the stream.
    buf_start: u64,
    /// Bytes of the incomplete line not kept in `buf` (over `max_line`):
    /// before it (redraws a later `\r` replaced) and after it.
    dropped: u64,
    /// Bytes after `buf` were dropped: its last byte is not the line's.
    cut: bool,
    /// A `\r` ended the bytes given so far of the line (with `max_line`):
    /// what follows it (but its LF) is a new redraw.
    redraw: bool,
    max_line: Option<usize>,
    /// Which lines may be skip markers that stand for the lines they
    /// replace.
    markers: Markers,
}

impl Framer {
    /// Starts framing a stream whose first byte given to [`push`](Self::push)
    /// is at `offset`.
    pub fn new(offset: u64) -> Self {
        Self {
            buf: Vec::new(),
            buf_start: offset,
            dropped: 0,
            cut: false,
            redraw: false,
            max_line: None,
            markers: Markers::Off,
        }
    }

    /// Like [`Framer::new`], for the output of a filtered `babysit log`: a
    /// complete line that is exactly a skip marker ([`skip_marker`]) is a
    /// frame from its start to its start plus the length it gives (its
    /// `bytes` the marker text, [`Frame::marker`] set), and the offsets go
    /// on from there, so they stay those of the original output.
    pub fn with_markers(offset: u64) -> Self {
        Self {
            markers: Markers::All,
            ..Self::new(offset)
        }
    }

    /// Like [`Framer::with_max_line`], where only the first line may be a
    /// skip marker (as [`Framer::with_markers`] reads it): the marker
    /// `babysit log --skip-partial` sends for a partial first line, in
    /// output that is otherwise not filtered (a terminal's, where a line
    /// that starts with ESC is common and must be counted as read).
    pub fn with_max_line_first_marker(offset: u64, max: usize) -> Self {
        Self {
            markers: Markers::First,
            ..Self::with_max_line(offset, max)
        }
    }

    /// Like [`Framer::new`], keeping at most `max` bytes of each line;
    /// longer lines are cut. Of a longer line, the bytes after its last
    /// `\r` are kept (the start of its last redraw), or its first bytes
    /// when it has none.
    pub fn with_max_line(offset: u64, max: usize) -> Self {
        Self {
            max_line: Some(max),
            ..Self::new(offset)
        }
    }

    /// Total stream offset after every byte pushed so far, including a
    /// buffered partial line. Resume reading the stream from here.
    ///
    /// With markers, a partial line that starts with ESC may be a marker,
    /// whose bytes are not those of the output: it is not counted (the
    /// offset is where it starts), so a stream resumed here never starts
    /// inside a marker. Call [`Self::resync`] before pushing the resumed
    /// stream.
    pub fn offset(&self) -> u64 {
        if self.holds_marker_start() {
            return self.buf_start;
        }
        self.buf_start + self.buf.len() as u64 + self.dropped
    }

    /// With markers, the partial line may be a marker (it starts with ESC).
    fn holds_marker_start(&self) -> bool {
        self.markers != Markers::Off && self.buf.first() == Some(&0x1b)
    }

    /// Drops a partial line [`Self::offset`] does not count (one that may
    /// be a marker): a stream resumed at [`Self::offset`] reads it again
    /// from its start.
    pub fn resync(&mut self) {
        if self.holds_marker_start() {
            self.buf.clear();
            self.dropped = 0;
            self.cut = false;
            self.redraw = false;
        }
    }

    /// Stream offset of the first byte of the incomplete line: every line
    /// before it has been returned. A new framer reading the stream from
    /// here gives the lines after those, the incomplete one first.
    pub fn committed(&self) -> u64 {
        self.buf_start
    }

    /// Bytes of an incomplete trailing line (as kept).
    pub fn pending(&self) -> &[u8] {
        &self.buf
    }

    /// Adds bytes of the incomplete line, up to `max_line`. Once the line
    /// is over it, a `\r` followed by more of the line starts what is kept
    /// anew: the redraws before it are dropped (counted).
    fn keep(&mut self, bytes: &[u8]) {
        let Some(max) = self.max_line else {
            self.buf.extend_from_slice(bytes);
            return;
        };
        let mut bytes = bytes;
        if self.dropped > 0 || self.buf.len() + bytes.len() > max {
            // A `\r` that ends `bytes` waits for what follows: before the
            // LF it is the end of a CRLF line, not a redraw.
            let body = &bytes[..bytes.len().saturating_sub(1)];
            let restart = match body.iter().rposition(|&b| b == b'\r') {
                Some(i) => Some(i + 1),
                None if self.redraw && !bytes.is_empty() => Some(0),
                None => None,
            };
            if let Some(at) = restart {
                self.dropped += (self.buf.len() + at) as u64;
                self.buf.clear();
                self.cut = false;
                bytes = &bytes[at..];
            }
        }
        if !bytes.is_empty() {
            self.redraw = bytes.last() == Some(&b'\r');
        }
        let room = max.saturating_sub(self.buf.len()).min(bytes.len());
        self.buf.extend_from_slice(&bytes[..room]);
        self.dropped += (bytes.len() - room) as u64;
        self.cut |= room < bytes.len();
    }

    /// Feeds bytes and returns every line they complete.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Frame> {
        let mut frames = Vec::new();
        let mut rest = chunk;
        while let Some(pos) = rest.iter().position(|&b| b == b'\n') {
            self.keep(&rest[..pos]);
            let mut bytes = std::mem::take(&mut self.buf);
            let marker = if self.markers != Markers::Off && self.dropped == 0 {
                parse_skip_marker(&bytes)
            } else {
                None
            };
            let end = match marker {
                Some(len) => self.buf_start.saturating_add(len),
                // After the LF.
                None => self.buf_start + bytes.len() as u64 + self.dropped + 1,
            };
            if marker.is_none() && !self.cut && bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
            frames.push(Frame {
                start: self.buf_start,
                end,
                bytes,
                marker: marker.is_some(),
            });
            self.buf_start = end;
            self.dropped = 0;
            self.cut = false;
            self.redraw = false;
            if self.markers == Markers::First {
                self.markers = Markers::Off;
            }
            rest = &rest[pos + 1..];
        }
        self.keep(rest);
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(frames: &[Frame]) -> Vec<String> {
        frames
            .iter()
            .map(|f| String::from_utf8(f.bytes.clone()).unwrap())
            .collect()
    }

    #[test]
    fn splits_on_lf_and_strips_cr() {
        let mut f = Framer::new(0);
        let out = f.push(b"{\"a\":1}\r\n{\"b\":2}\n");
        assert_eq!(lines(&out), vec!["{\"a\":1}", "{\"b\":2}"]);
        assert_eq!(out[0].start, 0);
        assert_eq!(out[0].end, 9);
        assert_eq!(out[1].start, 9);
        assert_eq!(f.offset(), 17);
    }

    #[test]
    fn unicode_separators_are_not_boundaries() {
        let mut f = Framer::new(0);
        let text = "{\"t\":\"a\u{2028}b\u{2029}c\"}\n";
        let out = f.push(text.as_bytes());
        assert_eq!(out.len(), 1);
        let v: serde_json::Value = serde_json::from_slice(&out[0].bytes).unwrap();
        assert_eq!(v["t"], "a\u{2028}b\u{2029}c");
    }

    #[test]
    fn partial_reads_byte_by_byte() {
        let input = "{\"x\":\"é\u{2028}\"}\r\nplain text\n{\"y\":1}";
        let mut f = Framer::new(100);
        let mut out = Vec::new();
        for b in input.as_bytes() {
            out.extend(f.push(std::slice::from_ref(b)));
        }
        assert_eq!(lines(&out), vec!["{\"x\":\"é\u{2028}\"}", "plain text"]);
        assert_eq!(f.pending(), b"{\"y\":1}");
        assert_eq!(f.offset(), 100 + input.len() as u64);
        assert_eq!(out[1].end, out[1].start + "plain text\n".len() as u64);
        let rest = f.push(b"\n");
        assert_eq!(lines(&rest), vec!["{\"y\":1}"]);
    }

    #[test]
    fn long_lines_are_cut_but_counted() {
        let mut f = Framer::with_max_line(10, 4);
        // A line redrawn with CR only, in pieces: over the bound, what
        // follows the last CR is kept.
        assert!(f.push(b"ab").is_empty());
        assert!(f.push(b"cdef\rgh").is_empty());
        assert_eq!(f.pending(), b"gh");
        assert_eq!(f.offset(), 10 + 9);
        let out = f.push(b"ij\nxy\r\n");
        assert_eq!(lines(&out), vec!["ghij", "xy"]);
        assert_eq!((out[0].start, out[0].end), (10, 22));
        assert_eq!((out[1].start, out[1].end), (22, 26));
        assert_eq!(f.offset(), 26);
        assert!(f.pending().is_empty());
    }

    /// A long line redrawn with CR (a progress bar) keeps its last redraw,
    /// however the bytes come (a CR at the end of a chunk too), and a CR
    /// before its LF is still the end of the line, not a redraw. Its
    /// offsets count every byte. Without a CR, a long line keeps its first
    /// bytes.
    #[test]
    fn a_long_redrawn_line_keeps_its_last_redraw() {
        let mut line = Vec::new();
        for i in 0..200 {
            line.extend(format!("progress {i:3}%\r").as_bytes());
        }
        line.extend(b"done: 200 files\r\nnext\n");
        for chunk in [1, 2, 7, 15, 16, 64, line.len()] {
            let mut f = Framer::with_max_line(5, 64);
            let mut out = Vec::new();
            for c in line.chunks(chunk) {
                out.extend(f.push(c));
            }
            assert_eq!(
                lines(&out),
                ["done: 200 files", "next"],
                "chunks of {chunk}"
            );
            let first_end = 5 + line.len() as u64 - b"next\n".len() as u64;
            assert_eq!((out[0].start, out[0].end), (5, first_end));
            assert_eq!(f.offset(), 5 + line.len() as u64);
        }

        let mut f = Framer::with_max_line(0, 4);
        let out = f.push(b"abcdefgh\r\n");
        assert_eq!(lines(&out), ["abcd"]);
        assert_eq!(out[0].end, 10);
    }

    /// The marker line for a skipped line of `len` bytes as a filtered
    /// `babysit log` sends it, LF included.
    fn marker_line(len: u64) -> Vec<u8> {
        let mut m = skip_marker(len);
        m.push(b'\n');
        m
    }

    #[test]
    fn markers_parse_only_whole() {
        assert_eq!(skip_marker(42), b"\x1b_babysit-skip:42\x1b\\");
        assert_eq!(parse_skip_marker(&skip_marker(42)), Some(42));
        assert_eq!(parse_skip_marker(&skip_marker(1)), Some(1));
        assert_eq!(parse_skip_marker(&skip_marker(0)), None);
        assert_eq!(parse_skip_marker(b"\x1b_babysit-skip:\x1b\\"), None);
        assert_eq!(parse_skip_marker(b"\x1b_babysit-skip:4x\x1b\\"), None);
        assert_eq!(parse_skip_marker(b"\x1b_babysit-skip:4\x1b\\ "), None);
        assert_eq!(parse_skip_marker(b" \x1b_babysit-skip:4\x1b\\"), None);
        assert_eq!(
            parse_skip_marker(b"\x1b_babysit-skip:99999999999999999999999\x1b\\"),
            None
        );
    }

    /// A marker is a frame over the line it stands for, and the offsets
    /// after it are those of the original output, however the bytes come.
    #[test]
    fn markers_stand_for_the_lines_they_replace() {
        // Original: "a\n" (2), a skipped 1000-byte line, "b\r\n" (3), a
        // skipped 7-byte line, then a partial "cd".
        let mut input = b"a\n".to_vec();
        input.extend(marker_line(1000));
        input.extend(b"b\r\n");
        input.extend(marker_line(7));
        input.extend(b"cd");
        for chunk in [1, 2, 3, 5, 7, input.len()] {
            let mut f = Framer::with_markers(10);
            let mut out = Vec::new();
            for c in input.chunks(chunk) {
                out.extend(f.push(c));
            }
            let spans: Vec<(u64, u64, bool)> =
                out.iter().map(|f| (f.start, f.end, f.marker)).collect();
            assert_eq!(
                spans,
                [
                    (10, 12, false),
                    (12, 1012, true),
                    (1012, 1015, false),
                    (1015, 1022, true)
                ],
                "chunks of {chunk}"
            );
            assert_eq!(out[0].bytes, b"a");
            assert_eq!(out[1].bytes, skip_marker(1000));
            assert_eq!(out[2].bytes, b"b");
            assert_eq!(f.committed(), 1022);
            assert_eq!(f.offset(), 1024, "chunks of {chunk}");
            assert_eq!(f.pending(), b"cd");
        }

        // Without markers, a marker is a line like any other.
        let mut f = Framer::new(0);
        let out = f.push(&marker_line(1000));
        assert!(!out[0].marker);
        assert_eq!(f.offset(), marker_line(1000).len() as u64);
    }

    /// A partial line that may be a marker is not counted, so a stream
    /// resumed at the offset starts at the line's start; resync drops it.
    #[test]
    fn a_partial_marker_is_read_again() {
        let mut f = Framer::with_markers(0);
        let marker = marker_line(500);
        assert_eq!(f.push(b"x\n").len(), 1);
        assert!(f.push(&marker[..5]).is_empty());
        assert_eq!(f.offset(), 2, "inside a marker");
        assert_eq!(f.committed(), 2);
        f.resync();
        assert!(f.pending().is_empty());
        // The resumed stream from offset 2 sends the marker whole.
        let out = f.push(&marker);
        assert_eq!((out[0].start, out[0].end, out[0].marker), (2, 502, true));
        assert_eq!(f.offset(), 502);

        // A partial line that does not start with ESC counts and stays.
        assert!(f.push(b"{\"a\"").is_empty());
        assert_eq!(f.offset(), 506);
        f.resync();
        assert_eq!(f.pending(), b"{\"a\"");
        assert_eq!(f.offset(), 506);

        // A line that starts with ESC but is no marker is a line.
        let mut f = Framer::with_markers(0);
        let out = f.push(b"\x1b[1mbold\n");
        assert!(!out[0].marker);
        assert_eq!(f.offset(), 9);
    }

    #[test]
    fn empty_lines_are_frames() {
        let mut f = Framer::new(0);
        let out = f.push(b"\n\r\n");
        assert_eq!(lines(&out), vec!["", ""]);
        assert_eq!(f.offset(), 3);
    }
}

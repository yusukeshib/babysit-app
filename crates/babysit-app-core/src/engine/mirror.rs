//! Mirrors: the sources of the transcripts of the sessions opened last,
//! kept in the store ([`super::store`], its `mirrors/` directory and
//! `mirrors.json`), so that a session opened again shows its transcript at
//! once, also after the app was ended, and reads on from where it stopped.
//!
//! A mirror keeps what a transcript was built from, never the transcript
//! itself: it is rebuilt through the reducer, so a reducer that changed
//! (a newer app) reads mirrors written by an older one.
//!
//! - **A deck session** that runs: as a read-only transcript (below), the
//!   output's lines it was built from (its window, then every line read
//!   after it) that its [`History`] keeps, each with its offsets, and
//!   where that output starts; also
//!   the dialogs added apart from the output (those found before its
//!   window, those kept from an earlier visit), each where it was added,
//!   and the offset the transcript covers after them: the driver resumes
//!   there ([`crate::agent::run_attached`] with its offset), so nothing is skipped or
//!   applied twice. The output is the only source: nothing comes from pi
//!   but what it printed. Written once the dialogs found before the window
//!   were added (as [`super::cache`] keeps a transcript only then: a
//!   resumed transcript never reads the output before its offset). A new
//!   window (the session restarted, or the output ran more than
//!   `MAX_CATCH_UP` of pi's driver past the offset) starts the mirror
//!   anew. A session that ended drops it (it opens as a replay).
//! - **A read-only transcript** (`pi_rpc`, a deck session that ended, and
//!   every Claude session, which has no attachment offsets):
//!   where its output starts and every line read from there that its
//!   [`History`] keeps, with the offsets of each. Its replay reads on from
//!   the end of the last line ([`crate::tail::run_tail`]'s `resume`), or,
//!   more than [`crate::tail::RESUME_MAX_BYTES`] behind, reads the end of
//!   the output as a first open does, showing the mirror's transcript
//!   until that replay has caught up.
//!
//! **Bounded as its history is.** A line the history does not keep (see
//! [`History::push_line`]) is not recorded. Lines the history drops after
//! they were recorded (the `message_update` lines of a message that
//! ended) stay in the file until it holds more than twice the history's
//! bytes of lines ([`Recorder::outgrew`]): then it is written anew from
//! the history. So is it when the first lines went for the history's
//! bound ([`super::open::HISTORY_MAX_BYTES`]). Loading earlier output
//! writes it anew only when it lacks some of the history's newest
//! [`HISTORY_CUT_BYTES`] of lines, and then with those only
//! ([`Recorder::prepended`]): scrolling up does not rewrite the whole
//! mirror at each step, and earlier output loaded past that is read
//! again after the session is opened again.
//!
//! Both are rebuilt as their transcript was built: the lines kept in a
//! [`History`] (so loading earlier output works again) and applied with
//! their offsets' keys, the dialogs where they were added.
//!
//! Left out: notices (the connection's, the commands'), which belong to
//! one visit, and a process's Log. Besides the sources, a mirror keeps when
//! the app first saw each pending dialog (its expiry, by the app's clock:
//! not in the output), and the index keeps when the session's connection
//! was last known to work: a transcript opened from its mirror says how old
//! it is (`$.session.stale_text`) until its connection works.
//!
//! One file per session (named by a hash of its host and id, which its
//! first record names), of records, each with its length and a checksum:
//! the first record (the session, its start and the mirror's kind) and the
//! sources up to then are written as a new file (through a file beside it,
//! renamed over it once complete), and what follows is appended. iOS ends
//! an app without notice, possibly in the middle of an append: a record cut
//! off (or not written whole) fails its length or checksum, and it and
//! everything after it is dropped when the file is read; a deck mirror is
//! also read only up to its last offset, so lines applied after it are not
//! taken as covered. The next append cuts the file there first.
//!
//! A mirror is used only for the session's same start (its list row's
//! `started_at`, stored in the mirror): another start is another output,
//! and the mirror is dropped. The engine thread only serializes; the
//! store's writer thread writes. Mirrors grow only while their session is
//! open (none is followed in the background), and nothing is ever written
//! to a session for them.
//!
//! **Limits**: at most [`MAX_MIRRORS`] sessions and [`MAX_BYTES`] in all,
//! the least recently opened dropped first; the open session's never is.
//! A write that fails drops the mirrors it was for (the store tells once).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::Engine;
use super::open::{HISTORY_CUT_BYTES, History, HistorySource, replay_from};
use super::stale::Seen;
use super::store::{dialog_value, parse_dialog};
use crate::agent::{AgentId, DialogScan, OpenDialog};
use crate::transcript::Transcript;
use crate::transport::SessionRef;
use crate::update::{Update, line_source};

/// The most sessions mirrored.
pub(super) const MAX_MIRRORS: usize = 20;
/// The most bytes of mirrors in all.
pub(super) const MAX_BYTES: u64 = 200 * 1024 * 1024;
/// The directory of the mirror files, in the store.
pub(super) const DIR: &str = "mirrors";
/// The index (sessions, least recently opened first), in the store.
pub(super) const INDEX_FILE: &str = "mirrors.json";

/// What a mirror is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// A deck session that runs: lines, dialogs, offsets.
    Deck,
    /// A read-only transcript: lines with their offsets.
    Replay,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Deck => "deck",
            Kind::Replay => "replay",
        }
    }
}

// -- Records -------------------------------------------------------------

/// A record's kind: its first byte. (2 to 4 held a deck session's
/// `get_messages` snapshot and the lines applied to it, in mirrors of
/// earlier versions: unknown now, so such a mirror is not read, and
/// dropped.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tag {
    /// JSON: `format` ([`FORMAT`]), `host`, `id`, `started_at`, `kind`,
    /// `from` (where the transcript's output starts).
    Header = 1,
    /// JSON: dialogs added apart from the output.
    Dialogs = 5,
    /// JSON: `[request id, expiry]` pairs.
    Stamps = 6,
    /// The offset a deck transcript covers (8 bytes).
    Offset = 7,
    /// A line of the output: its start and end (8 bytes each), then its
    /// bytes.
    Frame = 8,
}

impl Tag {
    fn from_byte(b: u8) -> Option<Self> {
        Some(match b {
            1 => Tag::Header,
            5 => Tag::Dialogs,
            6 => Tag::Stamps,
            7 => Tag::Offset,
            8 => Tag::Frame,
            _ => return None,
        })
    }
}

/// The header's `format`: a mirror of another one (or without one) is not
/// read, and dropped. 2: the windows of app versions before it could say
/// that the output started at 0 when it started later (babysit's
/// `--last-kept` counted the unfinished last line, the app did not), and
/// such a mirror kept saying so: earlier output never loaded. 3: the same
/// for the CR of each line (lines ending with CR LF, as a pi session's
/// do): babysit counted it, the app did not.
const FORMAT: u64 = 3;

/// Bytes around a record's payload: its tag, length (8) and checksum (4).
const RECORD_OVERHEAD: usize = 1 + 8 + 4;

/// FNV-1a (32 bits) of `parts`: a record's checksum.
fn checksum(parts: &[&[u8]]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for part in parts {
        for b in *part {
            h ^= u32::from(*b);
            h = h.wrapping_mul(0x0100_0193);
        }
    }
    h
}

/// Appends a record to `out`.
fn put(out: &mut Vec<u8>, tag: Tag, payload: &[u8]) {
    let len = (payload.len() as u64).to_le_bytes();
    out.reserve(payload.len() + RECORD_OVERHEAD);
    out.push(tag as u8);
    out.extend_from_slice(&len);
    out.extend_from_slice(payload);
    out.extend_from_slice(&checksum(&[&[tag as u8], &len, payload]).to_le_bytes());
}

fn put_json(out: &mut Vec<u8>, tag: Tag, v: &Value) {
    put(out, tag, &serde_json::to_vec(v).expect("serializable"));
}

fn put_u64(out: &mut Vec<u8>, tag: Tag, n: u64) {
    put(out, tag, &n.to_le_bytes());
}

/// A record read from a file, and where it ends in it.
struct Rec<'a> {
    tag: Tag,
    payload: &'a [u8],
    end: usize,
}

/// The records of `bytes`, up to the first that is cut off, not whole or
/// unknown (and none after it).
fn records(bytes: &[u8]) -> Vec<Rec<'_>> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(rest) = bytes.get(at..) {
        let Some((&tag_byte, rest)) = rest.split_first() else {
            break;
        };
        let Some(tag) = Tag::from_byte(tag_byte) else {
            break;
        };
        let Some(len) = rest.get(..8) else { break };
        let n = u64::from_le_bytes(len.try_into().expect("8 bytes"));
        let Ok(n) = usize::try_from(n) else { break };
        let Some(payload) = rest.get(8..8usize.saturating_add(n)) else {
            break;
        };
        let Some(check) = rest.get(8 + n..8 + n + 4) else {
            break;
        };
        let check = u32::from_le_bytes(check.try_into().expect("4 bytes"));
        if check != checksum(&[&[tag_byte], len, payload]) {
            break;
        }
        at += RECORD_OVERHEAD + n;
        out.push(Rec {
            tag,
            payload,
            end: at,
        });
    }
    out
}

fn read_u64(payload: &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(payload.get(..8)?.try_into().ok()?))
}

/// The first record of a mirror.
fn header(session: &SessionRef, started_at: Option<&str>, kind: Kind, from: u64) -> Vec<u8> {
    let mut out = Vec::new();
    put_json(
        &mut out,
        Tag::Header,
        &json!({"format": FORMAT, "host": session.host, "id": session.id,
            "started_at": started_at, "kind": kind.as_str(), "from": from}),
    );
    out
}

/// The file name of `session`'s mirror: a hash of its host and id (FNV-1a,
/// 64 bits), which its header names (a file of another session is not
/// read as this one's).
pub(super) fn file_name(session: &SessionRef) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in session.host.bytes().chain([0]).chain(session.id.bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

// -- Reading ---------------------------------------------------------------

/// A mirror read from its file and rebuilt.
#[derive(Debug)]
pub(super) struct Mirrored {
    /// Its session's start.
    pub(super) started_at: Option<String>,
    /// How many bytes of the file it was read from: the rest (a record cut
    /// off) is cut when the file is appended to.
    pub(super) len: u64,
    pub(super) source: Source,
}

/// The transcript rebuilt from a mirror, and where it goes on.
#[derive(Debug)]
pub(super) enum Source {
    Deck {
        transcript: Transcript,
        /// What it was built from (to load earlier output).
        history: History,
        /// Where its output starts.
        from: u64,
        /// Every line before it is applied, none after.
        offset: u64,
    },
    Replay {
        transcript: Transcript,
        history: History,
        /// Where its output starts.
        from: u64,
        /// The end of its last line.
        end: u64,
    },
}

/// Reads the mirror of `session` of `kind` from `bytes` (a file's), and
/// rebuilds its transcript, whose lines are of `agent`'s format (the
/// session's agent, from its row). `None` when it is not one: of another
/// [`FORMAT`], not this session's, another kind, or without what it needs
/// (a deck mirror's offset, a replay's lines).
pub(super) fn read(
    bytes: &[u8],
    session: &SessionRef,
    kind: Kind,
    agent: AgentId,
) -> Option<Mirrored> {
    let recs = records(bytes);
    let (first, rest) = recs.split_first()?;
    if first.tag != Tag::Header {
        return None;
    }
    let h: Value = serde_json::from_slice(first.payload).ok()?;
    if h.get("format")?.as_u64()? != FORMAT
        || h.get("host")?.as_str()? != session.host
        || h.get("id")?.as_str()? != session.id
        || h.get("kind")?.as_str()? != kind.as_str()
    {
        return None;
    }
    let started_at = match h.get("started_at")? {
        Value::Null => None,
        v => Some(v.as_str()?.to_owned()),
    };
    let from = h.get("from")?.as_u64()?;
    let mut stamps: HashMap<String, u64> = HashMap::new();
    // A deck mirror is read up to its last offset: the lines after it are
    // not covered.
    let rest = match kind {
        Kind::Deck => &rest[..=rest.iter().rposition(|r| r.tag == Tag::Offset)?],
        Kind::Replay => rest,
    };
    // Rebuilt as it was built: each line kept and applied with the key of
    // its offset, each dialog where it was added.
    let mut history = History::starting_at(from);
    let mut t = replay_from(from, agent);
    let mut offset = None;
    let mut end = None;
    for r in rest {
        match (r.tag, kind) {
            (Tag::Frame, _) => {
                let start = read_u64(r.payload)?;
                let line_end = read_u64(r.payload.get(8..)?)?;
                let bytes = r.payload.get(16..)?;
                let line = agent.parse(bytes);
                let _ = history.push_line(bytes, start, line_end, line.keep(kind == Kind::Deck));
                t.set_source(line_source(start));
                line.apply(&mut t);
                end = Some(line_end);
            }
            (Tag::Dialogs, Kind::Deck) => {
                let open = parse_dialogs(r.payload)?;
                let scan = DialogScan {
                    open: open.clone(),
                    ..DialogScan::default()
                };
                history.push_other(t.source(), Update::Dialogs(scan));
                t.add_open_dialogs(&open);
            }
            (Tag::Stamps, _) => stamps.extend(parse_stamps(r.payload)?),
            (Tag::Offset, Kind::Deck) => offset = Some(read_u64(r.payload)?),
            _ => return None,
        }
    }
    let len = rest.last().map_or(first.end, |r| r.end);
    let source = match kind {
        Kind::Deck => Source::Deck {
            transcript: t,
            history,
            from,
            offset: offset?,
        },
        Kind::Replay => Source::Replay {
            transcript: t,
            history,
            from,
            end: end?,
        },
    };
    let mut source = source;
    let t = match &mut source {
        Source::Deck { transcript, .. } | Source::Replay { transcript, .. } => transcript,
    };
    let stamps: HashMap<&str, u64> = stamps.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    t.restore_dialog_stamps(&stamps);
    Some(Mirrored {
        started_at,
        len: len as u64,
        source,
    })
}

fn parse_dialogs(payload: &[u8]) -> Option<Vec<OpenDialog>> {
    let v: Value = serde_json::from_slice(payload).ok()?;
    v.as_array()?.iter().map(parse_dialog).collect()
}

fn parse_stamps(payload: &[u8]) -> Option<Vec<(String, u64)>> {
    let v: Value = serde_json::from_slice(payload).ok()?;
    v.as_array()?
        .iter()
        .map(|p| Some((p.get(0)?.as_str()?.to_owned(), p.get(1)?.as_u64()?)))
        .collect()
}

// -- The index and the recorder ---------------------------------------------

/// A mirror the index names.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Entry {
    pub(super) session: SessionRef,
    /// When its connection was last known to work (seconds since the
    /// epoch).
    pub(super) seen: Option<u64>,
    /// The file's length, once what was handed to the writer is written.
    pub(super) bytes: u64,
}

/// What the writer does to a mirror file (in [`DIR`]).
#[derive(Debug)]
pub(super) enum Op {
    /// Replaces the file with `bytes` (through a file beside it).
    Write {
        name: String,
        bytes: Vec<u8>,
    },
    /// Appends `bytes` at `at`: the file is cut there first (a record cut
    /// off when the app ended), and fails when it is shorter.
    Append {
        name: String,
        at: u64,
        bytes: Vec<u8>,
    },
    Remove {
        name: String,
    },
}

impl Op {
    /// The file it changes.
    fn name(&self) -> &str {
        match self {
            Op::Write { name, .. } | Op::Append { name, .. } | Op::Remove { name } => name,
        }
    }

    /// The file it writes (not one it removes).
    pub(super) fn written(&self) -> Option<&str> {
        match self {
            Op::Write { name, .. } | Op::Append { name, .. } => Some(name),
            Op::Remove { .. } => None,
        }
    }
}

/// The engine's mirrors: the index and the open session's recorder.
#[derive(Debug, Default)]
pub(super) struct Mirrors {
    /// The mirrors kept, least recently opened first.
    pub(super) entries: Vec<Entry>,
    /// Records the open session's sources.
    pub(super) rec: Option<Recorder>,
    /// File operations for the writer.
    ops: Vec<Op>,
    /// How many operations sent to the writer each file has that are not
    /// done yet.
    unwritten: HashMap<String, usize>,
}

/// Records the open session's sources into its mirror.
#[derive(Debug)]
pub(super) struct Recorder {
    pub(super) session: SessionRef,
    started_at: Option<String>,
    kind: Kind,
    state: RecState,
    /// Records not handed to the writer yet.
    pending: Vec<u8>,
    /// The dialogs whose expiry was recorded.
    stamped: HashSet<String>,
    /// The offset recorded last (a deck mirror's).
    offset: Option<u64>,
    /// Where the output of the mirror being written starts (its header's
    /// `from`), when known: from there on it holds every line its history
    /// kept (see [`Self::prepended`]).
    from: Option<u64>,
}

/// How many bytes more than twice its history's lines a mirror may hold
/// before it is written anew ([`Recorder::outgrew`]).
const OUTGROWN_SLACK: u64 = 256 * 1024;

#[derive(Debug)]
enum RecState {
    /// Nothing is recorded: a deck mirror until the next window, a
    /// replay's until it starts reading.
    Off,
    /// A deck session starts (again) from a window: nothing is recorded
    /// until it comes.
    Prelude,
    /// A new file of `base` and `pending`, written whole once `ready` (a
    /// deck mirror: once the dialogs before its window were added).
    New { base: Vec<u8>, ready: bool },
    /// The file holds `len` bytes; `pending` is appended to it.
    Appending { len: u64 },
}

impl Recorder {
    /// A recorder of `session`'s mirror of `kind`: appending to a file of
    /// `len` bytes whose output starts at `from` (when known), or (`None`)
    /// a deck session that starts from a window, or a replay that has not
    /// started reading.
    pub(super) fn new(
        session: SessionRef,
        started_at: Option<String>,
        kind: Kind,
        len: Option<u64>,
        from: Option<u64>,
    ) -> Self {
        let state = match (len, kind) {
            (Some(len), _) => RecState::Appending { len },
            (None, Kind::Deck) => RecState::Prelude,
            (None, Kind::Replay) => RecState::Off,
        };
        Self {
            session,
            started_at,
            kind,
            state,
            pending: Vec::new(),
            stamped: HashSet::new(),
            offset: None,
            from: len.and(from),
        }
    }

    /// A deck recorder that records nothing until the next window (a
    /// kept transcript whose mirror is gone).
    pub(super) fn off(session: SessionRef, started_at: Option<String>) -> Self {
        Self {
            state: RecState::Off,
            ..Self::new(session, started_at, Kind::Deck, None, None)
        }
    }

    /// A deck session starts over from a window.
    pub(super) fn connecting(&mut self) {
        if self.kind == Kind::Deck {
            self.state = RecState::Prelude;
            self.pending.clear();
        }
    }

    /// The deck transcript starts with its window (the output from
    /// `from`), whose lines `history` kept: a new mirror of them, written
    /// once the dialogs before them were added ([`Self::dialogs`]).
    pub(super) fn window(&mut self, history: &History, from: u64) {
        if self.kind != Kind::Deck {
            return;
        }
        let (base, _) = self.base(history, from);
        self.pending.clear();
        self.state = RecState::New { base, ready: false };
        self.stamped.clear();
        self.offset = None;
        self.from = Some(from);
    }

    /// A new file's first records: the header (its output from `from`),
    /// then what `history` keeps (see [`History::sources`]) but the lines
    /// that start before `from`; and whether it has a line.
    fn base(&self, history: &History, from: u64) -> (Vec<u8>, bool) {
        let mut base = header(&self.session, self.started_at.as_deref(), self.kind, from);
        let mut lines = false;
        for source in history.sources() {
            match source {
                HistorySource::Line(_, start, _) if start < from => {}
                HistorySource::Line(bytes, start, end) => {
                    put(&mut base, Tag::Frame, &frame_payload(bytes, start, end));
                    lines = true;
                }
                HistorySource::Dialogs(dialogs) if self.kind == Kind::Deck => {
                    let v = Value::from(dialogs.iter().map(dialog_value).collect::<Vec<_>>());
                    put_json(&mut base, Tag::Dialogs, &v);
                }
                HistorySource::Dialogs(_) => {}
            }
        }
        (base, lines)
    }

    /// Dialogs were added to the deck transcript apart from its lines (the
    /// scan before its window, or kept ones): a new mirror is complete.
    pub(super) fn dialogs(&mut self, dialogs: &[OpenDialog]) {
        if self.kind != Kind::Deck || matches!(self.state, RecState::Off | RecState::Prelude) {
            return;
        }
        if !dialogs.is_empty() {
            let v = Value::from(dialogs.iter().map(dialog_value).collect::<Vec<_>>());
            put_json(&mut self.pending, Tag::Dialogs, &v);
        }
        if let RecState::New { ready, .. } = &mut self.state {
            *ready = true;
        }
    }

    /// A replay started reading at `start`, where its transcript does not
    /// go on (a first open, or too far behind its mirror): a new mirror,
    /// written once it has a line (to read on after).
    pub(super) fn tail(&mut self, start: u64) {
        if self.kind != Kind::Replay {
            return;
        }
        let base = header(
            &self.session,
            self.started_at.as_deref(),
            Kind::Replay,
            start,
        );
        self.pending.clear();
        self.stamped.clear();
        self.state = RecState::New { base, ready: false };
        self.from = Some(start);
    }

    /// A line applied to the transcript (and kept in its history, see
    /// [`History::push_line`]), from `start` to `end`. A replay's new
    /// mirror is written once it has one (to read on after).
    pub(super) fn frame(&mut self, bytes: &[u8], start: u64, end: u64) {
        if matches!(self.state, RecState::Off | RecState::Prelude) {
            return;
        }
        put(
            &mut self.pending,
            Tag::Frame,
            &frame_payload(bytes, start, end),
        );
        if let (Kind::Replay, RecState::New { ready, .. }) = (self.kind, &mut self.state) {
            *ready = true;
        }
    }

    /// The transcript's `history`, whose output starts at `from` now, was
    /// cut (the first lines went for the bound) or the mirror outgrew it
    /// ([`Self::outgrew`]): a new mirror of what it holds. A deck mirror
    /// is written as soon as the one it replaces would have been (once
    /// the dialogs before its window were added); one that records
    /// nothing (until its next window) stays so. A replay's is written
    /// once it has a line, also when it recorded nothing since a write
    /// failed: it reads on after its last line.
    pub(super) fn rebase(&mut self, history: &History, from: u64) {
        let ready = match (&self.state, self.kind) {
            (RecState::Off | RecState::Prelude, Kind::Deck) => return,
            (RecState::New { ready, .. }, Kind::Deck) => *ready,
            (RecState::Appending { .. }, Kind::Deck) => true,
            (_, Kind::Replay) => false,
        };
        let (base, lines) = self.base(history, from);
        self.pending.clear();
        self.stamped.clear();
        self.offset = None;
        self.from = Some(from);
        let ready = ready || (self.kind == Kind::Replay && lines);
        self.state = RecState::New { base, ready };
    }

    /// Earlier output was put in front of the transcript's `history`,
    /// whose output starts at `from` now: the mirror keeps the newest
    /// lines, at most [`HISTORY_CUT_BYTES`] of them (one line at least),
    /// as a history read from it holds after it was cut back for the
    /// bound. When it holds every one of them already (it starts at or
    /// before the first), it stays as it is (nothing is written);
    /// otherwise it is written anew from them ([`Self::rebase`]), its
    /// output starting at the first. So scrolling up past what the
    /// mirror keeps writes nothing more, and a transcript read from it
    /// (after a restart, when nothing loaded counts for the bound) is not
    /// cut at its next line.
    pub(super) fn prepended(&mut self, history: &History, from: u64) {
        let start = history.newest_start(HISTORY_CUT_BYTES).unwrap_or(from);
        let recording = matches!(
            self.state,
            RecState::New { .. } | RecState::Appending { .. }
        );
        if recording && self.from.is_some_and(|f| f <= start) {
            return;
        }
        self.rebase(history, start);
    }

    /// The mirror (what was handed to the writer, and what was not yet)
    /// holds more than twice the bytes of lines `history` holds, and more
    /// than [`OUTGROWN_SLACK`] beyond: lines the history dropped since
    /// they were recorded (the `message_update` lines of messages that
    /// ended, see [`History`]). Written anew from it then
    /// ([`Self::rebase`]), so the mirror stays bounded as its history is.
    pub(super) fn outgrew(&self, history: &History) -> bool {
        let file = match &self.state {
            RecState::Off | RecState::Prelude => return false,
            RecState::New { base, .. } => base.len() as u64,
            RecState::Appending { len } => *len,
        };
        let lines = history.bytes.len() as u64;
        file + self.pending.len() as u64 > lines.saturating_mul(2) + OUTGROWN_SLACK
    }

    /// Something to hand to the writer.
    pub(super) fn has_news(&self, offset: u64) -> bool {
        match &self.state {
            RecState::Off | RecState::Prelude => false,
            RecState::New { ready, .. } => *ready,
            RecState::Appending { .. } => {
                !self.pending.is_empty() || (self.kind == Kind::Deck && self.offset != Some(offset))
            }
        }
    }

    /// What to hand to the writer now, with the expiry of the dialogs of
    /// `transcript` not recorded yet and (a deck mirror) the offset
    /// `offset` it covers; and the file's length after it. `None` when
    /// nothing is due.
    fn take(&mut self, transcript: &Transcript, offset: u64) -> Option<(Op, u64)> {
        if !self.has_news(offset) {
            return None;
        }
        let stamps: Vec<(&str, u64)> = transcript
            .dialog_stamps()
            .into_iter()
            .filter(|(id, _)| !self.stamped.contains(*id))
            .collect();
        if !stamps.is_empty() {
            let mut stamps = stamps;
            stamps.sort_unstable();
            let v = Value::from(
                stamps
                    .iter()
                    .map(|(id, at)| json!([id, at]))
                    .collect::<Vec<_>>(),
            );
            put_json(&mut self.pending, Tag::Stamps, &v);
            self.stamped
                .extend(stamps.iter().map(|(id, _)| (*id).to_owned()));
        }
        if self.kind == Kind::Deck {
            put_u64(&mut self.pending, Tag::Offset, offset);
            self.offset = Some(offset);
        }
        let name = file_name(&self.session);
        let pending = std::mem::take(&mut self.pending);
        match std::mem::replace(&mut self.state, RecState::Off) {
            RecState::New { mut base, .. } => {
                base.extend_from_slice(&pending);
                let len = base.len() as u64;
                self.state = RecState::Appending { len };
                Some((Op::Write { name, bytes: base }, len))
            }
            RecState::Appending { len } => {
                let at = len;
                let len = at + pending.len() as u64;
                self.state = RecState::Appending { len };
                Some((
                    Op::Append {
                        name,
                        at,
                        bytes: pending,
                    },
                    len,
                ))
            }
            RecState::Off | RecState::Prelude => unreachable!("nothing is due"),
        }
    }
}

fn frame_payload(bytes: &[u8], start: u64, end: u64) -> Vec<u8> {
    let mut payload = Vec::with_capacity(16 + bytes.len());
    payload.extend_from_slice(&start.to_le_bytes());
    payload.extend_from_slice(&end.to_le_bytes());
    payload.extend_from_slice(bytes);
    payload
}

/// The positions in `entries` (least recently opened first) to drop so
/// that at most `max_count` of them, of at most `max_bytes` in all, are
/// left, the least recently opened first; `open`'s is never dropped.
pub(super) fn evicted(
    entries: &[Entry],
    open: Option<&SessionRef>,
    max_count: usize,
    max_bytes: u64,
) -> Vec<usize> {
    let mut count = entries.len();
    let mut bytes: u64 = entries.iter().map(|e| e.bytes).sum();
    let mut out = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        if count <= max_count && bytes <= max_bytes {
            break;
        }
        if Some(&e.session) == open {
            continue;
        }
        out.push(i);
        count -= 1;
        bytes -= e.bytes;
    }
    out
}

impl Mirrors {
    fn position(&self, session: &SessionRef) -> Option<usize> {
        self.entries.iter().position(|e| e.session == *session)
    }

    pub(super) fn entry(&self, session: &SessionRef) -> Option<&Entry> {
        self.entries.iter().find(|e| e.session == *session)
    }

    /// `session` was opened: its mirror is the most recently opened one.
    fn touch(&mut self, session: &SessionRef) {
        if let Some(i) = self.position(session) {
            let e = self.entries.remove(i);
            self.entries.push(e);
        }
    }

    /// Drops `session`'s mirror (and its file).
    fn drop_mirror(&mut self, session: &SessionRef) {
        if let Some(i) = self.position(session) {
            self.entries.remove(i);
            self.ops.push(Op::Remove {
                name: file_name(session),
            });
        }
    }

    /// The index as `mirrors.json` keeps it.
    fn index_bytes(&self) -> Vec<u8> {
        let mirrors: Vec<Value> = self
            .entries
            .iter()
            .map(|e| {
                json!({"host": e.session.host, "id": e.session.id, "seen": e.seen,
                    "bytes": e.bytes})
            })
            .collect();
        serde_json::to_vec(&json!({ "mirrors": mirrors })).expect("serializable")
    }
}

impl Engine {
    /// The directory of the mirror files, when a store is kept.
    fn mirror_dir(&self) -> Option<PathBuf> {
        self.store.dir().map(|d| d.join(DIR))
    }

    /// Takes in the stored index (`mirrors.json`): the mirrors whose file
    /// is there, as long as it is; files it does not name (written before
    /// the index, or left over) are removed.
    pub(super) fn restore_mirrors(&mut self, index: Option<&Value>) {
        let Some(dir) = self.mirror_dir() else { return };
        let mut entries: Vec<Entry> = Vec::new();
        for m in index
            .and_then(|v| v.get("mirrors"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (Some(host), Some(id)) = (
                m.get("host").and_then(Value::as_str),
                m.get("id").and_then(Value::as_str),
            ) else {
                continue;
            };
            let session = SessionRef::new(host, id);
            let Ok(meta) = std::fs::metadata(dir.join(file_name(&session))) else {
                continue;
            };
            entries.retain(|e| file_name(&e.session) != file_name(&session));
            entries.push(Entry {
                session,
                seen: m.get("seen").and_then(Value::as_u64),
                bytes: meta.len(),
            });
        }
        let named: HashSet<String> = entries.iter().map(|e| file_name(&e.session)).collect();
        for f in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            if !named.contains(&name) {
                self.mirrors.ops.push(Op::Remove { name });
            }
        }
        self.mirrors.entries = entries;
        self.evict_mirrors();
        if !self.mirrors.ops.is_empty() {
            self.store_touched();
        }
    }

    /// Reads `session`'s mirror of `kind` for its start `started_at` (its
    /// lines of `agent`'s format), and rebuilds its transcript (the dialogs the app answered shown so, and
    /// the expiry of the dialogs kept waiting); the mirror is the most
    /// recently opened one now. One that cannot be read, of another kind
    /// (a deck session that ended) or of another start is dropped. Read on
    /// the engine thread: one file, as large as the transcript it shows,
    /// whose parsing costs what applying its lines live did
    /// (the driver parses on this thread too).
    pub(super) fn load_mirror(
        &mut self,
        session: &SessionRef,
        kind: Kind,
        agent: AgentId,
        started_at: Option<&str>,
    ) -> Option<(Mirrored, Seen)> {
        let dir = self.mirror_dir()?;
        let entry = self.mirrors.entry(session)?.clone();
        let name = file_name(session);
        // What was handed to the writer for it (when it was left a moment
        // ago) is on disk first: what is read and appended to then is one
        // mirror.
        if self.mirrors.unwritten.get(&name).is_some_and(|n| *n > 0)
            || self.mirrors.ops.iter().any(|op| op.name() == name)
        {
            self.store_barrier();
        }
        // A write that failed meanwhile dropped it.
        let entry = self.mirrors.entry(session).cloned().unwrap_or(entry);
        let read = std::fs::read(dir.join(&name))
            .ok()
            .and_then(|bytes| read(&bytes, session, kind, agent))
            .filter(|m| m.started_at.as_deref() == started_at);
        let Some(mut m) = read else {
            self.mirrors.drop_mirror(session);
            self.store_touched();
            return None;
        };
        self.mirrors.touch(session);
        if let Some(e) = self.mirrors.entries.last_mut() {
            e.bytes = m.len;
        }
        let t = match &mut m.source {
            Source::Deck { transcript, .. } | Source::Replay { transcript, .. } => transcript,
        };
        if let Some(kept) = self.waiting.get(session) {
            let mut stamps = HashMap::new();
            for d in kept {
                if let Some(at) = d.expires_at {
                    stamps.insert(d.id(), at);
                }
            }
            t.restore_dialog_stamps(&stamps);
        }
        for d in t.pending_dialogs() {
            if let Some((id, response)) = self.answered.get_key_value(d.id()) {
                t.extension_ui_responded(id, response);
            }
        }
        Some((m, Seen::stored(entry.seen)))
    }

    /// `session` opened: its mirror (if any) is the most recently opened
    /// one, and `rec` records its sources (none without a store).
    pub(super) fn mirror_opened(&mut self, session: &SessionRef, rec: Option<Recorder>) {
        if self.store.dir().is_none() {
            return;
        }
        self.mirrors.touch(session);
        self.mirrors.rec = rec;
    }

    /// The length of `session`'s mirror file, when it has one.
    pub(super) fn mirror_len(&self, session: &SessionRef) -> Option<u64> {
        self.mirrors.entry(session).map(|e| e.bytes)
    }

    /// The open session ended (a deck session: it opens as a replay now):
    /// its mirror goes.
    pub(super) fn drop_open_mirror(&mut self, session: &SessionRef) {
        self.mirrors.rec = None;
        self.mirrors.drop_mirror(session);
        self.store_touched();
    }

    /// The open session is about to be replaced: what its recorder holds
    /// is handed to the writer, with when its connection was last known to
    /// work.
    pub(super) fn mirror_left(&mut self) {
        self.take_open_mirror(true);
        self.mirrors.rec = None;
        if !self.mirrors.ops.is_empty() {
            self.store_touched();
        }
    }

    /// Hands what the open session's recorder holds to the writer, with
    /// when its connection was last known to work (only with records,
    /// unless `seen`: the index is not written again for that alone).
    fn take_open_mirror(&mut self, seen: bool) {
        let (Some(rec), Some(open)) = (self.mirrors.rec.as_mut(), self.open.as_ref()) else {
            return;
        };
        if rec.session != open.session {
            return;
        }
        let taken = rec.take(&open.transcript, open.conn.offset);
        let session = rec.session.clone();
        let at = open.seen.at();
        let Some((op, len)) = taken else {
            if seen && let Some(i) = self.mirrors.position(&session) {
                self.mirrors.entries[i].seen = at;
            }
            return;
        };
        self.mirrors.ops.push(op);
        match self.mirrors.position(&session) {
            Some(i) => {
                let e = &mut self.mirrors.entries[i];
                e.bytes = len;
                e.seen = at;
            }
            None => self.mirrors.entries.push(Entry {
                session,
                seen: at,
                bytes: len,
            }),
        }
        self.evict_mirrors();
    }

    /// Drops the least recently opened mirrors beyond the limits.
    fn evict_mirrors(&mut self) {
        let open = self.current_ref();
        let drop = evicted(&self.mirrors.entries, open.as_ref(), MAX_MIRRORS, MAX_BYTES);
        for i in drop.into_iter().rev() {
            let e = self.mirrors.entries.remove(i);
            self.mirrors.ops.push(Op::Remove {
                name: file_name(&e.session),
            });
        }
    }

    /// The open session's recorder has something to hand to the writer.
    pub(super) fn mirror_has_news(&self) -> bool {
        match (&self.mirrors.rec, &self.open) {
            (Some(rec), Some(open)) => rec.has_news(open.conn.offset),
            _ => false,
        }
    }

    /// What to write of the mirrors now: the file operations, and the index
    /// when it changed since `written` (`all`: everything is written, with
    /// when the open session's connection was last known to work).
    pub(super) fn mirror_ops(
        &mut self,
        all: bool,
        written: Option<&[u8]>,
    ) -> (Vec<Op>, Option<Vec<u8>>) {
        if self.store.dir().is_none() {
            return (Vec::new(), None);
        }
        self.take_open_mirror(all);
        let ops = std::mem::take(&mut self.mirrors.ops);
        let index = self.mirrors.index_bytes();
        let index = (written != Some(index.as_slice())).then_some(index);
        (ops, index)
    }

    /// `ops` go to the writer: their files have operations not done yet
    /// (see [`Self::load_mirror`]). Returns the files.
    pub(super) fn mirrors_sent(&mut self, ops: &[Op]) -> Vec<String> {
        let names: Vec<String> = ops.iter().map(|op| op.name().to_owned()).collect();
        for name in &names {
            *self.mirrors.unwritten.entry(name.clone()).or_default() += 1;
        }
        names
    }

    /// The writer is done with operations on `names` (see
    /// [`Self::mirrors_sent`]).
    pub(super) fn mirrors_written(&mut self, names: &[String]) {
        for name in names {
            if let Some(n) = self.mirrors.unwritten.get_mut(name) {
                *n -= 1;
                if *n == 0 {
                    self.mirrors.unwritten.remove(name);
                }
            }
        }
    }

    /// Writing these mirror files failed: their mirrors are dropped (a
    /// mirror is only a copy), and the open session's records nothing
    /// until its next window or read.
    pub(super) fn mirrors_failed(&mut self, names: &[String]) {
        let failed: Vec<SessionRef> = self
            .mirrors
            .entries
            .iter()
            .filter(|e| names.contains(&file_name(&e.session)))
            .map(|e| e.session.clone())
            .collect();
        for s in &failed {
            self.mirrors.drop_mirror(s);
        }
        if let Some(rec) = self.mirrors.rec.as_mut()
            && names.contains(&file_name(&rec.session))
        {
            rec.state = RecState::Off;
            rec.pending.clear();
        }
    }
}

/// Writes `op` in `dir`; `failed`: files whose last operation failed,
/// which are not appended to until they are written anew (an append to a
/// file left as it was could join a new mirror's records to an old one's).
pub(super) fn write_op(dir: &Path, op: &Op, failed: &mut HashSet<String>) -> Result<(), String> {
    use std::io::{Seek as _, SeekFrom, Write as _};
    let path = |name: &str| dir.join(name);
    let r = match op {
        Op::Write { name, bytes } => {
            let tmp = dir.join(format!("{name}.tmp"));
            let write = || -> std::io::Result<()> {
                std::fs::create_dir_all(dir)?;
                let mut f = std::fs::File::create(&tmp)?;
                f.write_all(bytes)?;
                f.sync_all()?;
                std::fs::rename(&tmp, path(name))
            };
            let r = write();
            if r.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            r.map_err(|e| format!("cannot write {}: {e}", path(name).display()))
        }
        Op::Append { name, at, bytes } => {
            let append = || -> Result<(), String> {
                if failed.contains(name) {
                    return Err(format!("{} was not written", path(name).display()));
                }
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .open(path(name))
                    .map_err(|e| e.to_string())?;
                let len = f.metadata().map_err(|e| e.to_string())?.len();
                if len < *at {
                    return Err(format!("{len} bytes, not {at}"));
                }
                f.set_len(*at).map_err(|e| e.to_string())?;
                f.seek(SeekFrom::Start(*at)).map_err(|e| e.to_string())?;
                f.write_all(bytes).map_err(|e| e.to_string())
            };
            append().map_err(|e| format!("cannot append to {}: {e}", path(name).display()))
        }
        Op::Remove { name } => {
            failed.remove(name);
            return match std::fs::remove_file(path(name)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(format!("cannot remove {}: {e}", path(name).display()))
                }
                _ => Ok(()),
            };
        }
    };
    if let Some(name) = op.written() {
        if r.is_ok() {
            failed.remove(name);
        } else {
            failed.insert(name.to_owned());
            let _ = std::fs::remove_file(path(name));
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::open::apply_frame;
    use crate::framing::Frame;

    fn s(i: usize) -> SessionRef {
        SessionRef::new("local", format!("s{i}"))
    }

    fn entry(i: usize, bytes: u64) -> Entry {
        Entry {
            session: s(i),
            seen: None,
            bytes,
        }
    }

    #[test]
    fn records_cut_off_or_not_whole_are_dropped_with_what_follows() {
        let mut bytes = Vec::new();
        put(&mut bytes, Tag::Stamps, b"one");
        put(&mut bytes, Tag::Stamps, b"two");
        let whole = bytes.len();
        put(&mut bytes, Tag::Stamps, b"three");
        assert_eq!(records(&bytes).len(), 3);
        // Cut anywhere in the last record: the first two are read.
        for cut in whole..bytes.len() {
            let recs = records(&bytes[..cut]);
            assert_eq!(recs.len(), 2, "cut at {cut}");
            assert_eq!(recs[1].payload, b"two");
            assert_eq!(recs[1].end, whole);
        }
        // A byte changed (not written whole): it and what follows go.
        let mut bad = bytes.clone();
        bad[whole - 6] ^= 1;
        assert_eq!(records(&bad).len(), 1);
        // Zeros where a record should be (a file extended but not written).
        let mut zeros = bytes[..whole].to_vec();
        zeros.extend([0; 32]);
        assert_eq!(records(&zeros).len(), 2);
    }

    fn frame(v: Value, start: u64) -> Frame {
        let bytes = v.to_string().into_bytes();
        let end = start + bytes.len() as u64 + 1;
        Frame {
            bytes,
            start,
            end,
            marker: false,
        }
    }

    /// The history of a deck window of `frames` (the output from `from`).
    fn window_history(frames: &[Frame], from: u64) -> History {
        let mut h = History::starting_at(from);
        for f in frames {
            let _ = h.push_line(
                &f.bytes,
                f.start,
                f.end,
                AgentId::Pi.parse(&f.bytes).keep(true),
            );
        }
        h
    }

    /// Applies `f` to `t` as the engine does ([`Update::Frame`]).
    fn apply_to(t: &mut Transcript, f: &Frame) {
        Update::Frame {
            bytes: f.bytes.clone(),
            start: f.start,
            end: f.end,
        }
        .apply_to(t);
    }

    /// A deck mirror rebuilds the transcript its window, lines and dialogs
    /// built, with the history to load earlier output, read up to its last
    /// offset; one of another session or kind is not read, nor one of an
    /// earlier version (a `get_messages` snapshot).
    #[test]
    fn a_deck_mirror_rebuilds_its_transcript_up_to_its_last_offset() {
        let session = s(1);
        let window = vec![
            frame(json!({"type": "agent_start"}), 1000),
            frame(
                json!({"type": "message_end", "message": {"role": "user", "content": "hi"}}),
                1023,
            ),
        ];
        let state = frame(
            json!({"type": "response", "id": "x-1", "command": "get_state",
                "success": true, "data": {"isStreaming": false, "model": {"id": "m"}}}),
            window[1].end,
        );
        let mut rec = Recorder::new(session.clone(), Some("t0".into()), Kind::Deck, None, None);
        rec.connecting();
        rec.frame(b"nothing before the window", 0, 26);
        let mut live = replay_from(1000, AgentId::Pi);
        rec.window(&window_history(&window, 1000), 1000);
        for f in &window {
            apply_to(&mut live, f);
        }
        rec.frame(&state.bytes, state.start, state.end);
        apply_to(&mut live, &state);
        assert!(
            rec.take(&live, state.end).is_none(),
            "not before its dialogs"
        );
        let dialog = OpenDialog {
            record: json!({"type": "extension_ui_request", "id": "q", "method": "confirm",
                "title": "ok?"}),
            in_run: true,
            elapsed: 0,
            expires_at: None,
        };
        rec.dialogs(std::slice::from_ref(&dialog));
        live.add_open_dialogs(std::slice::from_ref(&dialog));
        let (
            Op::Write {
                bytes: mut file, ..
            },
            len,
        ) = rec.take(&live, state.end).unwrap()
        else {
            panic!("a new file");
        };
        assert_eq!(len, file.len() as u64);
        let text = Frame {
            bytes: b"not json {".to_vec(),
            start: state.end,
            end: state.end + 11,
            marker: false,
        };
        rec.frame(&text.bytes, text.start, text.end);
        apply_to(&mut live, &text);
        live.stamp_dialogs(5_000);
        // The offset covers a line left out after it too.
        let (Op::Append { at, bytes, .. }, _) = rec.take(&live, text.end + 40).unwrap() else {
            panic!("an append");
        };
        assert_eq!(at, len);
        file.extend(&bytes);
        let m = read(&file, &session, Kind::Deck, AgentId::Pi).unwrap();
        assert_eq!(m.started_at.as_deref(), Some("t0"));
        assert_eq!(m.len, file.len() as u64);
        let Source::Deck {
            transcript,
            history,
            from,
            offset,
        } = m.source
        else {
            panic!("deck");
        };
        assert_eq!((from, offset), (1000, text.end + 40));
        assert_eq!(transcript, live);
        let lines = |h: &History| {
            h.sources()
                .iter()
                .filter(|s| matches!(s, HistorySource::Line(..)))
                .count()
        };
        assert_eq!(lines(&history), 4);
        assert!(
            history
                .sources()
                .iter()
                .any(|s| matches!(s, HistorySource::Dialogs(d) if d[0].id() == "q"))
        );
        // A line after the last offset (its batch cut off) is not read.
        let mut more = file.clone();
        put(&mut more, Tag::Frame, &frame_payload(b"later", 5000, 5006));
        let m = read(&more, &session, Kind::Deck, AgentId::Pi).unwrap();
        assert_eq!(m.len, file.len() as u64);
        assert!(matches!(m.source, Source::Deck { transcript, .. } if transcript == live));
        assert!(read(&file, &s(2), Kind::Deck, AgentId::Pi).is_none());
        assert!(read(&file, &session, Kind::Replay, AgentId::Pi).is_none());

        // Written anew from its history (earlier output loaded, or the
        // first lines gone): the same transcript, from its new start.
        rec.rebase(&history, 1000);
        let (Op::Write { bytes: file, .. }, _) = rec.take(&live, text.end + 40).unwrap() else {
            panic!("a new file");
        };
        let m = read(&file, &session, Kind::Deck, AgentId::Pi).unwrap();
        let Source::Deck { transcript, .. } = m.source else {
            panic!("deck");
        };
        assert_eq!(transcript, live);

        // A mirror of an earlier version (a snapshot) is not read.
        let mut old = header(&session, Some("t0"), Kind::Deck, 0);
        put(&mut old, Tag::Frame, &frame_payload(b"{}", 0, 3));
        let snapshot_tag = 2;
        let at = old.len();
        old.push(snapshot_tag);
        old.extend(2u64.to_le_bytes());
        old.extend(b"[]");
        old.extend(checksum(&[&[snapshot_tag], &2u64.to_le_bytes(), b"[]"]).to_le_bytes());
        put_u64(&mut old, Tag::Offset, 3);
        assert_eq!(records(&old).last().unwrap().end, at);
        assert!(read(&old, &session, Kind::Deck, AgentId::Pi).is_none());

        // Nor one of an earlier format (whose `from` may be wrong).
        let mut unversioned = Vec::new();
        put_json(
            &mut unversioned,
            Tag::Header,
            &json!({"host": session.host, "id": session.id, "started_at": "t0",
                "kind": "deck", "from": 1000}),
        );
        unversioned.extend(&file[records(&file)[0].end..]);
        assert!(read(&unversioned, &session, Kind::Deck, AgentId::Pi).is_none());
    }

    /// A replay's mirror rebuilds its transcript and history, and ends
    /// with its last line.
    #[test]
    fn a_replay_mirror_rebuilds_its_transcript_and_history() {
        let session = s(1);
        let lines: Vec<(Vec<u8>, u64, u64)> = vec![
            (br#"{"type":"agent_start"}"#.to_vec(), 100, 123),
            (
                br#"{"type":"message_start","message":{"role":"user","content":"hi"}}"#.to_vec(),
                123,
                190,
            ),
        ];
        let mut rec = Recorder::new(session.clone(), None, Kind::Replay, None, None);
        rec.frame(b"ignored before reading", 0, 1);
        rec.tail(90);
        let mut live = replay_from(90, AgentId::Pi);
        Update::Tail {
            start: 90,
            output_bytes: 190,
        }
        .apply_to(&mut live);
        for (bytes, start, end) in &lines {
            rec.frame(bytes, *start, *end);
            apply_frame(&mut live, bytes, *start);
        }
        let (Op::Write { bytes: file, .. }, _) = rec.take(&live, 0).unwrap() else {
            panic!("a new file");
        };
        let m = read(&file, &session, Kind::Replay, AgentId::Pi).unwrap();
        let Source::Replay {
            transcript,
            history,
            from,
            end,
        } = m.source
        else {
            panic!("replay");
        };
        assert_eq!((from, end), (90, 190));
        assert_eq!(transcript, live);
        assert_eq!(history.sources().len(), 2);
        // A replay that read no line yet has nowhere to go on from: not
        // written, and not read.
        let mut rec = Recorder::new(session.clone(), None, Kind::Replay, None, None);
        rec.tail(90);
        assert!(rec.take(&live, 0).is_none());
        let file = header(&session, None, Kind::Replay, 90);
        assert!(read(&file, &session, Kind::Replay, AgentId::Pi).is_none());
    }

    /// `n` user messages of about `size` bytes each, one after the other
    /// from byte `from`.
    fn messages(n: usize, size: usize, from: u64) -> Vec<Frame> {
        let mut out: Vec<Frame> = Vec::new();
        for i in 0..n {
            let start = out.last().map_or(from, |f| f.end);
            let text = format!("{i} {}", "x".repeat(size));
            out.push(frame(
                json!({"type": "message_end", "message": {"role": "user", "content": text}}),
                start,
            ));
        }
        out
    }

    /// A history of `frames` (a read-only transcript's) from `from`.
    fn history_of(frames: &[Frame], from: u64) -> History {
        let mut h = History::starting_at(from);
        for f in frames {
            assert!(h.push_line(
                &f.bytes,
                f.start,
                f.end,
                AgentId::Pi.parse(&f.bytes).keep(false)
            ));
        }
        h
    }

    /// The lines of a mirror file (of `kind`): its start, and the start of
    /// each line.
    fn file_lines(file: &[u8], kind: Kind) -> (u64, Vec<u64>) {
        let m = read(file, &s(1), kind, AgentId::Pi).unwrap();
        let (Source::Deck { history, from, .. } | Source::Replay { history, from, .. }) = m.source;
        let starts = history
            .sources()
            .iter()
            .filter_map(|s| match s {
                HistorySource::Line(_, start, _) => Some(*start),
                HistorySource::Dialogs(_) => None,
            })
            .collect();
        (from, starts)
    }

    /// A mirror that holds much more than its history (lines the history
    /// dropped after they were recorded: the `message_update` lines of
    /// messages that ended) is written anew from the history, and holds
    /// what it holds.
    #[test]
    fn a_mirror_that_outgrew_its_history_is_written_anew() {
        let session = s(1);
        let mut rec = Recorder::new(session.clone(), None, Kind::Replay, None, None);
        rec.tail(0);
        let mut h = History::starting_at(0);
        let mut live = replay_from(0, AgentId::Pi);
        let mut start = 0;
        let mut rebased = 0;
        let pad = "p".repeat(4096);
        let mut push = |v: Value, rec: &mut Recorder, h: &mut History, live: &mut Transcript| {
            let f = frame(v, start);
            start = f.end;
            apply_to(live, &f);
            if h.push_line(
                &f.bytes,
                f.start,
                f.end,
                AgentId::Pi.parse(&f.bytes).keep(false),
            ) {
                rec.frame(&f.bytes, f.start, f.end);
                if rec.outgrew(h) {
                    rec.rebase(h, 0);
                    rebased += 1;
                }
            }
        };
        for i in 0..20 {
            let text = format!("answer {i}");
            push(
                json!({"type": "message_start", "message": {"role": "assistant", "content": []}}),
                &mut rec,
                &mut h,
                &mut live,
            );
            for _ in 0..10 {
                push(
                    json!({"type": "message_update", "pad": pad, "assistantMessageEvent":
                        {"type": "text_delta", "contentIndex": 0, "delta": "a"}}),
                    &mut rec,
                    &mut h,
                    &mut live,
                );
            }
            push(
                json!({"type": "message_end", "message": {"role": "assistant",
                    "content": [{"type": "text", "text": text}]}}),
                &mut rec,
                &mut h,
                &mut live,
            );
            assert!(!rec.outgrew(&h));
        }
        assert!(rebased > 0);
        let (Op::Write { bytes: file, .. }, len) = rec.take(&live, 0).unwrap() else {
            panic!("a new file");
        };
        assert!(len <= 2 * h.bytes.len() as u64 + OUTGROWN_SLACK);
        let m = read(&file, &session, Kind::Replay, AgentId::Pi).unwrap();
        let Source::Replay {
            transcript,
            history,
            ..
        } = m.source
        else {
            panic!("replay");
        };
        assert_eq!(transcript.to_value(), live.to_value());
        assert_eq!(history.bytes, h.bytes);
    }

    /// Earlier output loaded: the mirror is written anew with the newest
    /// [`HISTORY_CUT_BYTES`] of the history's lines only when it lacks
    /// some of them, starting at the first; loading more writes nothing.
    /// A replay's recorder that records nothing since a write failed is
    /// written anew too; a deck one stays off until its next window.
    #[test]
    fn loading_earlier_output_writes_only_the_newest_lines() {
        let session = s(1);
        let all = messages(68, 64 * 1024, 0);
        let live = Transcript::new();
        // The mirror holds the last 8 lines; all but the first 4 were
        // loaded.
        let at = all[60].start;
        let h = history_of(&all[4..], all[4].start);
        let total: u64 = all[4..].iter().map(|f| f.end - f.start).sum();
        assert!(total > HISTORY_CUT_BYTES as u64);
        let first = h.newest_start(HISTORY_CUT_BYTES).unwrap();
        assert!(first > all[4].start && first < at);
        let mut rec = Recorder::new(session.clone(), None, Kind::Replay, Some(100), Some(at));
        rec.prepended(&h, all[4].start);
        let (Op::Write { bytes: file, .. }, _) = rec.take(&live, 0).unwrap() else {
            panic!("a new file");
        };
        let (from, starts) = file_lines(&file, Kind::Replay);
        assert_eq!(from, first);
        assert_eq!(starts.first(), Some(&first));
        assert_eq!(starts.last(), Some(&all[67].start));
        let kept: u64 = all
            .iter()
            .filter(|f| f.start >= first)
            .map(|f| f.end - f.start)
            .sum();
        assert!(kept <= HISTORY_CUT_BYTES as u64);
        // More earlier output: it holds the newest lines already.
        let bigger = history_of(&all, 0);
        assert_eq!(bigger.newest_start(HISTORY_CUT_BYTES), Some(first));
        rec.prepended(&bigger, 0);
        assert!(rec.take(&live, 0).is_none());
        // A history that fits whole: written whole, from its start.
        let small = history_of(&all[64..], all[63].start);
        let mut rec = Recorder::new(
            session.clone(),
            None,
            Kind::Replay,
            Some(100),
            Some(all[66].start),
        );
        rec.prepended(&small, all[63].start);
        let (Op::Write { bytes: file, .. }, _) = rec.take(&live, 0).unwrap() else {
            panic!("a new file");
        };
        let tail: Vec<u64> = all[64..].iter().map(|f| f.start).collect();
        assert_eq!(file_lines(&file, Kind::Replay), (all[63].start, tail));

        // Off since a write failed: a replay's is written anew (also when
        // it held every line), a deck's is not.
        let mut rec = Recorder::new(session.clone(), None, Kind::Replay, Some(100), Some(0));
        rec.state = RecState::Off;
        rec.prepended(&small, all[63].start);
        assert!(matches!(rec.take(&live, 0), Some((Op::Write { .. }, _))));
        let mut rec = Recorder::new(session.clone(), None, Kind::Replay, Some(100), Some(0));
        rec.state = RecState::Off;
        rec.rebase(&small, all[63].start);
        assert!(matches!(rec.take(&live, 0), Some((Op::Write { .. }, _))));
        let mut rec = Recorder::new(session.clone(), None, Kind::Deck, Some(100), Some(0));
        rec.state = RecState::Off;
        rec.prepended(&small, all[63].start);
        rec.rebase(&small, all[63].start);
        assert!(rec.take(&live, 0).is_none());
        let mut rec = Recorder::new(session, None, Kind::Deck, None, None);
        rec.connecting();
        rec.rebase(&small, all[63].start);
        assert!(rec.take(&live, 0).is_none());
    }

    #[test]
    fn the_least_recently_opened_go_first_but_never_the_open_one() {
        let entries: Vec<Entry> = (0..5).map(|i| entry(i, 10)).collect();
        assert!(evicted(&entries, None, 5, 50).is_empty());
        // By count.
        assert_eq!(evicted(&entries, None, 3, 1000), vec![0, 1]);
        // By bytes.
        assert_eq!(evicted(&entries, None, 10, 25), vec![0, 1, 2]);
        // The open session is kept, even when it is the least recent.
        assert_eq!(evicted(&entries, Some(&s(0)), 3, 1000), vec![1, 2]);
        // One open mirror over the limit stays alone.
        let big = vec![entry(0, 500), entry(1, 10)];
        assert_eq!(evicted(&big, Some(&s(0)), 20, 100), vec![1]);
    }

    #[test]
    fn appends_go_where_the_file_was_read_to_and_never_after_a_failure() {
        let dir =
            std::env::temp_dir().join(format!("babysit-app-mirror-op-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut failed = HashSet::new();
        let name = "m".to_owned();
        let write = |bytes: &[u8]| Op::Write {
            name: name.clone(),
            bytes: bytes.to_vec(),
        };
        let append = |at: u64, bytes: &[u8]| Op::Append {
            name: name.clone(),
            at,
            bytes: bytes.to_vec(),
        };
        write_op(&dir, &write(b"base+cut"), &mut failed).unwrap();
        // Read up to 4 bytes: the rest is cut before appending.
        write_op(&dir, &append(4, b"next"), &mut failed).unwrap();
        assert_eq!(std::fs::read(dir.join("m")).unwrap(), b"basenext");
        // Past the end: fails, the file goes, and appends fail until it is
        // written anew.
        assert!(write_op(&dir, &append(100, b"x"), &mut failed).is_err());
        assert!(!dir.join("m").exists());
        std::fs::write(dir.join("m"), b"an old file").unwrap();
        assert!(write_op(&dir, &append(2, b"x"), &mut failed).is_err());
        write_op(&dir, &write(b"new"), &mut failed).unwrap();
        write_op(&dir, &append(3, b"!"), &mut failed).unwrap();
        assert_eq!(std::fs::read(dir.join("m")).unwrap(), b"new!");
        write_op(&dir, &Op::Remove { name: name.clone() }, &mut failed).unwrap();
        assert!(!dir.join("m").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

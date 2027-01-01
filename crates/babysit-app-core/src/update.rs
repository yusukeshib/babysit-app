//! What the drivers report to the engine ([`Update`]), whatever the
//! session runs: the read-only driver ([`crate::tail`]) reports the
//! generic [`crate::driver::Event`]s it is made from, and the attached
//! driver of a controlled session ([`crate::agent::run_attached`]) its own
//! steps besides ([`Update::Window`], [`Update::Synced`],
//! [`Update::Dialogs`], [`Update::Resumed`]).
//!
//! [`Update::apply_to`] applies one to a transcript; a line is parsed in
//! the transcript's agent's format (see [`crate::transcript`]).

use crate::agent::RequestScan;
use crate::driver::{ConnState, Event as DriverEvent, NoticeLevel};
use crate::framing::Frame;
use crate::transcript::{NoticeAbout, Transcript};

impl From<DriverEvent> for Update {
    fn from(e: DriverEvent) -> Self {
        match e {
            DriverEvent::State(s) => Update::State(s),
            DriverEvent::Notice { level, text } => Update::Notice { level, text },
            DriverEvent::Status(text) => Update::Status(text),
            DriverEvent::Tail {
                start,
                output_bytes,
            } => Update::Tail {
                start,
                output_bytes,
            },
            DriverEvent::Line { bytes, start, end } => Update::Frame { bytes, start, end },
            DriverEvent::LogLine { text, start } => Update::LogLine { text, start },
            DriverEvent::Offset(o) => Update::Offset(o),
        }
    }
}

/// What the driver reports to the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    /// A deck transcript starts (again) with these lines of the output
    /// before the attach (from byte `from`, 0 for the output's start; see
    /// step 2 above), replayed as a read-only transcript would be: the
    /// engine rebuilds the transcript from them, keeping its notices, and
    /// every [`Update::Frame`] after it continues it. Changes no transcript
    /// by itself ([`Update::apply_to`] ignores it).
    Window {
        frames: Vec<Frame>,
        from: u64,
    },
    /// The deck transcript holds its window and every line read since, and
    /// the attachment works: the connection is live from here on (step 3).
    Synced,
    /// Dialogs asked before the window that pi may still wait for (see
    /// step 4 above; sent once, possibly empty); added unless the
    /// transcript shows them already.
    Dialogs(RequestScan),
    /// A line as read (a [`crate::framing::Frame`]'s bytes, from offset
    /// `start` of the output to `end`, after its LF), parsed when applied;
    /// the engine keeps the bytes to rebuild the transcript when earlier
    /// output is loaded, and its mirror reads on from `end`.
    Frame {
        bytes: Vec<u8>,
        start: u64,
        end: u64,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
    /// The connection state changed: shown by the session's header
    /// (`$.session.status_text`); only an exit goes in the transcript.
    State(ConnState),
    /// How the connection is doing while it does not work yet (see
    /// [`crate::driver::Event::Status`]): `$.session.connection_note`
    /// until it is live again; never in the transcript.
    Status(String),
    /// Stream offset after the bytes behind the preceding updates.
    Offset(u64),
    /// A read-only view started reading at byte `start` of `output_bytes`
    /// (see [`crate::tail`]). The connection is live from here on.
    Tail {
        start: u64,
        output_bytes: u64,
    },
    /// A plain-text line of a process's Log view (escapes stripped),
    /// starting at offset `start` of the output.
    LogLine {
        text: String,
        start: u64,
    },
    /// Attached again to resume a transcript kept before (see
    /// [`crate::agent::run_attached`]'s `resume`), and the attachment works: it continues with the
    /// lines from its offset. The connection is live from here on.
    Resumed,
}

impl Update {
    /// Applies an update to a transcript. A line keys its items from its
    /// offset, and a [`Update::Tail`] keys what comes before the first line
    /// from the start of reading (see [`Transcript::set_source`]), so the
    /// keys stay the same when the transcript is rebuilt with earlier
    /// output.
    pub fn apply_to(&self, t: &mut Transcript) {
        match self {
            Update::Dialogs(scan) => t.add_open_requests(&scan.open),
            Update::Frame { bytes, start, .. } => {
                t.set_source(line_source(*start));
                t.apply_line(bytes);
            }
            Update::Notice { level, text } => t.push_notice(*level, text.clone()),
            // The connection's state shows in the header; the session's
            // exit is the transcript's last line.
            Update::State(s) => match s {
                ConnState::Connecting | ConnState::Live | ConnState::Reconnecting { .. } => {}
                ConnState::Exited(s) => {
                    t.session_ended();
                    t.push_about(
                        NoticeLevel::Warning,
                        NoticeAbout::Exited {
                            state: s.state_text(),
                            exit_code: s.exit_code,
                        },
                    );
                }
                ConnState::Error(_) => t.settle(),
            },
            Update::Tail { start, .. } => t.set_source(gap_source(*start)),
            // Where reading starts is shown by the view (an `earlier` row),
            // not as a transcript notice; the engine rebuilds the
            // transcript from a window.
            Update::Window { .. }
            | Update::Synced
            | Update::Offset(_)
            | Update::LogLine { .. }
            | Update::Status(_)
            | Update::Resumed => {}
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

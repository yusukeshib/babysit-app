//! pi: what the app knows about `pi --mode rpc` sessions, the first agent
//! backend ([`crate::agent`]).
//!
//! - [`agent`]: pi as a backend: capabilities, command encoding, what the
//!   engine needs to know about a line.
//! - [`detect`]: how a session is recognised as pi's, and when the app
//!   controls it.
//! - [`rpc`]: tolerant pi RPC record types and command builders (the pi
//!   wire protocol; not to be confused with [`crate::engine::protocol`],
//!   the engine's in-process API).
//! - [`sync`]: opening a deck session that runs, without lost or
//!   duplicated lines (the attached driver).
//! - [`TRANSCRIPT_SKIP`]: the lines of a pi session's output its
//!   transcript does not show, which the generic reading of output
//!   ([`crate::tail`]) is given to leave out.
//! - [`reducer`]: the pure reducer that turns pi's lines into the common
//!   transcript ([`crate::transcript`]), and pi's extension dialogs.
//! - [`state`]: what only a pi transcript keeps (status line data,
//!   extension state, queue) and the `$.current` sections made from it.
//! - [`stats`]: pi's footer status line (tokens, cost, context, model).

pub mod agent;
pub mod detect;
pub mod reducer;
pub mod rpc;
pub mod state;
pub mod stats;
pub mod sync;

/// The lines a pi transcript leaves out when it reads the output
/// ([`crate::transport::LogFilter::skip`]): the reducer ignores
/// `agent_end`, `turn_end` and the answers to `get_messages` (another
/// client's, each holding the whole conversation). A failed `get_messages`
/// only adds a notice, which a transcript can do without. About half of a
/// pi session's output.
///
/// Also the `toolResult` messages (`message_start` and `message_end`, by
/// their dotted `message.role`, babysit 0.34.0; an older babysit never
/// matches the dotted key and sends them): each repeats the result of its
/// tool's `tool_execution_end` (its content, details and `isError`; the
/// tool item takes the first result it gets, and `tool_execution_end`
/// also has the duration), images included, so the tool item is the
/// same without them (`pi::reducer` tests compare recorded sessions with
/// and without). What goes is the time of those `message_start`s: a
/// dialog's timeout is judged by the times of pi's other messages only,
/// so a dialog with a timeout may show as pending a little longer (until
/// the next assistant or user message, or the run settling). A window
/// that starts between a tool's `tool_execution_end` and its result
/// message has no orphan tool item for that message either.
pub const TRANSCRIPT_SKIP: &[&str] = &[
    "type=agent_end",
    "type=turn_end",
    "type=response,command=get_messages",
    "type=message_start,message.role=toolResult",
    "type=message_end,message.role=toolResult",
];

/// What a deck transcript (one the app attaches to) leaves out when it
/// reads the output (its window, earlier output): [`TRANSCRIPT_SKIP`] and
/// every command response. Its live lines leave out other clients'
/// responses ([`sync::SyncState::on_frame`]); those in the output before
/// the attach are all from other clients or earlier attachments, so a
/// rebuilt transcript shows what the live one did. (The live lines keep
/// the `toolResult` messages: applied or not, they give the same items.)
pub const DECK_SKIP: &[&str] = &[
    "type=agent_end",
    "type=turn_end",
    "type=response",
    "type=message_start,message.role=toolResult",
    "type=message_end,message.role=toolResult",
];

/// Whether a deck transcript's history (what a rebuild and the session's
/// mirror replay, see `engine::open::History`) leaves out `line`, a live
/// line read on its attachment: the `toolResult` messages of
/// [`DECK_SKIP`] (`message_start` and `message_end` whose message's role
/// is `toolResult`). The live transcript applies them; a rebuild without
/// them gives the same items, as the window and earlier output read
/// without them do (see [`TRANSCRIPT_SKIP`]).
pub fn deck_history_skips(line: &rpc::Line) -> bool {
    use rpc::Kind::{MessageEnd, MessageStart};
    matches!(line, rpc::Line::Json(r)
        if matches!(&r.kind, MessageStart(m) | MessageEnd(m) if m.role == "toolResult"))
}

/// The lines the dialog scan leaves out ([`crate::transport::LogFilter::skip`]):
/// every kind pi writes but the four that decide dialogs
/// ([`reducer::dialog_mark`]: `extension_ui_request`, `agent_start`,
/// `agent_settled`, `message_start`). babysit can only be told what to
/// leave out, so the heavy kinds are listed; another kind passes and is
/// ignored.
pub const DIALOG_SCAN_SKIP: &[&str] = &[
    "type=message_update",
    "type=message_end",
    "type=tool_execution_start",
    "type=tool_execution_update",
    "type=tool_execution_end",
    "type=turn_start",
    "type=turn_end",
    "type=agent_end",
    "type=queue_update",
    "type=response",
    "type=compaction_start",
    "type=compaction_end",
    "type=auto_compaction_start",
    "type=auto_compaction_end",
    "type=auto_retry_start",
    "type=auto_retry_end",
];

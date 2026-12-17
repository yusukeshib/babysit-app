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

/// The records a pi transcript omits: the only ones it does not show
/// (`docs/design.md`, Transparency above all). Each repeats what the
/// transcript already shows, and nothing else is left out. Matched by
/// babysit when the transcript reads the output
/// ([`crate::transport::LogFilter::skip`]) and by [`omitted`] for lines
/// read live or from a babysit that leaves out nothing. About half of a
/// pi session's output.
///
/// - `agent_end`: the run's messages, again.
/// - `turn_end`: the turn's assistant message and tool results, again.
/// - The answers to `get_messages` (another client's): the whole
///   conversation, again. A failed one would add only a notice.
/// - The `toolResult` messages (`message_start` and `message_end`, by
///   their dotted `message.role`, babysit 0.34.0; an older babysit never
///   matches the dotted key and sends them): each repeats the result of
///   its tool's `tool_execution_end` (its content, details and `isError`;
///   the tool item takes the first result it gets, and
///   `tool_execution_end` also has the duration), images included, so the
///   tool item is the same without them (`pi::reducer` tests compare
///   recorded sessions with and without). What goes is the time of those
///   `message_start`s: a dialog's timeout is judged by the times of pi's
///   other messages only, so a dialog with a timeout may show as pending
///   a little longer (until the next assistant or user message, or the
///   run settling). A window that starts between a tool's
///   `tool_execution_end` and its result message has no orphan tool item
///   for that message either.
pub const TRANSCRIPT_SKIP: &[&str] = &[
    "type=agent_end",
    "type=turn_end",
    "type=response,command=get_messages",
    "type=message_start,message.role=toolResult",
    "type=message_end,message.role=toolResult",
];

/// Whether `line` is one of the records [`TRANSCRIPT_SKIP`] omits: the
/// transcript ignores it and its history does not keep it, wherever it
/// was read (live, or from a babysit that leaves out nothing).
pub fn omitted(line: &rpc::Line) -> bool {
    use rpc::Kind::{AgentEnd, MessageEnd, MessageStart, Response, TurnEnd};
    let rpc::Line::Json(r) = line else {
        return false;
    };
    match &r.kind {
        AgentEnd | TurnEnd => true,
        Response(resp) => resp.command.as_deref() == Some("get_messages"),
        MessageStart(m) | MessageEnd(m) => m.role == "toolResult",
        _ => false,
    }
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

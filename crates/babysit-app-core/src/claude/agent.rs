//! Claude Code as an agent backend ([`crate::agent`]): its capabilities,
//! how a prompt is encoded as a stream-json user message, and what the
//! engine needs to know about a line.

use serde_json::{Value, json};

use crate::agent::{AgentCommand, Capabilities, Encoded, Keep, LineFacts, RawKind, Unsupported};
use crate::claude::Line;

/// `$.session.kind_label` of Claude sessions.
pub const LABEL: &str = "Claude";

/// Prompts only: Claude Code's stream-json input takes user messages,
/// answers none of them by an id, and has no documented interrupt, queue
/// or permission prompt commands. The status line has the model and the
/// cost. Changing the model or the effort needs its control protocol
/// (`control_request`), which is not officially documented: the model and
/// the effort show, read-only.
pub const CAPABILITIES: Capabilities = Capabilities {
    prompt: true,
    steer: false,
    abort: false,
    dequeue: false,
    dialogs: false,
    raw_commands: false,
    acks_by_id: false,
    status_line: true,
    set_model: false,
    set_thinking: false,
};

/// `cmd` as a stream-json input line. Only a prompt encodes, as a user
/// message with one text block; the id is not sent (Claude answers no
/// message by an id).
pub fn encode(cmd: AgentCommand<'_>) -> Result<Encoded, Unsupported> {
    let refused = |what: &str| Err(Unsupported(format!("{LABEL} sessions take no {what}")));
    match cmd {
        AgentCommand::Prompt { text, .. } => Ok(Encoded {
            value: user_message(text),
            expects_response: false,
        }),
        AgentCommand::Abort => refused("interrupts"),
        AgentCommand::ClearQueue => refused("queue commands"),
        AgentCommand::DialogAnswer { .. } => refused("dialog answers"),
        AgentCommand::Raw(_) => refused("raw commands"),
        AgentCommand::SetModel { .. } => refused("model changes"),
        AgentCommand::SetThinking { .. } => refused("effort changes"),
    }
}

/// A stream-json user message with `text`.
pub fn user_message(text: &str) -> Value {
    json!({
        "type": "user",
        "message": {"role": "user", "content": [{"type": "text", "text": text}]}
    })
}

/// What a stream-json input line is: a user message is a prompt (its
/// first text block may name the session).
pub fn describe(raw: &Value) -> RawKind {
    match raw.get("type").and_then(Value::as_str) {
        Some("user") => RawKind::Prompt {
            title: crate::claude::message_text(&raw["message"]),
        },
        _ => RawKind::Other,
    }
}

/// A command's name for messages: a user message is a `prompt`.
pub fn command_name(cmd: &Value) -> String {
    match cmd.get("type").and_then(Value::as_str) {
        Some("user") => "prompt".to_owned(),
        Some(ty) => ty.to_owned(),
        None => "command".to_owned(),
    }
}

/// What the engine needs to know about `line`: a rebuild needs every line
/// but those the reducer ignores ([`crate::claude::IGNORED`]); Claude
/// answers no command; a `result` ends the run.
pub fn facts(line: &Line) -> LineFacts {
    LineFacts {
        keep: keep(line),
        response: None,
        run_settled: line.type_name() == Some("result"),
    }
}

/// What a transcript's history keeps of `line` (see [`facts`]).
pub fn keep(line: &Line) -> Keep {
    match line.type_name() {
        Some(ty) if crate::claude::IGNORED.contains(&ty) => Keep::Skip,
        _ => Keep::Line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentId;

    /// A prompt is a user message; nothing else encodes.
    #[test]
    fn only_prompts_encode() {
        let e = AgentId::Claude
            .encode(
                AgentCommand::Prompt {
                    text: "hi",
                    steer: true,
                },
                Some("k-1"),
            )
            .unwrap();
        assert_eq!(
            e.value,
            json!({"type": "user", "message": {"role": "user",
                "content": [{"type": "text", "text": "hi"}]}})
        );
        assert!(!e.expects_response);
        assert_eq!(
            AgentId::Claude.describe(&e.value),
            RawKind::Prompt {
                title: Some("hi".into())
            }
        );
        assert_eq!(AgentId::Claude.command_name(&e.value), "prompt");
        for cmd in [
            AgentCommand::Abort,
            AgentCommand::ClearQueue,
            AgentCommand::Raw(&json!({"type": "user"})),
            AgentCommand::SetModel { value: "sonnet" },
            AgentCommand::SetThinking { value: "high" },
        ] {
            assert!(AgentId::Claude.encode(cmd, None).is_err(), "{cmd:?}");
        }
    }

    /// Partial messages and rate limit events are left out of the history;
    /// a `result` settles the run; nothing is a response.
    #[test]
    fn line_facts() {
        let facts = |v: Value| AgentId::Claude.parse(v.to_string().as_bytes()).facts(true);
        assert_eq!(facts(json!({"type": "stream_event"})).keep, Keep::Skip);
        assert_eq!(facts(json!({"type": "rate_limit_event"})).keep, Keep::Skip);
        let result = facts(json!({"type": "result", "subtype": "success"}));
        assert!(result.run_settled);
        assert_eq!(result.keep, Keep::Line);
        assert_eq!(result.response, None);
        assert!(!facts(json!({"type": "assistant"})).run_settled);
        assert!(!AgentId::Claude.is_failed_response(br#"{"type":"result","is_error":true}"#));
    }
}

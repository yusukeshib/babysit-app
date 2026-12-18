//! Claude Code as an agent backend ([`crate::agent`]): its capabilities,
//! how a prompt is encoded as a stream-json user message, and what the
//! engine needs to know about a line.

use serde_json::{Value, json};

use crate::agent::{AgentCommand, Capabilities, Encoded, Keep, LineFacts, RawKind, Unsupported};
use crate::claude::Line;

/// `$.session.kind_label` of Claude sessions.
pub const LABEL: &str = "Claude";

/// Prompts, steering and interrupts. Claude Code's stream-json input takes
/// user messages (answering none by an id); one written while a turn runs
/// is taken into it at the next tool result (steering). An interrupt is a
/// `control_request` `interrupt` (verified with 2.1.352; the control
/// protocol is not officially documented). Messages written mid-turn are
/// not taken back by it: they run after the interrupt (unlike pi's Esc,
/// which takes them back into the composer), so there is no `dequeue`.
/// Changing the model or the effort, and permission prompts, are not
/// implemented: the model and the effort show, read-only.
pub const CAPABILITIES: Capabilities = Capabilities {
    prompt: true,
    steer: true,
    abort: true,
    dequeue: false,
    dialogs: false,
    raw_commands: false,
    acks_by_id: false,
    set_model: false,
    set_thinking: false,
};

/// `cmd` as a stream-json input line: a prompt as a user message with one
/// text block (the id is not sent: Claude answers no message by an id); an
/// interrupt as a `control_request` with request id `id` (a fresh one
/// when none is given), which Claude answers with a `control_response`.
pub fn encode(cmd: AgentCommand<'_>, id: Option<&str>) -> Result<Encoded, Unsupported> {
    let refused = |what: &str| Err(Unsupported(format!("{LABEL} sessions take no {what}")));
    match cmd {
        AgentCommand::Prompt { text, .. } => Ok(Encoded {
            value: user_message(text),
            expects_response: false,
        }),
        AgentCommand::Abort => Ok(Encoded {
            value: json!({"type": "control_request",
                "request_id": id.map_or_else(interrupt_id, str::to_owned),
                "request": {"subtype": "interrupt"}}),
            expects_response: false,
        }),
        AgentCommand::ClearQueue => refused("queue commands"),
        AgentCommand::Answer { .. } => refused("dialog answers"),
        AgentCommand::Raw(_) => refused("raw commands"),
        AgentCommand::SetModel { .. } => refused("model changes"),
        AgentCommand::SetThinking { .. } => refused("effort changes"),
    }
}

/// A request id for an interrupt no other client's has.
fn interrupt_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-interrupt-{n}", crate::agent::client_prefix())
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
        Some("control_request") => cmd["request"]["subtype"]
            .as_str()
            .unwrap_or("control_request")
            .to_owned(),
        Some(ty) => ty.to_owned(),
        None => "command".to_owned(),
    }
}

/// What the engine needs to know about `line`: a rebuild needs every line
/// but those the reducer ignores ([`crate::claude::IGNORED`]); a
/// `control_response` answers the control request of its `request_id`
/// (nothing awaits one yet); a `result` ends the run.
pub fn facts(line: &Line) -> LineFacts {
    LineFacts {
        keep: keep(line),
        response: response(line),
        run_settled: line.type_name() == Some("result"),
    }
}

/// A `control_response` as a command response.
fn response(line: &Line) -> Option<crate::agent::CommandResponse> {
    let Line::Json(raw) = line else { return None };
    if raw.get("type").and_then(Value::as_str) != Some("control_response") {
        return None;
    }
    let r = &raw["response"];
    Some(crate::agent::CommandResponse {
        id: Some(r["request_id"].as_str()?.to_owned()),
        success: r["subtype"] == "success",
        error: r["error"].as_str().map(str::to_owned),
        data: r.get("response").cloned(),
    })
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

    /// A prompt is a user message, an interrupt a control request with
    /// its id; nothing else encodes.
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
        let abort = AgentId::Claude
            .encode(AgentCommand::Abort, Some("c-interrupt-1"))
            .unwrap();
        assert_eq!(
            abort.value,
            json!({"type": "control_request", "request_id": "c-interrupt-1",
                "request": {"subtype": "interrupt"}})
        );
        assert_eq!(AgentId::Claude.command_name(&abort.value), "interrupt");
        let fresh = AgentId::Claude.encode(AgentCommand::Abort, None).unwrap();
        assert!(
            fresh.value["request_id"]
                .as_str()
                .unwrap()
                .contains("-interrupt-")
        );
        for cmd in [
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
        assert_eq!(facts(json!({"type": "rate_limit_event"})).keep, Keep::Line);
        let result = facts(json!({"type": "result", "subtype": "success"}));
        assert!(result.run_settled);
        assert_eq!(result.keep, Keep::Line);
        assert_eq!(result.response, None);
        assert!(!facts(json!({"type": "assistant"})).run_settled);
        let r = facts(
            json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": "i1", "response": {"still_queued": []}}}),
        )
        .response
        .unwrap();
        assert_eq!(r.id.as_deref(), Some("i1"));
        assert!(r.success);
    }
}

//! Claude Code as an agent backend ([`crate::agent`]): its capabilities,
//! how a prompt is encoded as a stream-json user message, and what the
//! engine needs to know about a line.

use serde_json::{Value, json};

use crate::agent::{
    AgentCommand, Capabilities, CommandResponse, Encoded, Keep, LineFacts, RawKind, Unsupported,
};
use crate::claude::Line;

/// `$.session.kind_label` of Claude sessions.
pub const LABEL: &str = "Claude";

/// Prompts, steering, interrupts, and the model and the effort. Claude
/// Code's stream-json input takes user messages (answering none by an id);
/// one written while a turn runs is taken into it at the next tool result
/// (steering). Everything else is a `control_request`, which Claude answers
/// with a `control_response` of the same `request_id` (verified with
/// 2.1.352 and 2.1.353; the control protocol is not officially
/// documented):
///
/// - `interrupt`. Messages written mid-turn are not taken back by it: they
///   run after the interrupt (unlike pi's Esc, which takes them back into
///   the composer), so there is no `dequeue`.
/// - `initialize`: the models on offer (`models[]`, each with its
///   `supportedEffortLevels`). Claude takes it more than once.
/// - `get_settings`: the model and the effort in use (`applied.model`,
///   `applied.effort`, resolved: the model's default effort when none was
///   set). Answered while a turn runs too.
/// - `set_model {model}`: the model of the next turn (answered with the
///   resolved id).
/// - `apply_flag_settings {settings: {effortLevel}}`: the effort of the next
///   turn, for this session only (as `--effort`; the user's settings files
///   are not written). Answered with `{}`.
///
/// Permission prompts are not implemented.
pub const CAPABILITIES: Capabilities = Capabilities {
    prompt: true,
    steer: true,
    abort: true,
    dequeue: false,
    dialogs: false,
    raw_commands: false,
    acks_by_id: false,
    set_model: true,
    set_thinking: true,
};

/// `cmd` as a stream-json input line: a prompt as a user message with one
/// text block (the id is not sent: Claude answers no message by an id);
/// anything else as a `control_request` (see [`CAPABILITIES`]) with request
/// id `id` (a fresh one when none is given).
pub fn encode(cmd: AgentCommand<'_>, id: Option<&str>) -> Result<Encoded, Unsupported> {
    let refused = |what: &str| Err(Unsupported(format!("{LABEL} sessions take no {what}")));
    let request = match cmd {
        AgentCommand::Prompt { text, .. } => {
            return Ok(Encoded {
                value: user_message(text),
                expects_response: false,
            });
        }
        AgentCommand::Abort => json!({"subtype": "interrupt"}),
        AgentCommand::ClearQueue => return refused("queue commands"),
        AgentCommand::Answer { .. } => return refused("dialog answers"),
        AgentCommand::Raw(_) => return refused("raw commands"),
        AgentCommand::SetModel { value } => json!({"subtype": "set_model", "model": value}),
        AgentCommand::SetThinking { value } => json!({"subtype": "apply_flag_settings",
            "settings": {"effortLevel": value}}),
        AgentCommand::AskModelSettings { options: true } => json!({"subtype": "initialize"}),
        AgentCommand::AskModelSettings { options: false } => json!({"subtype": "get_settings"}),
    };
    let subtype = request["subtype"].as_str().unwrap_or("control_request");
    Ok(Encoded {
        value: json!({"type": "control_request",
            "request_id": id.map_or_else(|| request_id(subtype), str::to_owned),
            "request": request}),
        expects_response: false,
    })
}

/// The prefix of this process's request ids: one per process, so that
/// [`changed_model_settings`] knows its own answers from other clients'.
fn own_prefix() -> &'static str {
    static PREFIX: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PREFIX.get_or_init(crate::agent::client_prefix)
}

/// A request id no other client's has, naming the request's `subtype`.
fn request_id(subtype: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{subtype}-{n}", own_prefix())
}

/// `resp` accepts a change of the model or the effort that this process
/// asked for (see [`request_id`]): what is in use is to be asked again.
pub fn changed_model_settings(resp: &CommandResponse) -> bool {
    let Some(rest) = resp
        .id
        .as_deref()
        .and_then(|id| id.strip_prefix(own_prefix())?.strip_prefix('-'))
    else {
        return false;
    };
    resp.success && (rest.starts_with("set_model-") || rest.starts_with("apply_flag_settings-"))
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
        idle_again: false,
    }
}

/// A `control_response` as a command response.
fn response(line: &Line) -> Option<CommandResponse> {
    let Line::Json(raw) = line else { return None };
    if raw.get("type").and_then(Value::as_str) != Some("control_response") {
        return None;
    }
    let r = &raw["response"];
    Some(CommandResponse {
        id: Some(r["request_id"].as_str()?.to_owned()),
        success: r["subtype"] == "success",
        error: r["error"].as_str().map(str::to_owned),
        data: r.get("response").cloned(),
        busy: false,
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
        ] {
            assert!(AgentId::Claude.encode(cmd, None).is_err(), "{cmd:?}");
        }
    }

    /// The model and the effort are control requests: changed with
    /// `set_model` and `apply_flag_settings`, asked for with `initialize`
    /// (the options) and `get_settings` (what is in use).
    #[test]
    fn model_settings_encode_as_control_requests() {
        let request = |cmd| {
            let e = AgentId::Claude.encode(cmd, Some("r")).unwrap();
            assert_eq!(e.value["type"], "control_request");
            assert_eq!(e.value["request_id"], "r");
            e.value["request"].clone()
        };
        assert_eq!(
            request(AgentCommand::SetModel { value: "opus" }),
            json!({"subtype": "set_model", "model": "opus"})
        );
        assert_eq!(
            request(AgentCommand::SetThinking { value: "high" }),
            json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": "high"}})
        );
        assert_eq!(
            request(AgentCommand::AskModelSettings { options: true }),
            json!({"subtype": "initialize"})
        );
        assert_eq!(
            request(AgentCommand::AskModelSettings { options: false }),
            json!({"subtype": "get_settings"})
        );
        let set = AgentId::Claude
            .encode(AgentCommand::SetThinking { value: "low" }, None)
            .unwrap();
        assert_eq!(
            AgentId::Claude.command_name(&set.value),
            "apply_flag_settings"
        );
    }

    /// Only a successful answer to this process's own change asks again.
    #[test]
    fn own_changes_ask_again() {
        let id_of = |cmd| {
            AgentId::Claude.encode(cmd, None).unwrap().value["request_id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let answer = |id: &str, success| CommandResponse {
            id: Some(id.to_owned()),
            success,
            error: None,
            data: None,
            busy: false,
        };
        let model = id_of(AgentCommand::SetModel { value: "opus" });
        let effort = id_of(AgentCommand::SetThinking { value: "low" });
        let ask = id_of(AgentCommand::AskModelSettings { options: false });
        assert!(changed_model_settings(&answer(&model, true)));
        assert!(changed_model_settings(&answer(&effort, true)));
        assert!(!changed_model_settings(&answer(&effort, false)));
        assert!(!changed_model_settings(&answer(&ask, true)));
        let other = "babysit-app-0000000000000000-set_model-1";
        assert!(!changed_model_settings(&answer(other, true)));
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

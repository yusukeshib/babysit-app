//! pi as an agent backend ([`crate::agent`]): its capabilities, how the
//! engine's commands are encoded as pi RPC commands, and what the engine
//! needs to know about a pi line.

use serde_json::{Value, json};

use crate::agent::{
    AgentCommand, Answer, Capabilities, CommandResponse, Encoded, Keep, LineFacts, RawKind,
    Unsupported,
};
use crate::pi::rpc::{Kind, Line, Response, StreamingBehavior, command};

/// `$.session.kind_label` of pi sessions (controlled or not: the header
/// looks the same whether the app controls the session or only reads it).
pub const LABEL: &str = "pi";

/// Everything: pi steers a prompt sent while it streams, answers every
/// command but a dialog answer by its id, reports its status line, and
/// switches models and thinking levels (`set_model`, `set_thinking_level`).
pub const CAPABILITIES: Capabilities = Capabilities {
    prompt: true,
    steer: true,
    abort: true,
    dequeue: true,
    dialogs: true,
    raw_commands: true,
    acks_by_id: true,
    set_model: true,
    set_thinking: true,
};

/// A model option's value: `<provider>/<modelId>`. A provider has no `/`
/// (a model id may: OpenRouter's `anthropic/claude-…`), so the value splits
/// at the first one ([`model_of_value`]).
pub fn model_value(provider: &str, id: &str) -> String {
    format!("{provider}/{id}")
}

/// The provider and model id of a model option's value ([`model_value`]).
pub fn model_of_value(value: &str) -> Option<(&str, &str)> {
    value
        .split_once('/')
        .filter(|(p, id)| !p.is_empty() && !id.is_empty())
}

/// `cmd` as a pi RPC command, with id `id` when given. A prompt that may
/// steer says `streamingBehavior: "steer"`, which pi reads only while a
/// run streams. A dialog answer (`extension_ui_response`) has the
/// request's id, and pi does not answer it. A model value that is not
/// one of pi's ([`model_value`]), and a raw command that is not a JSON
/// object (pi reads only objects), are refused.
pub fn encode(cmd: AgentCommand<'_>, id: Option<&str>) -> Result<Encoded, Unsupported> {
    let mut value = match cmd {
        AgentCommand::Prompt { text, steer } => {
            command::prompt(text, steer.then_some(StreamingBehavior::Steer))
        }
        AgentCommand::Abort => command::abort(),
        AgentCommand::ClearQueue => command::clear_queue(),
        AgentCommand::Answer { request_id, answer } => {
            return Ok(Encoded {
                value: command::extension_ui_response(request_id, answer),
                expects_response: false,
            });
        }
        AgentCommand::Raw(v) if v.is_object() => v.clone(),
        AgentCommand::Raw(v) => {
            return Err(Unsupported(format!(
                "a pi command is a JSON object, not `{}`",
                crate::transcript::one_line(&v.to_string(), 60)
            )));
        }
        AgentCommand::SetModel { value } => {
            let (provider, model) = model_of_value(value)
                .ok_or_else(|| Unsupported(format!("`{value}` is not a pi model")))?;
            command::set_model(provider, model)
        }
        AgentCommand::SetThinking { value } => command::set_thinking_level(value),
        AgentCommand::AskModelSettings { options: true } => command::get_available_models(),
        AgentCommand::AskModelSettings { options: false } => command::get_state(),
    };
    if let (Some(id), Some(obj)) = (id, value.as_object_mut()) {
        obj.insert("id".to_owned(), json!(id));
    }
    let expects_response = !matches!(describe(&value), RawKind::DialogAnswer { .. });
    Ok(Encoded {
        value,
        expects_response,
    })
}

/// What pi command `raw` is, by its `type`: `prompt`, `steer` and
/// `follow_up` are messages for pi (a `prompt`'s may name the session),
/// `extension_ui_response` a dialog answer.
pub fn describe(raw: &Value) -> RawKind {
    let text = |k: &str| raw.get(k).and_then(Value::as_str).map(str::to_owned);
    match raw.get("type").and_then(Value::as_str) {
        Some("prompt") => RawKind::Prompt {
            title: text("message"),
        },
        Some("steer" | "follow_up") => RawKind::Prompt { title: None },
        Some("extension_ui_response") => RawKind::DialogAnswer {
            request_id: text("id"),
        },
        _ => RawKind::Other,
    }
}

/// The answer an `extension_ui_response` (`cmd`) carries: `cancelled`
/// (when true), else `confirmed`, else `value` (its text, or its JSON when
/// it is not a string); `None` with none of them.
pub fn answer_of(cmd: &Value) -> Option<Answer> {
    if cmd.get("cancelled").and_then(Value::as_bool) == Some(true) {
        Some(Answer::Cancelled)
    } else if let Some(c) = cmd.get("confirmed").and_then(Value::as_bool) {
        Some(Answer::Confirmed(c))
    } else {
        cmd.get("value")
            .map(|v| Answer::Value(v.as_str().map_or_else(|| v.to_string(), str::to_owned)))
    }
}

/// A command's `type` (`command` without one).
pub fn command_name(cmd: &Value) -> String {
    cmd.get("type")
        .and_then(Value::as_str)
        .unwrap_or("command")
        .to_owned()
}

/// What the engine needs to know about `line`: what a rebuild needs of it
/// (not the records a transcript omits, see [`crate::pi::omitted`]; a
/// message's `message_update`s go at its `message_end` unless it calls
/// tools), its command response on a controlled session, and whether a
/// run settled.
pub fn facts(line: &Line, controlled: bool) -> LineFacts {
    let keep = keep(line);
    let Line::Json(r) = line else {
        return LineFacts {
            keep,
            response: None,
            run_settled: false,
            idle_again: false,
        };
    };
    let response = match &r.kind {
        Kind::Response(resp) if controlled => Some(response(resp)),
        _ => None,
    };
    LineFacts {
        keep,
        response,
        run_settled: matches!(r.kind, Kind::AgentSettled { .. }),
        // pi clears its compaction state before it says this, also after
        // a compaction that failed or was aborted: a prompt is taken now.
        idle_again: r.raw.get("type").and_then(Value::as_str) == Some("compaction_end"),
    }
}

/// What a transcript's history keeps of `line` (see [`facts`]).
pub fn keep(line: &Line) -> Keep {
    let Line::Json(r) = line else {
        return Keep::Line;
    };
    match &r.kind {
        _ if crate::pi::omitted(line) => Keep::Skip,
        Kind::MessageStart(_) => Keep::MessageStart,
        Kind::MessageUpdate(ev) => Keep::MessageUpdate {
            needed: ev.kind.starts_with("toolcall"),
        },
        Kind::MessageEnd(_) => Keep::MessageEnd,
        _ => Keep::Line,
    }
}

/// Whether `command` asks for the options of `$.current.model_settings`.
pub fn is_options_command(command: Option<&str>) -> bool {
    matches!(
        command,
        Some("get_available_models" | "get_available_thinking_levels")
    )
}

/// A pi command response as the engine reads it.
fn response(r: &Response) -> CommandResponse {
    CommandResponse {
        id: r.id.clone(),
        success: r.success,
        error: r.error.clone(),
        data: r.data.clone(),
        busy: !r.success && r.error.as_deref().is_some_and(is_busy_error),
    }
}

/// Whether pi refused a prompt only because a compaction (or a branch
/// summary) is in progress: `Cannot submit a prompt while compaction is in
/// progress. Wait for compaction to finish and retry.` (pi 1.10). Its
/// text is the only sign; a wording pi changes fails the prompt instead.
fn is_busy_error(error: &str) -> bool {
    error.contains("while compaction is in progress")
}

/// The steering and follow-up texts a `clear_queue` took, from its
/// response's `data`.
pub fn queue_taken(resp: &CommandResponse) -> (Vec<String>, Vec<String>) {
    let texts = |key: &str| -> Vec<String> {
        resp.data
            .as_ref()
            .and_then(|d| d.get(key))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    (texts("steering"), texts("followUp"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentId, Answer};

    fn encoded(cmd: AgentCommand<'_>, id: Option<&str>) -> Encoded {
        AgentId::Pi
            .encode(cmd, id)
            .expect("pi encodes every command")
    }

    /// Every command encodes as the pi RPC command the engine built before
    /// the backend seam.
    #[test]
    fn commands_encode_as_pi_rpc_commands() {
        let steer = encoded(
            AgentCommand::Prompt {
                text: "hi",
                steer: true,
            },
            Some("k-1"),
        );
        assert_eq!(
            steer.value,
            json!({"type": "prompt", "message": "hi", "streamingBehavior": "steer", "id": "k-1"})
        );
        assert!(steer.expects_response);
        let mut built = command::prompt("hi", Some(StreamingBehavior::Steer));
        built["id"] = json!("k-1");
        assert_eq!(steer.value, built);
        assert_eq!(
            encoded(
                AgentCommand::Prompt {
                    text: "hi",
                    steer: false
                },
                None
            )
            .value,
            command::prompt("hi", None)
        );
        assert_eq!(
            encoded(AgentCommand::Abort, None).value,
            json!({"type": "abort"})
        );
        assert_eq!(
            encoded(AgentCommand::ClearQueue, Some("c-1")).value,
            json!({"type": "clear_queue", "id": "c-1"})
        );
        for answer in [
            Answer::Value("x".into()),
            Answer::Confirmed(false),
            Answer::Cancelled,
        ] {
            let e = encoded(
                AgentCommand::Answer {
                    request_id: "q1",
                    answer: &answer,
                },
                Some("ignored"),
            );
            assert_eq!(e.value, command::extension_ui_response("q1", &answer));
            assert!(!e.expects_response, "pi answers no dialog answer");
            // Read back as the answer it carries.
            assert_eq!(AgentId::Pi.answer_of(&e.value), Some(answer));
        }
        // A value that is not a string reads as its JSON; a response
        // without an answer reads as none.
        let odd = json!({"type": "extension_ui_response", "id": "q", "value": 3});
        assert_eq!(answer_of(&odd), Some(Answer::Value("3".into())));
        let none = json!({"type": "extension_ui_response", "id": "q", "cancelled": false});
        assert_eq!(answer_of(&none), None);
        let raw = json!({"type": "get_state"});
        assert_eq!(encoded(AgentCommand::Raw(&raw), None).value, raw);
        // A raw command that is not an object is refused, with an id too.
        for raw in [json!("get_state"), json!([1]), json!(null), json!(2)] {
            for id in [None, Some("k-1")] {
                assert!(
                    AgentId::Pi.encode(AgentCommand::Raw(&raw), id).is_err(),
                    "{raw} {id:?}"
                );
            }
        }
    }

    /// A raw command is described by its `type`.
    #[test]
    fn raw_commands_are_described_by_their_type() {
        assert_eq!(
            describe(&json!({"type": "prompt", "message": "m"})),
            RawKind::Prompt {
                title: Some("m".into())
            }
        );
        assert_eq!(
            describe(&json!({"type": "follow_up", "message": "m"})),
            RawKind::Prompt { title: None }
        );
        assert_eq!(
            describe(&json!({"type": "extension_ui_response", "id": "q", "cancelled": true})),
            RawKind::DialogAnswer {
                request_id: Some("q".into())
            }
        );
        assert_eq!(describe(&json!({"type": "abort"})), RawKind::Other);
        assert_eq!(command_name(&json!({"type": "abort"})), "abort");
        assert_eq!(command_name(&json!({})), "command");
    }

    /// The facts of a line: history keep rules, responses only on a
    /// controlled session, run settling.
    #[test]
    fn line_facts() {
        let facts = |v: Value, controlled| {
            AgentId::Pi
                .parse(v.to_string().as_bytes())
                .facts(controlled)
        };
        let resp = json!({"type": "response", "id": "a", "command": "clear_queue",
            "success": true, "data": {"steering": ["s"], "followUp": ["f"]}});
        let f = facts(resp.clone(), true);
        let r = f.response.expect("a response");
        assert_eq!(r.id.as_deref(), Some("a"));
        assert_eq!(
            AgentId::Pi.queue_taken(&r),
            (vec!["s".to_owned()], vec!["f".to_owned()])
        );
        assert_eq!(facts(resp, false).response, None);
        assert!(facts(json!({"type": "agent_settled"}), false).run_settled);
        // A refusal while pi compacts is busy, others are not; any
        // compaction_end says it is over.
        let refused = |error: &str| {
            facts(
                json!({"type": "response", "id": "p", "command": "prompt",
                    "success": false, "error": error}),
                true,
            )
            .response
            .expect("a response")
            .busy
        };
        assert!(refused(
            "Cannot submit a prompt while compaction is in progress. Wait for \
             compaction to finish and retry."
        ));
        assert!(!refused("No model selected"));
        for end in [
            json!({"type": "compaction_end", "reason": "manual", "aborted": false}),
            json!({"type": "compaction_end", "reason": "manual", "aborted": true}),
        ] {
            assert!(facts(end, false).idle_again);
        }
        assert!(!facts(json!({"type": "compaction_start"}), false).idle_again);
        // The omitted records go; every other is kept.
        assert_eq!(facts(json!({"type": "turn_end"}), false).keep, Keep::Skip);
        assert_eq!(facts(json!({"type": "agent_end"}), false).keep, Keep::Skip);
        assert_eq!(facts(json!({"type": "turn_start"}), false).keep, Keep::Line);
        let tool_result = json!({"type": "message_end",
            "message": {"role": "toolResult", "content": []}});
        assert_eq!(facts(tool_result.clone(), true).keep, Keep::Skip);
        assert_eq!(facts(tool_result, false).keep, Keep::Skip);
        let update = |kind: &str| {
            json!({"type": "message_update",
            "assistantMessageEvent": {"type": kind, "contentIndex": 0}})
        };
        assert_eq!(
            facts(update("toolcall_delta"), false).keep,
            Keep::MessageUpdate { needed: true }
        );
        assert_eq!(
            facts(update("text_delta"), false).keep,
            Keep::MessageUpdate { needed: false }
        );
    }

    /// A model option's value is `<provider>/<modelId>`, split at the first
    /// `/` (a model id may have more); the thinking level is sent as is.
    #[test]
    fn model_settings_encode_as_pi_commands() {
        assert_eq!(
            encoded(
                AgentCommand::SetModel {
                    value: "openrouter/openai/gpt-x"
                },
                Some("c-1")
            )
            .value,
            json!({"type": "set_model", "provider": "openrouter", "modelId": "openai/gpt-x", "id": "c-1"})
        );
        assert_eq!(
            model_value("openrouter", "openai/gpt-x"),
            "openrouter/openai/gpt-x"
        );
        for bad in ["no-slash", "/id", "provider/"] {
            assert!(
                AgentId::Pi
                    .encode(AgentCommand::SetModel { value: bad }, None)
                    .is_err(),
                "{bad}"
            );
        }
        let level = encoded(AgentCommand::SetThinking { value: "high" }, None);
        assert_eq!(
            level.value,
            json!({"type": "set_thinking_level", "level": "high"})
        );
        assert!(level.expects_response);
        assert_eq!(describe(&level.value), RawKind::Other);
    }
}

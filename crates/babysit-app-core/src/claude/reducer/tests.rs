//! The Claude reducer on stream-json output recorded from Claude Code
//! 2.1.352 and 2.1.353 (`tests/fixtures/claude-real-*.jsonl`, see
//! `claude-real.README.md`), on the hand-written fixture
//! (`tests/fixtures/claude-session.jsonl`, see its README) and on single
//! lines.

use serde_json::{Value, json};

use crate::agent::AgentId;
use crate::driver::NoticeLevel;
use crate::transcript::{Block, ItemBody, ToolPhase, Transcript};

const SESSION: &str = include_str!("../../../tests/fixtures/claude-session.jsonl");

fn transcript(lines: &[&str]) -> Transcript {
    let mut t = Transcript::for_agent(AgentId::Claude);
    for l in lines {
        t.apply_line(l.as_bytes());
    }
    t
}

const REAL_PLAIN: &str = include_str!("../../../tests/fixtures/claude-real-plain.jsonl");
const REAL_REPLAY: &str = include_str!("../../../tests/fixtures/claude-real-replay.jsonl");
const REAL_QUEUED: &str =
    include_str!("../../../tests/fixtures/claude-real-queued-interrupt.jsonl");

fn real(text: &str) -> Transcript {
    transcript(&text.lines().collect::<Vec<_>>())
}

fn session() -> Transcript {
    transcript(&SESSION.lines().collect::<Vec<_>>())
}

fn apply(t: &mut Transcript, v: Value) {
    t.apply_line(v.to_string().as_bytes());
}

/// A short description of each item, to compare in order.
fn shape(t: &Transcript) -> Vec<String> {
    t.items
        .iter()
        .map(|i| match &i.body {
            ItemBody::User { text } => format!("user: {text}"),
            ItemBody::Assistant { blocks, .. } => {
                let parts: Vec<String> = blocks
                    .iter()
                    .map(|b| match b {
                        Block::Text(t) => format!("text {t}"),
                        Block::Thinking(t) => format!("thinking {t}"),
                        Block::ToolCall { name, .. } => format!("call {name}"),
                        Block::Other(v) => format!("other {}", v["type"]),
                    })
                    .collect();
                format!("assistant: {}", parts.join(" | "))
            }
            ItemBody::Tool(t) => format!(
                "tool {} {}: {:?}{}",
                t.tool_name,
                t.tool_call_id,
                t.phase,
                if t.is_error { " error" } else { "" }
            ),
            ItemBody::Raw {
                records,
                quiet,
                label,
                ..
            } => format!(
                "{} {} x{}",
                if *quiet { "quiet" } else { "raw" },
                label,
                records.len()
            ),
            ItemBody::Message { role, text, .. } => format!("{role} message: {text}"),
            ItemBody::Text { text } => format!("text: {text}"),
            ItemBody::Notice { level, text, .. } => format!("{level:?}: {text}"),
            other => format!("{other:?}"),
        })
        .collect()
}

/// The recorded turns: replayed prompts as user items, the lines of one
/// message in one assistant item until a tool call comes between, tool
/// items finished by their results (an error when `is_error`), a tool
/// still running when an error result ends the run interrupted, the
/// omitted partial messages left out, `init` and a successful result as
/// gray rows, a rate limit event whose status is not `allowed` and
/// another `system` line raw (by subtype), and the error result as a
/// notice.
#[test]
fn the_fixture_becomes_the_common_transcript() {
    let t = session();
    assert_eq!(
        shape(&t),
        [
            "quiet system/init x1",
            "user: List the files and read README.md",
            "assistant: thinking The user wants the files first. | text I'll list the files first.",
            "tool Bash toolu_01: Done",
            "quiet rate_limit_event x1",
            "tool Read toolu_02: Done",
            "assistant: text There are two entries, README.md and src. README.md says: A small example.",
            "quiet result x1",
            "quiet system/init x1",
            "user: Delete src",
            "tool Bash toolu_03: Done error",
            "assistant: text I could not delete src: the permission was denied.",
            "quiet result x1",
            "raw system/compact_boundary x1",
            "quiet system/init x1",
            "user: Keep going",
            "tool Bash toolu_04: Interrupted",
            "Error: the run failed: error_max_turns",
        ]
    );
    assert!(!t.streaming);
    // The model of the last `init`, the cost of the last result.
    assert_eq!(t.claude().model.as_deref(), Some("claude-opus-4-1"));
    assert_eq!(t.claude().cost_usd, Some(0.0342));
}

/// Tool items show their arguments and results as pi's do: the input as
/// the arguments, the result's text (a string or text blocks).
#[test]
fn tool_items_have_their_input_and_result() {
    let t = session();
    let tool = |id: &str| {
        t.items
            .iter()
            .find(|i| matches!(&i.body, ItemBody::Tool(x) if x.tool_call_id == id))
            .unwrap()
            .to_value()
    };
    let ls = tool("toolu_01");
    assert_eq!(ls["kind"], "tool");
    assert_eq!(ls["tool_name"], "Bash");
    assert_eq!(
        ls["args"],
        json!({"command": "ls", "description": "List files"})
    );
    assert_eq!(ls["summary"], "List files");
    assert_eq!(ls["result_text"], "README.md\nsrc");
    assert_eq!(ls["status"], "done");
    let read = tool("toolu_02");
    assert_eq!(read["file"], "/home/u/proj/README.md");
    assert_eq!(
        read["result_text"],
        "     1\t# Project\n     2\tA small example."
    );
    let rm = tool("toolu_03");
    assert_eq!(rm["is_error"], true);
    assert_eq!(rm["status"], "error");
    assert_eq!(
        rm["result"],
        json!({"content": [{"type": "text",
            "text": "Claude requested permissions to use Bash, but you haven't granted it yet."}]})
    );
    assert_eq!(tool("toolu_04")["status"], "interrupted");
    // The raw item's `type` is the line's (what a component's
    // `match.type` compares).
    let raw = t
        .items
        .iter()
        .rfind(|i| matches!(i.body, ItemBody::Raw { quiet: false, .. }))
        .unwrap()
        .to_value();
    assert_eq!(raw["type"], "system");
    assert_eq!(raw["record"]["subtype"], "compact_boundary");
}

/// What a babysit that leaves out the omitted lines (`TRANSCRIPT_SKIP`)
/// sends gives the same transcript.
#[test]
fn the_ignored_lines_change_nothing() {
    let all = session();
    let kept: Vec<&str> = SESSION
        .lines()
        .filter(|l| !l.contains("\"type\":\"stream_event\""))
        .collect();
    assert!(kept.len() < SESSION.lines().count());
    assert_eq!(transcript(&kept).items, all.items);
}

/// A run starts with `init` (the start of a turn) or, read from a turn's
/// middle, the first prompt or assistant line after the last one ended,
/// and ends with a `result`; Claude's own user text is a message.
#[test]
fn runs_start_with_their_first_line_and_end_with_the_result() {
    let mut t = Transcript::for_agent(AgentId::Claude);
    apply(
        &mut t,
        json!({"type": "system", "subtype": "init", "model": "m1"}),
    );
    assert!(t.streaming);
    assert_eq!(shape(&t), ["quiet system/init x1"]);
    t.items.clear();
    t.settle();
    apply(
        &mut t,
        json!({"type": "user", "isReplay": true,
            "message": {"role": "user", "content": [{"type": "text", "text": "hi"}]}}),
    );
    assert!(t.streaming);
    apply(
        &mut t,
        json!({"type": "result", "subtype": "success", "is_error": false,
        "result": "done", "total_cost_usd": 0.5}),
    );
    assert!(!t.streaming);
    // Without `--replay-user-messages` the first assistant line starts it.
    apply(
        &mut t,
        json!({"type": "assistant", "message": {"id": "m", "content": [{"type": "text", "text": "a"}]}}),
    );
    assert!(t.streaming);
    // A string content is a user item too.
    apply(
        &mut t,
        json!({"type": "user", "isReplay": true, "message": {"role": "user", "content": "plain"}}),
    );
    // Text Claude writes as the user (not a replayed prompt) is a message.
    apply(
        &mut t,
        json!({"type": "user", "message": {"role": "user",
            "content": [{"type": "text", "text": "[Request interrupted by user for tool use]"}]}}),
    );
    assert_eq!(
        shape(&t),
        [
            "user: hi",
            "quiet result x1",
            "assistant: text a",
            "user: plain",
            "user message: [Request interrupted by user for tool use]",
        ]
    );
}

/// The lines of one message share an item only while it is the last one:
/// after a tool call, its next block starts another, so items keep the
/// order of the output. Another message starts its own.
#[test]
fn lines_of_one_message_share_an_item_while_it_is_last() {
    let mut t = Transcript::for_agent(AgentId::Claude);
    let block =
        |id: &str, b: Value| json!({"type": "assistant", "message": {"id": id, "content": [b]}});
    apply(&mut t, block("m1", json!({"type": "text", "text": "one"})));
    apply(&mut t, block("m1", json!({"type": "text", "text": "two"})));
    apply(
        &mut t,
        block(
            "m1",
            json!({"type": "tool_use", "id": "t1", "name": "Read", "input": {}}),
        ),
    );
    apply(
        &mut t,
        block("m1", json!({"type": "text", "text": "three"})),
    );
    apply(&mut t, block("m2", json!({"type": "text", "text": "four"})));
    apply(
        &mut t,
        block("m2", json!({"type": "redacted_thinking", "data": "x"})),
    );
    assert_eq!(
        shape(&t),
        [
            "assistant: text one | text two",
            "tool Read t1: Running",
            "assistant: text three",
            "assistant: text four | other \"redacted_thinking\"",
        ]
    );
    assert_eq!(t.items[0].to_value()["text"], "one\n\ntwo");
}

/// A result whose tool call came before the transcript's start gets a tool
/// item of its own; an image block becomes the common image block.
#[test]
fn results_without_their_call_and_images() {
    let mut t = Transcript::for_agent(AgentId::Claude);
    apply(
        &mut t,
        json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "early", "content": [
                {"type": "text", "text": "a screenshot"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBO"}}
            ]}
        ]}}),
    );
    let ItemBody::Tool(tool) = &t.items[0].body else {
        panic!("{:?}", t.items)
    };
    assert_eq!(tool.tool_call_id, "early");
    assert_eq!(tool.phase, ToolPhase::Done);
    assert_eq!(
        tool.result,
        Some(json!({"content": [
            {"type": "text", "text": "a screenshot"},
            {"type": "image", "data": "iVBO", "mimeType": "image/png"}
        ]}))
    );
    let v = t.items[0].to_value();
    assert_eq!(v["result_text"], "a screenshot\n[image image/png]");
    assert_eq!(
        v["result_image_lines"],
        json!([{"line": 2, "mime_type": "image/png"}])
    );
    assert_eq!(v["has_images"], true);
}

/// Unknown lines show raw, grouped by type as pi's unknown records are;
/// a line that is not JSON is text; an error result without a text says
/// its subtype.
#[test]
fn unknown_lines_text_and_error_results() {
    let mut t = Transcript::for_agent(AgentId::Claude);
    apply(
        &mut t,
        json!({"type": "control_request", "request_id": "1"}),
    );
    apply(
        &mut t,
        json!({"type": "control_request", "request_id": "2"}),
    );
    apply(&mut t, json!({"no_type": true}));
    t.apply_line(b"Warning: something on stderr");
    apply(
        &mut t,
        json!({"type": "result", "subtype": "error_during_execution", "is_error": true,
            "errors": ["API Error: 500"]}),
    );
    apply(
        &mut t,
        json!({"type": "result", "subtype": "error_max_turns", "is_error": true}),
    );
    assert_eq!(
        shape(&t),
        [
            "raw control_request x2",
            "raw record x1",
            "text: Warning: something on stderr",
            "Error: the run failed: API Error: 500",
            "Error: the run failed: error_max_turns",
        ]
    );
    let ItemBody::Raw { records, .. } = &t.items[0].body else {
        unreachable!()
    };
    assert_eq!(records.len(), 2, "grouped");
    assert!(matches!(
        t.items[3].body,
        ItemBody::Notice {
            level: NoticeLevel::Error,
            ..
        }
    ));
}

/// `$.current` has the common shape: the status line has the model and
/// the cost; Claude's own section is there, pi's is null.
#[test]
fn the_sections_have_the_model_and_the_cost() {
    let v = session().to_value();
    assert_eq!(v["stats"]["available"], true);
    assert_eq!(v["stats"]["model_text"], "claude-opus-4-1");
    assert_eq!(v["stats"]["cost_text"], "$0.034 (sub)");
    // The fixture's results have no `modelUsage`: no window.
    assert_eq!(
        v["stats"]["line"],
        "$0.034 (sub) 2.2k context  claude-opus-4-1"
    );
    assert_eq!(v["stats"]["context_text"], "2.2k context");
    assert_eq!(v["footer"]["text"], "$0.034 (sub) 2.2k context");
    // Claude's own section, and none of pi's.
    assert_eq!(v["claude"], json!({}));
    assert_eq!(v["pi"], Value::Null);
    assert_eq!(v["streaming"], false);
    // An empty transcript has no status line.
    let empty = Transcript::for_agent(AgentId::Claude).to_value();
    assert_eq!(empty["stats"]["available"], false);
    assert_eq!(empty["footer"]["text"], "");
    // The same keys as a pi transcript's.
    let pi = Transcript::new().to_value();
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&v), keys(&pi));
    for k in ["stats", "footer"] {
        assert_eq!(keys(&v[k]), keys(&pi[k]), "{k}");
    }
}

const REAL_MODEL_SETTINGS: &str =
    include_str!("../../../tests/fixtures/claude-real-model-settings.jsonl");

/// `init` names the model but no effort (it has none, see
/// `claude-real.README.md`): before any answer the model settings have the
/// model alone, and no options.
#[test]
fn init_names_the_model_and_no_effort() {
    let mut t = transcript(&[]);
    apply(
        &mut t,
        json!({"type": "system", "subtype": "init", "model": "claude-x",
            "per_turn_effort_active": true}),
    );
    let s = serde_json::to_value(t.model_settings()).unwrap();
    assert_eq!(
        s,
        json!({
            "model": {"value": "claude-x", "id": "claude-x", "label": "claude-x",
                "qualified_id": "claude-x"},
            "thinking": null,
            "models": [],
            "thinking_levels": [],
        })
    );
}

/// The model settings from Claude's real answers (2.1.353): the models of
/// `initialize`, the model and the effort `get_settings` says are in use,
/// the model `set_model` switched to; the effort levels are the model's in
/// use. Each answer is a gray row.
#[test]
fn model_settings_from_real_answers() {
    let lines: Vec<&str> = REAL_MODEL_SETTINGS.lines().collect();
    // `initialize` and the first `get_settings`: Sonnet 5.5, which is not
    // among the recorded options, at medium.
    let t = transcript(&lines[..2]);
    let s = t.model_settings();
    let model = s.model.clone().unwrap();
    assert_eq!(model.id, "claude-sonnet-5-5");
    assert_eq!(
        (model.value.as_str(), model.label.as_str()),
        ("claude-sonnet-5-5", "claude-sonnet-5-5")
    );
    assert_eq!(s.thinking.clone().unwrap().value, "medium");
    let options: Vec<_> = s
        .models
        .iter()
        .map(|m| (m.value.as_str(), m.id.as_str(), m.label.as_str(), m.checked))
        .collect();
    assert_eq!(
        options,
        [
            ("default", "claude-opus-5-5", "Default (recommended)", false),
            ("opus", "claude-opus-5-5", "Opus 5.5", false),
            ("haiku", "claude-haiku-5-5", "Haiku 5.5", false),
        ]
    );
    assert!(s.thinking_levels.is_empty());
    assert!(t.items.iter().all(|i| i.quiet()), "gray rows");
    // `set_model`'s answer: Haiku, still at the effort known.
    let t = transcript(&lines[..3]);
    let s = t.model_settings();
    let model = s.model.unwrap();
    assert_eq!(
        (model.value.as_str(), model.label.as_str()),
        ("haiku", "Haiku 5.5")
    );
    assert!(s.models.iter().any(|m| m.value == "haiku" && m.checked));
    // `apply_flag_settings` answers `{}`; the next `get_settings` has low.
    let t = transcript(&lines);
    let s = t.model_settings();
    assert_eq!(s.thinking.as_ref().unwrap().value, "low");
    let levels: Vec<_> = s
        .thinking_levels
        .iter()
        .map(|l| (l.value.as_str(), l.checked))
        .collect();
    assert_eq!(
        levels,
        [
            ("low", true),
            ("medium", false),
            ("high", false),
            ("xhigh", false),
            ("max", false)
        ]
    );
    assert!(s.offers_thinking("max"));
    assert!(s.offers_model("opus"));
    assert_eq!(
        t.to_value()["stats"]["model_text"],
        "claude-haiku-5-5 \u{2022} low"
    );
}

/// A failed answer changes nothing; a model without effort has no levels;
/// a rebuild without the answers keeps those of the transcript before.
#[test]
fn model_settings_edge_cases() {
    let mut t = transcript(&[]);
    apply(
        &mut t,
        json!({"type": "control_response", "response": {"subtype": "error",
            "request_id": "x", "error": "nope", "response": {"applied": {"effort": "max"}}}}),
    );
    assert_eq!(t.model_settings().thinking, None);
    apply(
        &mut t,
        json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": "i", "response": {"models": [
                {"value": "plain", "resolvedModel": "claude-plain", "supportsEffort": false,
                 "supportedEffortLevels": ["low"]}]}}}),
    );
    apply(
        &mut t,
        json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": "g", "response": {"applied": {"model": "claude-plain", "effort": null}}}}),
    );
    let s = t.model_settings();
    assert_eq!(s.model.unwrap().label, "plain");
    assert_eq!(s.thinking, None);
    assert!(s.thinking_levels.is_empty());
    let old = t.agent.clone();
    let mut rebuilt = transcript(&[]);
    rebuilt.agent.keep_status_of(&old);
    assert_eq!(rebuilt.model_settings(), t.model_settings());
}

/// The status line from Claude's real output (Claude Code 2.1.352, the
/// last turn of a recorded session, trimmed): the cost of the latest
/// result with ` (sub)` when `init` says `apiKeySource: "none"`, the
/// context of the latest main-conversation assistant usage of the window
/// in the result's `modelUsage`, the model; a Task tool's sidechain usage
/// does not count.
#[test]
fn the_status_line_has_the_context_and_the_subscription() {
    let mut t = Transcript::for_agent(AgentId::Claude);
    apply(
        &mut t,
        json!({"type": "system", "subtype": "init", "model": "claude-haiku-5-5",
            "apiKeySource": "none"}),
    );
    let usage = json!({"input_tokens": 2, "cache_creation_input_tokens": 331,
        "cache_read_input_tokens": 31715, "output_tokens": 5});
    apply(
        &mut t,
        json!({"type": "assistant", "parent_tool_use_id": null, "message": {"id": "m1",
            "model": "claude-haiku-5-5", "content": [{"type": "text", "text": "hi"}],
            "usage": usage}}),
    );
    // Before a result: no cost and no window yet.
    let v = t.to_value();
    assert_eq!(v["stats"]["context_text"], "32k context");
    assert_eq!(v["stats"]["cost_text"], "");
    apply(
        &mut t,
        json!({"type": "assistant", "parent_tool_use_id": "toolu_1", "message": {"id": "m2",
            "content": [{"type": "text", "text": "side"}],
            "usage": {"input_tokens": 900000, "output_tokens": 1}}}),
    );
    apply(
        &mut t,
        json!({"type": "result", "subtype": "success", "is_error": false,
            "total_cost_usd": 0.005468690000000001,
            "modelUsage": {"claude-haiku-5-5": {"contextWindow": 1000000, "costBasis": "list"}}}),
    );
    let v = t.to_value();
    assert_eq!(v["stats"]["cost_text"], "$0.005 (sub)");
    assert_eq!(v["stats"]["context_text"], "3.2%/1.0M");
    assert_eq!(v["stats"]["context_percent_text"], "3%");
    assert_eq!(v["stats"]["model_text"], "claude-haiku-5-5");
    assert_eq!(v["stats"]["text"], "$0.005 (sub) 3.2%/1.0M");
    assert_eq!(
        v["stats"]["line"],
        "$0.005 (sub) 3.2%/1.0M  claude-haiku-5-5"
    );
    assert_eq!(v["stats"]["context_warning"], false);
    // Another login type: no ` (sub)`; the effort in use follows the model.
    apply(
        &mut t,
        json!({"type": "system", "subtype": "init", "model": "claude-haiku-5-5",
            "apiKeySource": "ANTHROPIC_API_KEY"}),
    );
    apply(
        &mut t,
        json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": "g", "response": {"applied": {"model": "claude-haiku-5-5",
            "effort": "high"}}}}),
    );
    let v = t.to_value();
    assert_eq!(v["stats"]["cost_text"], "$0.005");
    assert_eq!(v["stats"]["model_text"], "claude-haiku-5-5 \u{2022} high");
    // Over 90 % of the window is an error.
    apply(
        &mut t,
        json!({"type": "assistant", "parent_tool_use_id": null, "message": {"id": "m3",
            "content": [{"type": "text", "text": "big"}],
            "usage": {"input_tokens": 950000, "output_tokens": 1}}}),
    );
    assert_eq!(t.to_value()["stats"]["context_error"], true);
}

/// Recorded with `--replay-user-messages`: four tasks (a plain answer; a
/// Bash call with a message written while it runs, taken into the turn;
/// a Bash call interrupted; a plain answer), then an interrupt while idle.
/// Hooks, `init`, successful results, tasks, an `allowed` rate limit and
/// the interrupts' `control_response` are gray rows; prompts are user
/// items; Claude's interrupt text is a user message, and the interrupted
/// run an info notice, not an error.
#[test]
fn recorded_output_with_replayed_prompts() {
    let t = real(REAL_REPLAY);
    let shown: Vec<String> = shape(&t)
        .into_iter()
        .filter(|s| !s.starts_with("quiet "))
        .map(|s| s.chars().take(48).collect())
        .collect();
    assert_eq!(
        shown,
        [
            "user: Reply with exactly: hello one",
            "assistant: text hello one",
            "user: Use the Bash tool to run `sleep 4; ls` in ",
            "tool Bash toolu_019sugqkhxckedR5sxEVTpRo: Done",
            "user: Also, at the end of your answer, add the w",
            "assistant: text The files in the current directo",
            "user: Use the Bash tool to run `sleep 30; echo f",
            "tool Bash toolu_01LP3ietyE7MCyoXo3ZCremY: Done e",
            "user message: [Request interrupted by user for t",
            "Info: interrupted",
            "user: Reply with exactly: hello four",
            "assistant: text hello four",
        ]
    );
    let quiet: Vec<String> = shape(&t)
        .into_iter()
        .filter(|s| s.starts_with("quiet "))
        .collect();
    assert_eq!(quiet[0], "quiet system/hook_started x2");
    assert_eq!(quiet[1], "quiet system/hook_response x2");
    assert!(quiet.contains(&"quiet rate_limit_event x1".to_owned()));
    assert!(quiet.contains(&"quiet control_response x1".to_owned()));
    assert!(quiet.contains(&"quiet system/task_started x1".to_owned()));
    assert!(!t.items.iter().any(|i| matches!(
        &i.body,
        ItemBody::Raw { quiet: false, .. }
            | ItemBody::Notice {
                level: NoticeLevel::Error,
                ..
            }
    )));
    assert!(!t.streaming);
    let v = t.to_value();
    assert_eq!(v["stats"]["cost_text"], "$0.005 (sub)");
    assert_eq!(v["stats"]["model_text"], "claude-haiku-5-5");
    assert!(
        v["stats"]["context_text"]
            .as_str()
            .unwrap()
            .ends_with("%/1.0M")
    );
}

/// Without `--replay-user-messages` Claude prints no prompt: only its
/// answers, tools and own interrupt text show; the cost and context are
/// the same as with it.
#[test]
fn recorded_output_without_replayed_prompts() {
    let t = real(REAL_PLAIN);
    assert!(
        !t.items
            .iter()
            .any(|i| matches!(i.body, ItemBody::User { .. }))
    );
    let shown: Vec<String> = shape(&t)
        .into_iter()
        .filter(|s| {
            !s.starts_with("quiet ") && !s.starts_with("tool ") && !s.starts_with("assistant")
        })
        .collect();
    assert_eq!(
        shown,
        [
            "user message: [Request interrupted by user for tool use]",
            "Info: interrupted",
        ]
    );
    let v = t.to_value();
    assert_eq!(v["stats"]["cost_text"], "$0.005 (sub)");
    assert_eq!(v["stats"]["context_text"], "3.2%/1.0M");
}

/// A message written while a tool runs, then an interrupt: the message is
/// not taken back; it starts the next turn after the interrupt's result.
/// Thinking token estimates are gray rows. A run starts at each `init`.
#[test]
fn recorded_output_with_a_message_queued_before_an_interrupt() {
    let mut t = Transcript::for_agent(AgentId::Claude);
    let mut streaming_at_init = Vec::new();
    for l in REAL_QUEUED.lines() {
        t.apply_line(l.as_bytes());
        if l.contains("\"subtype\":\"init\"") {
            streaming_at_init.push(t.streaming);
        }
    }
    assert_eq!(streaming_at_init, [true, true]);
    let s = shape(&t);
    let at = |p: &str| s.iter().position(|x| x.starts_with(p)).unwrap();
    assert!(at("Info: interrupted") < at("user: Then also say the word mango."));
    assert!(s.contains(&"quiet system/thinking_tokens x2".to_owned()));
    assert!(!t.streaming);
}

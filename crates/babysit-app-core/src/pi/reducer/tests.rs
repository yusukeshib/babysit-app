use super::*;
use crate::agent::request::PendingRequest;
use crate::framing::Framer;
use crate::transcript::data::{cap_lines, edit_diff, format_duration, result_is_code, tool_kind};
use crate::transcript::{SUB_BITS, SUB_MASK, one_line};
use crate::ui::DataUses;

const FIXTURE: &[u8] = include_bytes!("../../../tests/fixtures/pi-session.jsonl");
/// Recorded on yusuke-t4-3 (pi 1.9.0): a shell tool call with output, a read
/// of a missing file (tool error), a steering message sent during a tool
/// call (`queue_update`), and a run aborted during a tool execution.
const TOOLS_FIXTURE: &[u8] = include_bytes!("../../../tests/fixtures/pi-session-tools.jsonl");

fn lines_of(bytes: &[u8]) -> Vec<Line> {
    let mut f = Framer::new(0);
    f.push(bytes)
        .into_iter()
        .map(|fr| Line::parse(&fr.bytes))
        .collect()
}

fn fixture_lines() -> Vec<Line> {
    lines_of(FIXTURE)
}

fn line(v: Value) -> Line {
    Line::parse(v.to_string().as_bytes())
}

fn replay(lines: &[Line]) -> Transcript {
    let mut t = Transcript::new();
    for l in lines {
        apply(&mut t, l);
    }
    t
}

fn assistants(t: &Transcript) -> Vec<(String, String)> {
    t.items
        .iter()
        .filter(|i| matches!(i.body, ItemBody::Assistant { .. }))
        .map(|i| {
            let v = i.to_value();
            (
                v["text"].as_str().unwrap().to_owned(),
                v["thinking"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn tools(t: &Transcript) -> Vec<Value> {
    t.items
        .iter()
        .filter(|i| matches!(i.body, ItemBody::Tool(_)))
        .map(Item::to_value)
        .collect()
}

/// The kinds of the items but the rows of records pi's terminal interface
/// does not show (`turn_start`, command responses, ...; see
/// `every_record_is_shown`).
fn kinds(t: &Transcript) -> Vec<String> {
    content(t)
        .map(|i| i.to_value()["kind"].as_str().unwrap().to_owned())
        .collect()
}

/// The items but the rows of records pi's terminal interface does not
/// show.
fn content(t: &Transcript) -> impl Iterator<Item = &Item> {
    t.items.iter().filter(|i| !is_event_row(i))
}

fn is_event_row(i: &Item) -> bool {
    let row = matches!(&i.body, ItemBody::Raw { reason, .. } if reason == NOT_SHOWN_BY_PI);
    assert_eq!(row, matches!(i.body, ItemBody::Raw { .. }) && i.quiet());
    row
}

/// Every record is shown: those that change no item (pi's terminal
/// interface does not show them) as rows of their own, grouped while
/// consecutive and of one label; only the records a transcript omits
/// (`TRANSCRIPT_SKIP`, duplicates of what it shows) are not.
#[test]
fn every_record_is_shown() {
    let mut t = Transcript::new();
    for r in [
        json!({"type": "agent_start"}),
        json!({"type": "turn_start"}),
        json!({"type": "turn_start"}),
        json!({"type": "response", "id": "x", "command": "get_state", "success": true,
            "data": {}}),
        json!({"type": "thinking_level_changed", "level": "high"}),
        json!({"type": "queue_update", "steering": [], "followUp": []}),
        json!({"type": "entry_appended", "entry": {"type": "usage", "kind": "cache_warm"}}),
        json!({"type": "turn_end", "message": {"role": "assistant", "content": []},
            "toolResults": []}),
        json!({"type": "agent_end", "messages": []}),
        json!({"type": "response", "id": "y", "command": "get_messages", "success": true,
            "data": {"messages": []}}),
        json!({"type": "agent_settled", "aborted": false}),
    ] {
        apply(&mut t, &line(r));
    }
    // The preview as JSON: its key order follows serde_json's features.
    let json = |s: &str| serde_json::from_str::<Value>(s).unwrap_or(Value::Null);
    let rows: Vec<(String, u64, Value)> = t
        .items
        .iter()
        .map(|i| {
            let v = i.to_value();
            (
                v["label"].as_str().unwrap().to_owned(),
                v["count"].as_u64().unwrap(),
                json(v["preview"].as_str().unwrap()),
            )
        })
        .collect();
    let row = |label: &str, count: u64, preview: &str| (label.to_owned(), count, json(preview));
    assert_eq!(
        rows,
        [
            row("agent_start", 1, ""),
            row("turn_start", 2, ""),
            row(
                "response",
                1,
                r#"{"command":"get_state","data":{},"id":"x","success":true}"#
            ),
            row("thinking_level_changed", 1, r#"{"level":"high"}"#),
            row("queue_update", 1, r#"{"followUp":[],"steering":[]}"#),
            row("usage", 1, r#"{"kind":"cache_warm"}"#),
            row("agent_settled", 1, r#"{"aborted":false}"#),
        ]
    );
    // All are what pi's terminal interface does not show: the user may
    // leave them out.
    assert!(t.items.iter().all(Item::quiet), "{:#?}", t.items);
}

#[test]
fn fixture_full_stream() {
    let t = replay(&fixture_lines());
    assert!(!t.streaming);
    let users: Vec<_> = t
        .items
        .iter()
        .filter_map(|i| match &i.body {
            ItemBody::User { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(users.len(), 3);
    assert_eq!(users[0], "say hi in one word");
    let a = assistants(&t);
    assert_eq!(a[0].0, "Hi");
    assert_eq!(a.last().unwrap().0, "No");
    assert!(a.last().unwrap().1.contains("17 times"));
    // The bash prompt produced one tool item with output, args and duration.
    let tools = tools(&t);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["status"], "done");
    // The call states its purpose: that is the summary, the command is
    // in the arguments.
    assert_eq!(tools[0]["summary"], "Run echo hi as requested");
    assert_eq!(tools[0]["args"]["command"], "echo hi");
    assert_eq!(tools[0]["duration_ms"], 107);
    assert!(tools[0]["result_text"].as_str().unwrap().contains("hi"));
    // No streaming assistant left open.
    assert!(t.items.iter().all(|i| !matches!(
        i.body,
        ItemBody::Assistant {
            streaming: true,
            ..
        }
    )));
    assert!(t.pi().state.is_some());
    assert_eq!(
        t.pi().extension.widgets["process-uptime"],
        Widget {
            lines: vec!["Uptime: 0h 01m".into()],
            below: true
        }
    );
    // setStatus without statusText clears (nothing was set).
    assert!(t.pi().extension.statuses.is_empty());
}

#[test]
fn tools_fixture_tool_calls_errors_steering_and_abort() {
    let lines = lines_of(TOOLS_FIXTURE);
    let t = replay(&lines);
    assert!(!t.streaming);
    let tools = tools(&t);
    let summary: Vec<_> = tools
        .iter()
        .map(|v| {
            (
                v["summary"].as_str().unwrap(),
                v["status"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("Run the requested echo commands", "done"),
            ("/nonexistent/pi-deck-missing.txt", "error"),
            ("Run the requested sleep and echo command", "done"),
            ("Run the requested 40-second sleep then echo", "error"),
        ]
    );
    assert_eq!(tools[1]["tool_name"], "read");
    // Shell output, with the duration from tool_execution_end.
    assert!(
        tools[0]["result_text"]
            .as_str()
            .unwrap()
            .ends_with("hi\nthere")
    );
    assert_eq!(tools[0]["duration_ms"], 114);
    assert_eq!(tools[0]["succeeded"], true);
    // The missing file.
    assert_eq!(tools[1]["is_error"], true);
    assert!(
        tools[1]["result_text"]
            .as_str()
            .unwrap()
            .starts_with("ENOENT")
    );
    assert_eq!(tools[1]["status_text"], "error · 2 ms");
    assert_eq!(tools[1]["args"]["path"], "/nonexistent/pi-deck-missing.txt");
    // The aborted tool reports an error result.
    assert!(
        tools[3]["result_text"]
            .as_str()
            .unwrap()
            .contains("interrupted")
    );

    // The aborted assistant message and the notice after it.
    let last_assistant = t
        .items
        .iter()
        .rev()
        .find(|i| matches!(i.body, ItemBody::Assistant { .. }))
        .unwrap()
        .to_value();
    assert_eq!(last_assistant["stop_reason"], "aborted");
    assert_eq!(last_assistant["error"], "This operation was aborted");
    assert_eq!(last_assistant["has_content"], true);
    let notices: Vec<_> = t
        .items
        .iter()
        .map(Item::to_value)
        .filter(|v| v["kind"] == "notice" && v["text"] == "aborted")
        .collect();
    assert_eq!(notices.len(), 1);

    // The steering message became a user message; the queue is empty again.
    assert!(t.items.iter().any(|i| matches!(
        &i.body,
        ItemBody::User { text } if text == "Also end your reply with the word STEERED."
    )));
    assert_eq!(t.pi().queue, Queue::default());
    // Nothing unknown in a normal session.
    assert!(
        !kinds(&t).iter().any(|k| k == "raw" || k == "text"),
        "{:?}",
        kinds(&t)
    );
    // Every item is ordered: each tool directly follows its assistant
    // message (possibly after notices).
    for (i, item) in t.items.iter().enumerate() {
        if let ItemBody::Tool(tool) = &item.body {
            let owner = t.items[..i]
                .iter()
                .rev()
                .find(|i| !matches!(i.body, ItemBody::Notice { .. } | ItemBody::Tool(_)))
                .unwrap();
            assert!(matches!(owner.body, ItemBody::Assistant { .. }));
            assert_eq!(tool.block.map(|b| b.0), Some(owner.key));
        }
    }
}

#[test]
fn tools_fixture_queue_while_steering() {
    let lines = lines_of(TOOLS_FIXTURE);
    let cut = lines
        .iter()
        .position(|l| matches!(l, Line::Json(r) if r.raw["type"] == "queue_update"))
        .unwrap();
    let t = replay(&lines[..=cut]);
    let q = &t.to_value()["pi"]["queue"];
    assert_eq!(q["pending"], true);
    assert_eq!(
        q["steering_text"],
        "Also end your reply with the word STEERED."
    );
    assert_eq!(tools(&t).pop().unwrap()["status"], "running");
    assert!(t.streaming);
}

#[test]
fn tool_item_follows_the_streamed_tool_call() {
    let lines = fixture_lines();
    let at = |ty: &str| {
        lines
            .iter()
            .position(|l| matches!(l, Line::Json(r) if r.raw["assistantMessageEvent"]["type"] == ty || r.raw["type"] == ty))
            .unwrap()
    };
    // Mid-way through the argument deltas: one tool item, streaming.
    let mid = at("toolcall_delta") + 3;
    let t = replay(&lines[..mid]);
    let tool = tools(&t).pop().unwrap();
    assert_eq!(tool["status"], "streaming");
    assert!(!tool["tool_name"].as_str().unwrap().is_empty());
    assert_eq!(tool["args"], Value::Null);
    assert!(tool["args_text"].as_str().unwrap().starts_with('{'));
    // After toolcall_end: final args, waiting for execution.
    let t = replay(&lines[..=at("toolcall_end")]);
    let tool = tools(&t).pop().unwrap();
    assert_eq!(tool["status"], "pending");
    assert_eq!(tool["args"]["command"], "echo hi");
    // Running after tool_execution_start; the assistant item stays before it.
    let t = replay(&lines[..=at("tool_execution_start")]);
    let tool = tools(&t).pop().unwrap();
    assert_eq!(tool["status"], "running");
    assert_eq!(tool["running"], true);
    let k = kinds(&t);
    let tpos = k.iter().position(|k| k == "tool").unwrap();
    assert_eq!(k[..tpos].iter().filter(|k| *k == "assistant").count(), 2);
}

#[test]
fn streaming_text_accumulates_before_end() {
    let lines = fixture_lines();
    // Stop right after the thinking deltas, before thinking_end.
    let cut = lines
        .iter()
        .position(|l| matches!(l, Line::Json(r) if r.raw["assistantMessageEvent"]["type"] == "thinking_end"))
        .unwrap();
    let t = replay(&lines[..cut]);
    let last = t
        .items
        .iter()
        .rev()
        .find(|i| matches!(i.body, ItemBody::Assistant { .. }))
        .unwrap();
    let v = last.to_value();
    assert_eq!(v["streaming"], true);
    assert!(
        v["thinking"]
            .as_str()
            .unwrap()
            .starts_with("I'm checking whether 391")
    );
    assert!(t.streaming);
}

#[test]
fn placeholder_for_in_flight_stream_is_replaced_by_end() {
    let lines = fixture_lines();
    // Start in the middle of the last assistant message (after a few deltas).
    let start = lines
        .iter()
        .position(|l| matches!(l, Line::Json(r) if r.raw["assistantMessageEvent"]["type"] == "thinking_delta"))
        .unwrap()
        + 2;
    let t = replay(&lines[start..]);
    let a: Vec<_> = t
        .items
        .iter()
        .filter(|i| matches!(i.body, ItemBody::Assistant { .. }))
        .collect();
    assert_eq!(a.len(), 1);
    let v = a[0].to_value();
    assert_eq!(v["placeholder"], false);
    assert_eq!(v["streaming"], false);
    assert_eq!(v["text"], "No");
    assert!(v["thinking"].as_str().unwrap().starts_with("I'm checking"));
}

#[test]
fn tool_call_joined_mid_stream_gets_its_id_at_the_end() {
    let lines = fixture_lines();
    let start = lines
        .iter()
        .position(|l| matches!(l, Line::Json(r) if r.raw["assistantMessageEvent"]["type"] == "toolcall_delta"))
        .unwrap()
        + 2;
    let t = replay(&lines[start..]);
    let tools = tools(&t);
    assert_eq!(tools.len(), 1, "{tools:#?}");
    assert_eq!(tools[0]["status"], "done");
    assert_eq!(tools[0]["args"]["command"], "echo hi");
    assert!(
        tools[0]["tool_call_id"]
            .as_str()
            .unwrap()
            .starts_with("toolu_")
    );
}

#[test]
fn extension_entries_are_shown_raw() {
    let mut t = Transcript::new();
    apply(
        &mut t,
        &Line::parse(br#"{"type":"entry_appended","entry":{"type":"custom","customType":"web-search","data":{}}}"#),
    );
    assert_eq!(t.items.len(), 1, "{:#?}", t.items);
    assert_eq!(t.items[0].to_value()["kind"], json!("raw"));
}

#[test]
fn model_only_custom_messages_are_shown_dimmed() {
    let custom = |display: bool, text: &str| {
        json!({"role": "custom", "customType": "note", "content": text,
            "display": display, "timestamp": 1})
    };
    let mut lines = Vec::new();
    for (display, text) in [(false, "[now: model only]"), (true, "shown")] {
        let m = custom(display, text);
        lines.push(line(json!({"type": "message_start", "message": m})));
        lines.push(line(json!({"type": "message_end", "message": m})));
    }
    // A note an extension appends at a turn boundary.
    lines.push(line(json!({"type": "entry_appended", "entry": {
        "type": "custom_message", "id": "e1", "customType": "note",
        "content": "[now: appended]", "display": false,
        "timestamp": "2026-12-17T11:00:00.000Z"}})));
    let t = replay(&lines);
    let shown: Vec<_> = t
        .items
        .iter()
        .map(|i| {
            let v = i.to_value();
            (
                v["role"].clone(),
                v["text"].clone(),
                v["model_only"].clone(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        vec![
            (json!("custom"), json!("[now: model only]"), json!(true)),
            (json!("custom"), json!("shown"), json!(false)),
            (json!("custom"), json!("[now: appended]"), json!(true)),
        ],
        "{:#?}",
        t.items
    );
    let quiet: Vec<bool> = t.items.iter().map(Item::quiet).collect();
    assert_eq!(quiet, [true, false, true]);
}

#[test]
fn unknown_malformed_and_text_lines_are_shown() {
    let mut t = Transcript::new();
    for raw in [
        &b"{\"type\":\"future_event\",\"x\":1}"[..],
        b"{\"type\":\"future_event\",\"x\":2}",
        b"{\"type\":\"other_event\"}",
        b"{\"type\":\"message_end\",\"message\":\"oops\"}",
        b"Warning: something on stderr",
        b"{\"type\":\"future_event\",\"x\":3}",
    ] {
        apply(&mut t, &Line::parse(raw));
    }
    assert_eq!(kinds(&t), vec!["raw", "raw", "raw", "text", "raw"]);
    // Never left out, whatever the user chose.
    assert!(!t.items.iter().any(Item::quiet));
    // Consecutive unknown records of one type are grouped; none is lost.
    let first = t.items[0].to_value();
    assert_eq!(first["type"], "future_event");
    assert_eq!(first["count"], 2);
    assert_eq!(first["grouped"], true);
    assert_eq!(first["records"][0]["x"], 1);
    assert_eq!(first["record"]["x"], 2);
    assert_eq!(t.items[1].to_value()["count"], 1);
    let malformed = t.items[2].to_value();
    assert!(
        malformed["reason"]
            .as_str()
            .unwrap()
            .starts_with("could not parse")
    );
    assert_eq!(t.items[4].to_value()["count"], 1);
}

/// An info `notify` is pi's status line: a quiet transcript line that the
/// next info replaces while nothing came after it (`showStatus`).
#[test]
fn info_notifications_are_a_replaceable_status_line() {
    let mut t = Transcript::new();
    let info = |id: &str, message: &str| {
        line(
            json!({"type": "extension_ui_request", "id": id, "method": "notify",
            "message": message}),
        )
    };
    apply(
        &mut t,
        &info(
            "n1",
            "Sign in to MCP server \"linear\" in your browser:\nhttps://x",
        ),
    );
    let key = t.items[0].key;
    apply(&mut t, &info("n2", "Signed in to MCP server \"linear\"."));
    assert_eq!(kinds(&t), vec!["notice"]);
    let v = t.items[0].to_value();
    assert_eq!(v["level"], "info");
    assert_eq!(v["is_info"], true);
    assert_eq!(v["text"], "Signed in to MCP server \"linear\".");
    assert_eq!(t.items[0].key, key, "replaced in place");

    // Anything after it ends the line: the next info is a new one.
    apply(
        &mut t,
        &line(
            json!({"type": "extension_ui_request", "id": "d1", "method": "select",
            "title": "MCP server", "options": ["notion"]}),
        ),
    );
    apply(&mut t, &info("n3", "Signed in to MCP server \"notion\"."));
    // The engine's own info notices are not replaced by it.
    t.push_notice(NoticeLevel::Info, "reconnected");
    apply(&mut t, &info("n4", "later"));
    assert_eq!(
        kinds(&t),
        vec!["notice", "request", "notice", "notice", "notice"]
    );
    assert_eq!(
        t.items[2].to_value()["text"],
        "Signed in to MCP server \"notion\"."
    );
    assert_eq!(t.items[3].to_value()["text"], "reconnected");
    assert_eq!(t.items[4].to_value()["text"], "later");
}

#[test]
fn extension_dialogs_and_fire_and_forget_requests() {
    let mut t = Transcript::new();
    for v in [
        json!({"type": "extension_ui_request", "id": "d1", "method": "select",
            "title": "Allow dangerous command?", "options": ["Allow", "Block"], "timeout": 10000}),
        json!({"type": "extension_ui_request", "id": "d2", "method": "confirm",
            "title": "Clear session?", "message": "All messages will be lost."}),
        json!({"type": "extension_ui_request", "id": "n1", "method": "notify",
            "message": "Command blocked", "notifyType": "warning"}),
        json!({"type": "extension_ui_request", "id": "s1", "method": "setStatus",
            "statusKey": "ext", "statusText": "Turn 3 running..."}),
        json!({"type": "extension_ui_request", "id": "s2", "method": "setStatus",
            "statusKey": "other", "statusText": "ok"}),
        json!({"type": "extension_ui_request", "id": "w1", "method": "setWidget",
            "widgetKey": "w", "widgetLines": ["--- W ---", "Line 1"]}),
        json!({"type": "extension_ui_request", "id": "t1", "method": "setTitle", "title": "pi - proj"}),
        json!({"type": "extension_ui_request", "id": "e1", "method": "set_editor_text", "text": "prefilled"}),
        json!({"type": "extension_ui_request", "id": "x1", "method": "hologram"}),
    ] {
        apply(&mut t, &line(v));
    }
    assert_eq!(
        kinds(&t),
        vec!["request", "request", "notice", "notice", "notice", "raw"]
    );
    let select = t.items[0].to_value();
    assert_eq!(select["request_id"], "d1");
    assert_eq!(select["method"], "select");
    assert_eq!(select["title"], "Allow dangerous command?");
    assert_eq!(select["options_text"], "Allow · Block");
    assert_eq!(select["timeout_ms"], 10000);
    assert_eq!(select["pending"], true);
    assert_eq!(
        t.items[1].to_value()["message"],
        "All messages will be lost."
    );
    assert_eq!(t.items[2].to_value()["level"], "warning");
    assert!(
        t.items[3].to_value()["text"]
            .as_str()
            .unwrap()
            .contains("pi - proj")
    );
    assert!(
        t.items[4].to_value()["text"]
            .as_str()
            .unwrap()
            .contains("prefilled")
    );

    let v = t.to_value();
    assert_eq!(
        v["pi"]["extension"]["status_text"],
        "Turn 3 running... · ok"
    );
    assert_eq!(
        v["pi"]["extension"]["widgets_above_text"],
        "--- W ---\nLine 1"
    );
    assert_eq!(v["pi"]["extension"]["title"], "pi - proj");
    assert_eq!(v["pi"]["extension"]["visible"], true);

    // Clearing.
    for v in [
        json!({"type": "extension_ui_request", "id": "s3", "method": "setStatus", "statusKey": "ext"}),
        json!({"type": "extension_ui_request", "id": "w2", "method": "setWidget", "widgetKey": "w"}),
    ] {
        apply(&mut t, &line(v));
    }
    assert_eq!(t.to_value()["pi"]["extension"]["status_text"], "ok");
    assert_eq!(t.to_value()["pi"]["extension"]["widgets_above_text"], "");

    // Answering a dialog marks it.
    assert!(t.request_answered("d1", &crate::pi::rpc::command::extension_ui_cancel("d1")));
    assert!(!t.request_answered("nope", &json!({"cancelled": true})));
    let select = t.items[0].to_value();
    assert_eq!(select["response"], "cancelled");
    assert_eq!(select["pending"], false);
}

#[test]
fn queue_updates_replace_the_queue() {
    let mut t = Transcript::new();
    apply(
        &mut t,
        &line(
            json!({"type": "queue_update", "steering": ["go left", "and\nthen right"], "followUp": ["sum up"]}),
        ),
    );
    assert!(kinds(&t).is_empty(), "queue updates are state, not items");
    let q = &t.to_value()["pi"]["queue"];
    assert_eq!(q["pending"], true);
    assert_eq!(q["steering_text"], "go left\nand…");
    assert_eq!(q["follow_up"], json!(["sum up"]));
    apply(
        &mut t,
        &line(json!({"type": "queue_update", "steering": [], "followUp": []})),
    );
    assert_eq!(t.to_value()["pi"]["queue"]["pending"], false);
    // A malformed queue update is shown raw.
    apply(
        &mut t,
        &line(json!({"type": "queue_update", "steering": 3})),
    );
    assert_eq!(kinds(&t), vec!["raw"]);
}

#[test]
fn settle_interrupts_unfinished_tools() {
    let mut t = Transcript::new();
    for v in [
        json!({"type": "agent_start"}),
        json!({"type": "tool_execution_start", "toolCallId": "c1", "toolName": "bash",
            "args": {"command": "sleep 40"}}),
        json!({"type": "tool_execution_update", "toolCallId": "c1", "toolName": "bash",
            "partialResult": {"content": [{"type": "text", "text": "partial"}]}}),
    ] {
        apply(&mut t, &line(v));
    }
    let tool = tools(&t).pop().unwrap();
    assert_eq!(tool["status"], "running");
    assert_eq!(tool["result_text"], "partial");
    apply(
        &mut t,
        &line(json!({"type": "agent_settled", "aborted": true})),
    );
    let tool = tools(&t).pop().unwrap();
    assert_eq!(tool["status"], "interrupted");
    assert_eq!(tool["done"], true);
    assert!(!t.streaming);
}

#[test]
fn tool_results_flag_images() {
    let mut t = Transcript::new();
    for v in [
        json!({"type": "tool_execution_start", "toolCallId": "c1", "toolName": "read",
            "args": {"path": "a.png"}}),
        json!({"type": "tool_execution_end", "toolCallId": "c1", "toolName": "read",
            "result": {"content": [{"type": "text", "text": "Read image file"},
                {"type": "image", "data": "AAAA", "mimeType": "image/png"}]},
            "isError": false}),
        json!({"type": "tool_execution_start", "toolCallId": "c2", "toolName": "read",
            "args": {"path": "a.txt"}}),
        json!({"type": "tool_execution_end", "toolCallId": "c2", "toolName": "read",
            "result": {"content": [{"type": "text", "text": "text"}]}, "isError": false}),
    ] {
        apply(&mut t, &line(v));
    }
    let tools = tools(&t);
    assert_eq!(tools[0]["has_images"], true);
    assert_eq!(tools[1]["has_images"], false);
    // With only the images in use: the image blocks, and nothing for a
    // result without images.
    let images = DataUses {
        result_images: true,
        ..DataUses::NONE
    };
    let items: Vec<Value> = t
        .items
        .iter()
        .filter(|i| matches!(i.body, ItemBody::Tool(_)))
        .map(|i| i.to_value_with(images))
        .collect();
    assert_eq!(
        items[0]["result"],
        json!({"content": [{"type": "image", "data": "AAAA", "mimeType": "image/png"}]})
    );
    assert_eq!(items[0]["has_images"], true);
    assert!(items[1].get("result").is_none());
}

/// A call that states its purpose in `description` shows it as its
/// summary and has no collapsed preview, whatever the tool; a blank one
/// counts as none, and calls without one keep their summary and preview.
#[test]
fn described_tool_calls_show_the_description_alone() {
    let output: String = (1..=30).map(|i| format!("out {i}\n")).collect();
    let calls = [
        (
            "bash",
            json!({"command": "make all", "description": "  Build all\n targets "}),
        ),
        ("bash", json!({"command": "make all", "description": " \n"})),
        ("bash", json!({"command": "make all"})),
        ("run", json!({"command": "make all"})),
        ("read", json!({"path": "a.txt"})),
        ("write", json!({"path": "a.txt", "content": output})),
        (
            "edit",
            json!({"path": "a.txt", "edits": [{"oldText": "a", "newText": "b"}]}),
        ),
    ];
    let mut t = Transcript::new();
    for (i, (name, args)) in calls.iter().enumerate() {
        let id = format!("c{i}");
        apply(
            &mut t,
            &line(json!({"type": "tool_execution_start", "toolCallId": id,
            "toolName": name, "args": args})),
        );
        apply(
            &mut t,
            &line(json!({"type": "tool_execution_end", "toolCallId": id,
            "toolName": name, "result": {"content": [{"type": "text", "text": output}]},
            "isError": false})),
        );
    }
    let tools = tools(&t);
    let row = |v: &Value| {
        (
            v["summary"].as_str().unwrap().to_owned(),
            v["description"].as_str().unwrap().to_owned(),
            v["has_preview"].as_bool().unwrap(),
        )
    };
    let rows: Vec<_> = tools.iter().map(row).collect();
    let r = |s: &str, d: &str, p: bool| (s.to_owned(), d.to_owned(), p);
    assert_eq!(
        rows,
        [
            r("Build all…", "Build all\n targets", false),
            r("make all", "", true),
            r("make all", "", true),
            r("make all", "", false),
            r("a.txt", "", false),
            r("a.txt", "", true),
            r("a.txt", "", false),
        ]
    );
    // A command is code; a description or a path is text to read.
    let code: Vec<bool> = tools
        .iter()
        .map(|v| v["summary_is_code"].as_bool().unwrap())
        .collect();
    assert_eq!(code, [false, true, true, true, false, false, false]);
    // A path summary names its file; other summaries name none.
    let files: Vec<&str> = tools.iter().map(|v| v["file"].as_str().unwrap()).collect();
    assert_eq!(files, ["", "", "", "", "a.txt", "a.txt", "a.txt"]);
    // Only read's result is the content of its file.
    let result_files: Vec<&str> = tools
        .iter()
        .map(|v| v["result_file"].as_str().unwrap())
        .collect();
    assert_eq!(result_files, ["", "", "", "", "a.txt", "", ""]);
    // edit and write say what they did; the other results are output.
    let result_code: Vec<bool> = tools
        .iter()
        .map(|v| v["result_is_code"].as_bool().unwrap())
        .collect();
    assert_eq!(result_code, [true, true, true, true, true, false, false]);
    // The described call keeps its arguments and result for the body.
    assert!(tools[0]["args_text"].as_str().unwrap().contains("make all"));
    assert!(
        tools[0]["result_text"]
            .as_str()
            .unwrap()
            .starts_with("out 1\n")
    );
    assert_eq!(tools[0]["preview_text"], "");
    assert_eq!(tools[0]["preview_hint"], "");
    // Without a description: bash's tail, write's head; another tool's
    // result is not previewed.
    assert_eq!(tools[2]["preview_hint"], "... (25 earlier lines)");
    assert_eq!(tools[3]["preview_hint"], "");
    assert_eq!(tools[5]["preview_hint"], "... (20 more lines, 30 total)");
    assert_eq!(tools[6]["has_diff"], true);
}

/// The `{text, url}` pairs of a tool item's `links`.
fn link_pairs(tool: &Value) -> Vec<(String, String)> {
    tool["links"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["text"].as_str().unwrap().to_owned(),
                l["url"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn pairs(p: &[(&str, &str)]) -> Vec<(String, String)> {
    p.iter()
        .map(|(t, u)| ((*t).to_owned(), (*u).to_owned()))
        .collect()
}

#[test]
fn tool_links_come_from_the_final_result() {
    let mut t = Transcript::new();
    for v in [
        json!({"type": "tool_execution_start", "toolCallId": "c1", "toolName": "job",
            "args": {"command": "x"}}),
        json!({"type": "tool_execution_end", "toolCallId": "c1", "toolName": "job",
            "result": {"content": [{"type": "text", "text": "ok"}],
            "details": {"links": [{"text": "one", "url": "https://example.com/1"},
                {"text": "two", "url": "x://open?id=2"}]}}}),
    ] {
        apply(&mut t, &line(v));
    }
    let tool = tools(&t).pop().unwrap();
    assert_eq!(
        link_pairs(&tool),
        pairs(&[("one", "https://example.com/1"), ("two", "x://open?id=2")])
    );
    assert_eq!(tool["has_links"], true);
}

#[test]
fn tool_links_come_from_a_partial_result() {
    let mut t = Transcript::new();
    for v in [
        json!({"type": "tool_execution_start", "toolCallId": "c1", "toolName": "job",
            "args": {"command": "x"}}),
        json!({"type": "tool_execution_update", "toolCallId": "c1", "toolName": "job",
            "partialResult": {"content": [{"type": "text", "text": "started"}],
            "details": {"links": [{"text": "live", "url": "https://example.com/live"}]}}}),
    ] {
        apply(&mut t, &line(v));
    }
    let tool = tools(&t).pop().unwrap();
    assert_eq!(tool["status"], "running");
    assert_eq!(
        link_pairs(&tool),
        pairs(&[("live", "https://example.com/live")])
    );
    assert_eq!(tool["has_links"], true);
    // A final result without `details.links` keeps them.
    apply(
        &mut t,
        &line(
            json!({"type": "tool_execution_end", "toolCallId": "c1", "toolName": "job",
            "result": {"content": [{"type": "text", "text": "done"}], "details": {}}}),
        ),
    );
    let tool = tools(&t).pop().unwrap();
    assert_eq!(tool["status"], "done");
    assert_eq!(
        link_pairs(&tool),
        pairs(&[("live", "https://example.com/live")])
    );
}

#[test]
fn tool_links_come_from_a_tool_result_message() {
    let messages = vec![
        json!({"role": "user", "content": "x"}),
        json!({"role": "assistant", "content": [
            {"type": "toolCall", "id": "c1", "name": "job", "arguments": {"command": "a"}}]}),
        json!({"role": "toolResult", "toolCallId": "c1", "toolName": "job",
            "content": [{"type": "text", "text": "ok"}], "isError": false,
            "details": {"links": [{"text": "one", "url": "https://example.com/1"}]}}),
    ];
    let mut t = Transcript::new();
    for m in messages {
        apply(&mut t, &line(json!({"type": "message_end", "message": m})));
    }
    let tool = tools(&t).pop().unwrap();
    assert_eq!(tool["status"], "done");
    assert_eq!(
        link_pairs(&tool),
        pairs(&[("one", "https://example.com/1")])
    );
    assert_eq!(tool["has_links"], true);
}

#[test]
fn malformed_tool_links_are_ignored() {
    let mut t = Transcript::new();
    apply(
        &mut t,
        &line(
            json!({"type": "tool_execution_end", "toolCallId": "c1", "toolName": "job",
            "result": {"content": [], "details": {"links": [
                {"text": "ok", "url": "https://example.com/ok"},
                {"text": "", "url": "https://example.com/empty-text"},
                {"text": "  ", "url": "https://example.com/blank-text"},
                {"text": "empty url", "url": ""},
                {"text": "no url"},
                {"url": "https://example.com/no-text"},
                {"text": 3, "url": "https://example.com/number"},
                {"text": "number url", "url": 3},
                "https://example.com/string",
                null,
                {"text": "two\nlines", "url": "https://example.com/two"}]}}}),
        ),
    );
    let tool = tools(&t).pop().unwrap();
    assert_eq!(
        link_pairs(&tool),
        pairs(&[
            ("ok", "https://example.com/ok"),
            ("two lines", "https://example.com/two")
        ])
    );
    // `links` that is not an array carries nothing.
    apply(
        &mut t,
        &line(
            json!({"type": "tool_execution_end", "toolCallId": "c2", "toolName": "job",
            "result": {"content": [], "details": {"links": {"text": "a", "url": "b"}}}}),
        ),
    );
    let tool = tools(&t).pop().unwrap();
    assert_eq!(tool["links"], json!([]));
    assert_eq!(tool["has_links"], false);
}

#[test]
fn no_details_means_no_tool_links() {
    let mut t = Transcript::new();
    for v in [
        json!({"type": "tool_execution_start", "toolCallId": "c1", "toolName": "bash",
            "args": {"command": "x"}}),
        json!({"type": "tool_execution_update", "toolCallId": "c1", "toolName": "bash",
            "partialResult": {"content": [{"type": "text", "text": "partial"}]}}),
        json!({"type": "tool_execution_end", "toolCallId": "c1", "toolName": "bash",
            "result": {"content": [{"type": "text", "text": "ok"}]}}),
    ] {
        apply(&mut t, &line(v));
        let tool = tools(&t).pop().unwrap();
        assert_eq!(tool["links"], json!([]));
        assert_eq!(tool["has_links"], false);
    }
}

#[test]
fn the_latest_result_with_tool_links_wins() {
    let mut t = Transcript::new();
    let update = |links: Value| {
        line(
            json!({"type": "tool_execution_update", "toolCallId": "c1", "toolName": "job",
            "partialResult": {"content": [], "details": {"links": links}}}),
        )
    };
    apply(
        &mut t,
        &update(json!([{"text": "a", "url": "https://example.com/a"}])),
    );
    apply(
        &mut t,
        &update(json!([{"text": "b", "url": "https://example.com/b"},
            {"text": "c", "url": "https://example.com/c"}])),
    );
    let tool = tools(&t).pop().unwrap();
    assert_eq!(
        link_pairs(&tool),
        pairs(&[
            ("b", "https://example.com/b"),
            ("c", "https://example.com/c")
        ])
    );
    apply(
        &mut t,
        &line(
            json!({"type": "tool_execution_end", "toolCallId": "c1", "toolName": "job",
            "result": {"content": [],
            "details": {"links": [{"text": "d", "url": "https://example.com/d"}]}}}),
        ),
    );
    let tool = tools(&t).pop().unwrap();
    assert_eq!(link_pairs(&tool), pairs(&[("d", "https://example.com/d")]));
    // The toolResult message that follows carries the latest links too.
    apply(
        &mut t,
        &line(
            json!({"type": "message_end", "message": {"role": "toolResult",
            "toolCallId": "c1", "toolName": "job", "content": [], "isError": false,
            "details": {"links": [{"text": "e", "url": "https://example.com/e"}]}}}),
        ),
    );
    let tool = tools(&t).pop().unwrap();
    assert_eq!(link_pairs(&tool), pairs(&[("e", "https://example.com/e")]));
    // An empty array is the latest links: none.
    apply(
        &mut t,
        &line(
            json!({"type": "message_end", "message": {"role": "toolResult",
            "toolCallId": "c1", "toolName": "job", "content": [], "isError": false,
            "details": {"links": []}}}),
        ),
    );
    let tool = tools(&t).pop().unwrap();
    assert_eq!(tool["has_links"], false);
}

/// One link is the summary's (`summary_url`, none shown apart); two or
/// more are shown apart (`links_shown`, no `summary_url`); none is
/// neither. `links` stays all of them.
#[test]
fn one_tool_link_is_the_summary_and_more_are_shown_apart() {
    let mut t = Transcript::new();
    let end = |id: &str, links: Value| {
        line(
            json!({"type": "tool_execution_end", "toolCallId": id, "toolName": "job",
            "result": {"content": [], "details": {"links": links}}}),
        )
    };
    apply(
        &mut t,
        &line(
            json!({"type": "tool_execution_end", "toolCallId": "c0", "toolName": "job",
            "result": {"content": []}}),
        ),
    );
    apply(
        &mut t,
        &end("c1", json!([{"text": "a", "url": "https://example.com/a"}])),
    );
    apply(
        &mut t,
        &end(
            "c2",
            json!([{"text": "b", "url": "https://example.com/b"},
                {"text": "c", "url": "https://example.com/c"}]),
        ),
    );
    let all = tools(&t);
    let [none, one, two] = all.as_slice() else {
        panic!("three tools: {all:?}");
    };

    assert_eq!(none["summary_url"], "");
    assert_eq!(none["links_shown"], json!([]));
    assert_eq!(none["links"], json!([]));

    assert_eq!(one["summary_url"], "https://example.com/a");
    assert_eq!(one["links_shown"], json!([]));
    assert_eq!(link_pairs(one), pairs(&[("a", "https://example.com/a")]));
    assert_eq!(one["has_links"], true);

    assert_eq!(two["summary_url"], "");
    assert_eq!(two["links_shown"], two["links"]);
    assert_eq!(
        link_pairs(two),
        pairs(&[
            ("b", "https://example.com/b"),
            ("c", "https://example.com/c")
        ])
    );

    // The latest links decide: one link after two makes it the summary's.
    apply(
        &mut t,
        &end("c2", json!([{"text": "d", "url": "https://example.com/d"}])),
    );
    let two = tools(&t).pop().unwrap();
    assert_eq!(two["summary_url"], "https://example.com/d");
    assert_eq!(two["links_shown"], json!([]));
}

#[test]
fn one_line_and_caps() {
    assert_eq!(one_line("\n  first  \nsecond", 10), "first…");
    assert_eq!(one_line("abcdef", 3), "abc…");
    assert_eq!(one_line("abc", 3), "abc");
    let long: String = (0..300).map(|i| format!("l{i}\n")).collect();
    let capped = cap_lines(&long, 200, 100_000);
    assert!(capped.ends_with("… (100 more lines)"));
    assert_eq!(format_duration(107), "107 ms");
    assert_eq!(format_duration(6012), "6.0 s");
    assert_eq!(format_duration(59_949), "59.9 s");
    assert_eq!(format_duration(59_950), "1m 00s");
    assert_eq!(format_duration(1_594_300), "26m 34s");
    assert_eq!(format_duration(7_083_600), "1h 58m");
}

#[test]
fn tool_kinds_and_edit_diffs() {
    assert_eq!(tool_kind("bash"), "shell");
    assert_eq!(tool_kind("edit"), "file");
    assert_eq!(tool_kind("ls"), "file");
    // Only pi's built-in tools have a kind.
    assert_eq!(tool_kind("my_tool"), "other");
    assert_eq!(tool_kind("run_agent"), "other");
    assert_eq!(tool_kind("web_search"), "other");
    // edit and write say what they did; every other result is output.
    assert!(!result_is_code("edit"));
    assert!(!result_is_code("write"));
    assert!(result_is_code("bash"));
    assert!(result_is_code("read"));
    assert!(result_is_code("my_tool"));
    let args = serde_json::json!({"path": "a", "edits": [
        {"oldText": "x\ny", "newText": "z"},
        {"oldText": "p", "newText": "q"}
    ]});
    assert_eq!(edit_diff(&args), "- x\n- y\n+ z\n\n- p\n+ q");
    // Lines both texts have are context; only the changed ones are marked.
    let args = serde_json::json!({"path": "a", "oldText": "a\nb\nc", "newText": "a\nB\nc\nd"});
    assert_eq!(edit_diff(&args), "  a\n- b\n+ B\n  c\n+ d");
    assert_eq!(edit_diff(&serde_json::json!({"command": "ls"})), "");
}

/// Each item's value with its key and revision, before and after `f`.
fn check_revisions(t: &mut Transcript, what: &str, f: impl FnOnce(&mut Transcript)) {
    let before: Vec<(u64, u64, Value)> = t
        .items
        .iter()
        .map(|i| (i.key, i.rev(), i.to_value()))
        .collect();
    f(t);
    for item in &t.items {
        if let Some((_, _, old)) = before
            .iter()
            .find(|(k, r, _)| *k == item.key && *r == item.rev())
        {
            assert_eq!(
                &item.to_value(),
                old,
                "{what}: item {} changed without a new revision",
                item.key
            );
        }
    }
}

/// An item whose key and revision are unchanged has the same value (the
/// engine reuses it), over every line of the recorded sessions and the
/// other ways the transcript changes.
#[test]
fn unchanged_revisions_mean_unchanged_items() {
    for (name, fixture) in [("pi-session", FIXTURE), ("pi-session-tools", TOOLS_FIXTURE)] {
        let mut t = Transcript::new();
        for (n, l) in lines_of(fixture).iter().enumerate() {
            check_revisions(&mut t, &format!("{name} line {n}"), |t| apply(t, l));
        }
        check_revisions(&mut t, "settle", Transcript::settle);
    }
    let mut t = Transcript::new();
    let records = [
        json!({"type": "extension_ui_request", "id": "d1", "method": "select",
            "title": "Allow?", "options": ["Allow", "Block"]}),
        json!({"type": "future_event", "x": 1}),
        json!({"type": "future_event", "x": 2}),
        json!({"type": "agent_start"}),
        json!({"type": "message_update", "assistantMessageEvent":
            {"type": "toolcall_start", "contentIndex": 0, "id": "c1", "toolName": "bash"}}),
        json!({"type": "message_update", "assistantMessageEvent":
            {"type": "toolcall_delta", "contentIndex": 0, "delta": "{\"command\""}}),
    ];
    for (n, r) in records.iter().enumerate() {
        check_revisions(&mut t, &format!("record {n}"), |t| {
            apply(t, &line(r.clone()))
        });
    }
    check_revisions(&mut t, "dialog answered", |t| {
        assert!(t.request_answered("d1", &json!({"cancelled": true})));
    });
    check_revisions(&mut t, "session ended", Transcript::session_ended);
}

/// Left-out fields are absent; everything else is as with every field.
#[test]
fn optional_fields_are_left_out_unless_used() {
    let t = replay(&lines_of(TOOLS_FIXTURE));
    let optional = ["args", "partial", "result", "blocks"];
    let mut seen = Vec::new();
    for item in &t.items {
        let mut all = item.to_value();
        let none = item.to_value_with(DataUses::NONE);
        for k in optional {
            if all.as_object_mut().unwrap().remove(k).is_some() {
                seen.push(k);
            }
            assert!(none.get(k).is_none(), "{k} left out");
        }
        assert_eq!(all, none);
        let only_result = item.to_value_with(DataUses {
            result: true,
            ..DataUses::NONE
        });
        assert_eq!(
            only_result.get("result"),
            item.to_value().get("result"),
            "result kept"
        );
    }
    for k in optional {
        assert!(seen.contains(&k), "the fixture has {k}");
    }
}

#[test]
fn cap_lines_cuts_a_long_first_line_instead_of_dropping_it() {
    // A 30,000-character one-line result (minified JSON, a long log line).
    let long = "a".repeat(30_000);
    let out = cap_lines(&long, 200, 20_000);
    assert_eq!(out.len(), 20_000 + '…'.len_utf8());
    assert!(out.ends_with('…'));
    assert!(!out.contains("more lines"));
    // With more lines after it, the note counts them.
    let out = cap_lines(&format!("{long}\nsecond\nthird"), 200, 20_000);
    assert!(out.starts_with(&"a".repeat(20_000)));
    assert!(
        out.ends_with("… (2 more lines)"),
        "{}",
        &out[out.len() - 30..]
    );
    // The cut stays on a character boundary.
    let wide = "é".repeat(15_000);
    let out = cap_lines(&wide, 200, 20_001);
    assert!(out.ends_with('…'));
    assert_eq!(out.chars().filter(|c| *c == 'é').count(), 10_000);
    // Short text is unchanged; later long lines still end the text.
    assert_eq!(cap_lines("a\nb", 200, 20_000), "a\nb");
    assert_eq!(
        cap_lines(&format!("a\n{long}"), 200, 20_000),
        "a\n… (1 more lines)"
    );
}

#[test]
fn keys_derive_from_their_source() {
    let mut t = Transcript::new();
    t.push_notice(NoticeLevel::Info, "first");
    t.set_source(7);
    t.push_notice(NoticeLevel::Info, "a");
    t.push_notice(NoticeLevel::Info, "b");
    t.set_source(7); // the same source: counting goes on
    t.push_notice(NoticeLevel::Info, "c");
    let keys: Vec<u64> = t.items.iter().map(|i| i.key).collect();
    assert_eq!(
        keys,
        [0, 7 << SUB_BITS, (7 << SUB_BITS) | 1, (7 << SUB_BITS) | 2]
    );
    // Rebuilt from the same sources: the same keys.
    let mut again = Transcript::new();
    again.set_source(7);
    again.push_notice(NoticeLevel::Info, "a");
    assert_eq!(again.items[0].key, keys[1]);
}

#[test]
fn status_line_from_stats_state_and_the_latest_usage() {
    let mut t = Transcript::new();
    assert_eq!(t.to_value()["stats"]["available"], false);
    for v in [
        json!({"type": "response", "command": "get_state", "success": true,
               "data": {"model": {"id": "m", "reasoning": true, "contextWindow": 1000000},
                        "thinkingLevel": "high", "autoCompactionEnabled": false}}),
        json!({"type": "message_end", "message": {"role": "assistant", "content": [],
               "usage": {"input": 1, "output": 2, "cacheRead": 99, "cacheWrite": 0}}}),
        json!({"type": "response", "command": "get_session_stats", "success": true,
               "data": {"tokens": {"input": 945000, "output": 2600000, "cacheRead": 0, "cacheWrite": 2000},
                        "cost": 1.5, "contextUsage": {"contextWindow": 1000000, "percent": 54.62}}}),
    ] {
        apply(&mut t, &line(v));
    }
    let s = &t.to_value()["stats"];
    assert_eq!(s["text"], "$1.500 54.6%/1.0M");
    assert_eq!(s["model_text"], "m • high");
    assert!(
        t.items
            .iter()
            .all(|i| !matches!(i.body, ItemBody::Notice { .. }))
    );
    // A pi without get_session_stats: no notice, and only what the
    // transcript tells (the latest assistant message's context).
    apply(
        &mut t,
        &line(
            json!({"type": "response", "command": "get_session_stats", "success": false,
                     "error": "Unknown command"}),
        ),
    );
    let s = &t.to_value()["stats"];
    assert_eq!(s["text"], "0.0%/1.0M");
    assert_eq!(s["model_text"], "m • high");
    assert!(
        t.items
            .iter()
            .all(|i| !matches!(i.body, ItemBody::Notice { .. }))
    );
}

/// Before any `get_session_stats` answer the status line has the context
/// usage and the model of the latest assistant message; a compaction makes
/// the context unknown until the next message.
#[test]
fn status_line_from_the_latest_assistant_usage() {
    let assistant = |model: &str, tokens: u64| {
        json!({"role": "assistant", "content": [], "model": model, "provider": "anthropic",
               "usage": {"input": 2, "output": 3, "cacheRead": tokens, "cacheWrite": 0}})
    };
    let footer = |t: &Transcript| t.to_value()["footer"]["text"].clone();
    let model = |t: &Transcript| t.to_value()["stats"]["model_text"].clone();

    let mut events = Transcript::new();
    for m in [assistant("m1", 1_000), assistant("m2", 45_995)] {
        apply(
            &mut events,
            &line(json!({"type": "message_end", "message": m})),
        );
    }
    assert_eq!(footer(&events), "46k context (auto)");
    assert_eq!(model(&events), "anthropic/m2");

    apply(
        &mut events,
        &line(
            json!({"type": "compaction_end", "reason": "threshold", "aborted": false,
                     "result": {"summary": "s", "tokensBefore": 46_000}}),
        ),
    );
    assert_eq!(footer(&events), "? context (auto)");
    apply(
        &mut events,
        &line(json!({"type": "message_end", "message": assistant("m2", 9_995)})),
    );
    assert_eq!(footer(&events), "10k context (auto)");
}

#[test]
fn footer_line_orders_stats_statuses_and_one_line_widgets_like_pi() {
    let mut t = Transcript::new();
    // Nothing yet: an empty line.
    assert_eq!(t.to_value()["footer"], json!({"spans": [], "text": ""}));
    let link = "\u{1b}]8;;babysit://open?host=local&session=ab\u{1b}\\one\u{1b}]8;;\u{1b}\\";
    let web = "\u{1b}]8;;https://example.com\u{7}two\u{1b}]8;;\u{7}";
    for v in [
        json!({"type": "extension_ui_request", "id": "s1", "method": "setStatus",
            "statusKey": "b", "statusText": format!("\u{1b}[32mlinks:\u{1b}[0m {link} {web}")}),
        json!({"type": "extension_ui_request", "id": "s2", "method": "setStatus",
            "statusKey": "a", "statusText": "first"}),
        json!({"type": "extension_ui_request", "id": "w1", "method": "setWidget",
            "widgetKey": "up", "widgetLines": ["Uptime: 0h 01m"], "widgetPlacement": "belowEditor"}),
        json!({"type": "extension_ui_request", "id": "w2", "method": "setWidget",
            "widgetKey": "big", "widgetLines": ["x", "y"], "widgetPlacement": "belowEditor"}),
    ] {
        apply(&mut t, &line(v));
    }
    let v = t.to_value();
    // Statuses by key, joined with a space; then one-line widgets.
    assert_eq!(v["footer"]["text"], "first links: one two · Uptime: 0h 01m");
    let spans = v["footer"]["spans"].as_array().unwrap();
    let urls: Vec<_> = spans
        .iter()
        .filter_map(|s| Some((s["text"].as_str()?, s["url"].as_str()?)))
        .collect();
    assert_eq!(
        urls,
        [
            ("one", "babysit://open?host=local&session=ab"),
            ("two", "https://example.com")
        ]
    );
    assert!(
        spans
            .iter()
            .any(|s| s["text"] == " · " && s["quiet"] == true)
    );
    // Escapes are not shown elsewhere either; the one-line widget is on
    // the footer only.
    assert_eq!(
        v["pi"]["extension"]["status_text"],
        "first · links: one two"
    );
    assert_eq!(v["pi"]["extension"]["widgets_below_text"], "x\ny");

    // pi's stats come first; the context usage is tinted at pi's thresholds.
    apply(
        &mut t,
        &line(
            json!({"type": "response", "command": "get_session_stats", "success": true,
            "data": {"tokens": {"input": 3300, "output": 1_000_000}, "cost": 1.5,
                     "contextUsage": {"contextWindow": 1_000_000, "percent": 75.8}}}),
        ),
    );
    let v = t.to_value();
    let spans = v["footer"]["spans"].as_array().unwrap();
    assert_eq!(spans[0]["text"], "$1.500 ");
    assert_eq!(spans[1]["text"], "75.8%/1.0M (auto)");
    assert_eq!(spans[1]["tint"], "orange");
    assert_eq!(spans[2]["text"], " · ");
    assert!(
        v["footer"]["text"]
            .as_str()
            .unwrap()
            .starts_with("$1.500 75.8%/1.0M (auto) · first ")
    );
}

/// A pending dialog asked inside a run closes when that run settles, any
/// one when the session ends; an extension command's dialog (asked outside
/// a run) outlives runs. One with a timeout times out once pi's messages
/// show that much time passing after it, or that long (less what they
/// showed) after the app saw it; pi's timestamps are never compared with
/// the app's clock.
#[test]
fn dialogs_close_and_expire() {
    let request = |id: &str, extra: Value| {
        let mut v = json!({"type": "extension_ui_request", "id": id, "method": "confirm",
            "title": "?"});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        line(v)
    };
    let message_at = |at: u64| {
        line(
            json!({"type": "message_start", "message": {"role": "user", "content": "x",
            "timestamp": at}}),
        )
    };
    let start = || line(json!({"type": "agent_start"}));
    let settled = || line(json!({"type": "agent_settled", "aborted": false}));
    let state = |t: &Transcript, id: &str| t.request(id).map(|(_, pending)| pending);
    let value = |t: &Transcript, id: &str| {
        t.items
            .iter()
            .map(|i| i.data(DataUses::ALL))
            .map(|d| serde_json::to_value(d).unwrap())
            .find(|v| v["request_id"] == id)
            .unwrap()
    };
    let mut t = replay(&[
        start(),
        request("a", json!({})),
        request("b", json!({"timeout": 5000})),
        settled(),
        // Extension commands' dialogs, outside any run.
        request("c", json!({"timeout": 5000})),
        message_at(1_000),
        request("d", json!({"timeout": 5000})),
        request("e", json!({})),
        message_at(4_000),
        // Another run starts and settles: c, d and e are not its.
        start(),
        settled(),
    ]);
    assert_eq!(value(&t, "a")["response"], "closed");
    assert_eq!(value(&t, "b")["response"], "closed");
    assert_eq!(state(&t, "c"), Some(true));
    assert_eq!(state(&t, "d"), Some(true));
    assert_eq!(state(&t, "e"), Some(true));
    // pi's messages show 5 s passing after c (1 000 → 6 000): it timed out.
    apply(&mut t, &message_at(6_000));
    assert_eq!(value(&t, "c")["response"], "timed out");
    assert_eq!(state(&t, "d"), Some(true), "only 2 s after d");
    // Seen by the app at 10 000 (its clock): d's 5 s less the 2 s known
    // to have passed.
    t.stamp_requests(10_000);
    assert_eq!(t.expire_requests(12_999), Some(13_000));
    // Seen later again: the bound stays.
    t.stamp_requests(20_000);
    assert_eq!(t.expire_requests(13_000), None, "only e is left");
    assert_eq!(value(&t, "d")["response"], "timed out");

    // A dialog arriving live expires by the app's clock, whatever pi's
    // clock says (one message far ahead or behind proves nothing).
    apply(&mut t, &request("f", json!({"timeout": 5000})));
    t.stamp_requests(100_000);
    apply(&mut t, &message_at(u64::MAX / 2));
    apply(&mut t, &message_at(1));
    assert_eq!(t.expire_requests(104_999), Some(105_000));
    assert_eq!(state(&t, "f"), Some(true));
    assert_eq!(t.expire_requests(105_000), None);

    t.session_ended();
    assert_eq!(value(&t, "e")["response"], "closed");
    assert!(!t.has_pending_request());
}

/// Keys never repeat, also past the items one key source counts (a deck
/// transcript keys every item from one source for its whole life).
#[test]
fn keys_stay_unique_past_one_sources_count() {
    let mut t = Transcript::new();
    for _ in 0..=SUB_MASK + 2 {
        t.push_notice(NoticeLevel::Info, "n");
    }
    let keys: std::collections::HashSet<u64> = t.items.iter().map(|i| i.key).collect();
    assert_eq!(keys.len(), t.items.len());
    assert_eq!(t.items.last().unwrap().key, SUB_MASK + 2, "counts on");
}

/// A transcript that starts inside the output does not know whether a run
/// was active: a dialog before the first `agent_settled` was that run's and
/// closes with it, as when the transcript also holds the `agent_start`. One
/// before an `agent_start` was asked outside a run.
#[test]
fn a_replay_that_starts_inside_a_run_closes_its_dialogs() {
    let request = |id: &str| {
        line(
            json!({"type": "extension_ui_request", "id": id, "method": "confirm",
            "title": "?"}),
        )
    };
    let start = || line(json!({"type": "agent_start"}));
    let settled = || line(json!({"type": "agent_settled", "aborted": false}));
    let from_inside = |lines: &[Line]| {
        let mut t = Transcript::new();
        t.run_state_unknown();
        for l in lines {
            apply(&mut t, l);
        }
        t
    };
    let pending = |t: &Transcript, id: &str| t.request(id).map(|(_, p)| p);

    let t = from_inside(&[request("a"), settled(), request("b"), start(), settled()]);
    assert_eq!(pending(&t, "a"), Some(false));
    assert_eq!(pending(&t, "b"), Some(true), "asked outside a run");
    // The same as with the `agent_start` in the transcript.
    let whole = replay(&[start(), request("a"), settled(), request("b")]);
    assert_eq!(pending(&whole, "a"), Some(false));
    assert_eq!(pending(&whole, "b"), Some(true));

    let t = from_inside(&[request("c"), start(), settled()]);
    assert_eq!(pending(&t, "c"), Some(true), "asked outside a run");
    // From the start of the output, no run was active.
    let t = replay(&[request("d"), settled()]);
    assert_eq!(pending(&t, "d"), Some(true));
}

/// [`scan_dialogs`] applies the same rules to the output before a deck
/// session's window, [`Transcript::add_open_requests`] adds each one once, and
/// [`RequestScan::restore`] adds those kept from an earlier visit unless the
/// scan decides or closes them.
#[test]
fn scan_dialogs_of_earlier_output() {
    let request = |id: &str, method: &str| {
        line(
            json!({"type": "extension_ui_request", "id": id, "method": method,
            "title": "?", "timeout": 5000}),
        )
    };
    let lines = [
        line(json!({"type": "agent_start"})),
        request("answered", "select"),
        line(json!({"type": "agent_settled", "aborted": false})),
        request("open", "input"),
        line(
            json!({"type": "extension_ui_request", "id": "s", "method": "setStatus",
            "statusKey": "k", "statusText": "x"}),
        ),
        line(
            json!({"type": "message_start", "message": {"role": "assistant",
            "content": [{"type": "text", "text": "big"}], "timestamp": 7}}),
        ),
        line(json!({"type": "message_start", "message": {"role": "user",
            "content": "x", "timestamp": 1_007}})),
    ];
    let mut scan = scan_dialogs(&lines, false);
    assert_eq!(scan.open.len(), 1);
    assert_eq!(scan.open[0].id(), "open");
    assert!(!scan.open[0].in_run);
    assert_eq!(scan.open[0].elapsed, 1_000);
    assert_eq!(scan.open[0].expires_at, None, "not seen by the app yet");
    assert!(scan.settled);
    let mut asked: Vec<&str> = scan.asked.iter().map(String::as_str).collect();
    asked.sort();
    assert_eq!(asked, ["answered", "open"]);
    // Marks keep only what decides it (no message content).
    let mark = dialog_mark(&lines[5]).unwrap();
    let Line::Json(r) = &mark else { panic!() };
    assert_eq!(r.raw["message"]["timestamp"], 7);
    assert!(r.raw["message"]["content"].as_str().is_some());
    assert!(dialog_mark(&lines[4]).is_none());

    // Kept from an earlier visit: one asked outside a run stays, one asked
    // in a run is closed by the run settling in the scan, and the scan
    // decides those it asked (keeping the app's own bound).
    let kept = |id: &str, in_run: bool, expires_at: Option<u64>| PendingRequest {
        id: id.into(),
        record: json!({"type": "extension_ui_request", "id": id, "method": "confirm",
            "title": "?"}),
        in_run,
        elapsed: 0,
        expires_at,
    };
    scan.restore(vec![
        kept("command", false, None),
        kept("run", true, None),
        kept("answered", false, None),
        kept("open", false, Some(3_000)),
    ]);
    let open: Vec<(&str, Option<u64>)> = scan.open.iter().map(|d| (d.id(), d.expires_at)).collect();
    assert_eq!(open, [("command", None), ("open", Some(3_000))]);

    let mut t = Transcript::new();
    t.add_open_requests(&scan.open);
    t.add_open_requests(&scan.open);
    let shown: Vec<_> = t
        .items
        .iter()
        .filter_map(|i| match &i.body {
            ItemBody::Request {
                request_id, method, ..
            } => Some((request_id.clone(), method.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("command".to_owned(), "confirm".to_owned()),
            ("open".to_owned(), "input".to_owned())
        ]
    );
    assert_eq!(t.pending_requests(), scan.open);
    // Seen now: 5 s less the 1 s pi's messages showed (the app's own
    // bound for `open` holds).
    t.stamp_requests(10_000);
    assert_eq!(t.expire_requests(2_999), Some(3_000));
    assert_eq!(t.expire_requests(3_000), None);
    assert!(
        t.has_pending_request(),
        "the command's dialog has no timeout"
    );

    // Without a boundary in the scan, whether a run was active comes from
    // pi's state.
    let only = [request("x", "confirm")];
    assert!(scan_dialogs(&only, true).open[0].in_run);
    assert!(!scan_dialogs(&only, false).open[0].in_run);
}

fn text_delta(delta: &str) -> Value {
    json!({"type": "message_update", "assistantMessageEvent":
        {"type": "text_delta", "contentIndex": 0, "delta": delta}})
}

fn assistant_start() -> Value {
    json!({"type": "message_start", "message": {"role": "assistant", "content": []}})
}

fn assistant_end(text: &str) -> Value {
    json!({"type": "message_end", "message": {"role": "assistant",
        "content": [{"type": "text", "text": text}], "stopReason": "stop"}})
}

fn user_message(kind: &str, text: &str) -> Value {
    json!({"type": kind, "message": {"role": "user", "content": text}})
}

fn replay_values(records: &[Value]) -> Transcript {
    let lines: Vec<Line> = records.iter().map(|r| line(r.clone())).collect();
    replay(&lines)
}

/// `(text, streaming)` of every assistant item.
fn assistant_states(t: &Transcript) -> Vec<(String, bool)> {
    t.items
        .iter()
        .filter(|i| matches!(i.body, ItemBody::Assistant { .. }))
        .map(|i| {
            let v = i.to_value();
            (
                v["text"].as_str().unwrap().to_owned(),
                v["streaming"].as_bool().unwrap(),
            )
        })
        .collect()
}

#[test]
fn message_start_after_its_updates_takes_over_the_placeholder() {
    let t = replay_values(&[
        json!({"type": "agent_start"}),
        text_delta("Hel"),
        assistant_start(),
        text_delta("lo"),
    ]);
    assert_eq!(assistant_states(&t), [("Hello".to_owned(), true)]);
    assert_eq!(content(&t).next().unwrap().to_value()["placeholder"], false);
    let t = replay_values(&[
        json!({"type": "agent_start"}),
        text_delta("Hel"),
        assistant_start(),
        text_delta("lo"),
        assistant_end("Hello"),
    ]);
    // No placeholder stays streaming (a lone `…`) above the message.
    assert_eq!(assistant_states(&t), [("Hello".to_owned(), false)]);
}

#[test]
fn other_message_during_assistant_stream_keeps_its_item() {
    // A message of another role starting while the assistant streams must
    // not leave the assistant item streaming beside a new placeholder.
    let t = replay_values(&[
        json!({"type": "agent_start"}),
        assistant_start(),
        text_delta("Hel"),
        user_message("message_start", "steer"),
        user_message("message_end", "steer"),
        text_delta("lo"),
        assistant_end("Hello"),
    ]);
    assert_eq!(assistant_states(&t), [("Hello".to_owned(), false)]);
    assert_eq!(kinds(&t), ["assistant", "user"]);
    // Its end, before the other message ends, keeps that one open.
    let t = replay_values(&[
        json!({"type": "agent_start"}),
        assistant_start(),
        user_message("message_start", "steer"),
        assistant_end("Hello"),
        user_message("message_end", "steer"),
    ]);
    assert_eq!(assistant_states(&t), [("Hello".to_owned(), false)]);
    assert_eq!(kinds(&t), ["assistant", "user"]);
}

#[test]
fn steering_between_assistant_messages_leaves_nothing_streaming() {
    let t = replay_values(&[
        json!({"type": "agent_start"}),
        assistant_start(),
        text_delta("one"),
        assistant_end("one"),
        user_message("message_start", "steer"),
        user_message("message_end", "steer"),
        assistant_start(),
        text_delta("two"),
    ]);
    assert_eq!(
        assistant_states(&t),
        [("one".to_owned(), false), ("two".to_owned(), true)]
    );
    assert_eq!(kinds(&t), ["assistant", "user", "assistant"]);
}

#[test]
fn unended_assistant_message_stops_streaming_when_the_next_starts() {
    let t = replay_values(&[
        json!({"type": "agent_start"}),
        assistant_start(),
        text_delta("lost"),
        assistant_start(),
        text_delta("next"),
    ]);
    assert_eq!(
        assistant_states(&t),
        [("lost".to_owned(), false), ("next".to_owned(), true)]
    );
}

#[test]
fn mid_run_window_then_stream_leaves_one_streaming_message() {
    let mut t = Transcript::new();
    t.streaming = true;
    for m in [
        json!({"role": "user", "content": "hi"}),
        json!({"role": "assistant", "content": [{"type": "text", "text": "earlier"}]}),
    ] {
        apply(&mut t, &line(json!({"type": "message_end", "message": m})));
    }
    for r in [text_delta("Hel"), text_delta("lo")] {
        apply(&mut t, &line(r));
    }
    assert_eq!(
        assistant_states(&t),
        [("earlier".to_owned(), false), ("Hello".to_owned(), true)]
    );
    apply(&mut t, &line(assistant_end("Hello")));
    assert_eq!(
        assistant_states(&t),
        [("earlier".to_owned(), false), ("Hello".to_owned(), false)]
    );
}

#[test]
fn streaming_tool_call_only_message_shows_no_lone_ellipsis() {
    let mut t = replay_values(&[json!({"type": "agent_start"}), assistant_start()]);
    // Before any content: shown streaming (`…`).
    assert_eq!(content(&t).next().unwrap().to_value()["has_content"], true);
    for r in [
        json!({"type": "message_update", "assistantMessageEvent":
            {"type": "toolcall_start", "contentIndex": 0, "id": "c1", "toolName": "bash"}}),
        json!({"type": "message_update", "assistantMessageEvent":
            {"type": "toolcall_delta", "contentIndex": 0, "delta": "{\"command\""}}),
    ] {
        apply(&mut t, &line(r));
    }
    let a = content(&t).next().unwrap().to_value();
    assert_eq!(a["streaming"], true);
    // The tool item below shows the progress; the message has nothing else.
    assert_eq!(a["has_content"], false);
    assert_eq!(kinds(&t), ["assistant", "tool"]);
    // A message with text before its tool call still shows.
    let t = replay_values(&[
        json!({"type": "agent_start"}),
        assistant_start(),
        text_delta("Running it"),
        json!({"type": "message_update", "assistantMessageEvent":
            {"type": "toolcall_start", "contentIndex": 1, "id": "c1", "toolName": "bash"}}),
    ]);
    assert_eq!(content(&t).next().unwrap().to_value()["has_content"], true);
}

/// Recorded (pi 1.9.0, its text scrubbed: letters replaced, structure,
/// ids and numbers kept; the image replaced by a 1x1 PNG): a shell tool
/// call whose result has links, one that failed (`isError`), and a read
/// of an image file, each with its `tool_execution_*` events and its
/// `toolResult` message.
const TOOL_RESULTS_FIXTURE: &[u8] =
    include_bytes!("../../../tests/fixtures/pi-session-tool-results.jsonl");

/// The skip rules of the `toolResult` messages in
/// [`crate::pi::TRANSCRIPT_SKIP`].
const TOOL_RESULT_RULES: &[&str] = &[
    "type=message_start,message.role=toolResult",
    "type=message_end,message.role=toolResult",
];

/// A transcript read without the `toolResult` messages (babysit 0.34.0
/// leaves them out, see [`crate::pi::TRANSCRIPT_SKIP`]) has the same
/// items as one read with them: `tool_execution_end` carries the result,
/// its links, images and `isError`, and the duration. Recorded sessions
/// with tool errors, links and an image.
#[test]
fn tool_result_messages_add_nothing_to_the_items() {
    for rule in TOOL_RESULT_RULES {
        assert!(crate::pi::TRANSCRIPT_SKIP.contains(rule));
    }
    for (name, fixture) in [
        ("pi-session", FIXTURE),
        ("pi-session-tools", TOOLS_FIXTURE),
        ("pi-session-tool-results", TOOL_RESULTS_FIXTURE),
    ] {
        let mut f = Framer::new(0);
        let frames = f.push(fixture);
        let all: Vec<Line> = frames.iter().map(|fr| Line::parse(&fr.bytes)).collect();
        let kept: Vec<Line> = frames
            .iter()
            .filter(|fr| !crate::tail::testing::skipped(&fr.bytes, TOOL_RESULT_RULES))
            .map(|fr| Line::parse(&fr.bytes))
            .collect();
        let left_out = all.len() - kept.len();
        assert!(left_out >= 2, "{name}: {left_out} left out");
        let (with, without) = (replay(&all), replay(&kept));
        let items = |t: &Transcript| -> Vec<Value> {
            t.items
                .iter()
                .map(|i| serde_json::to_value(i.data(DataUses::ALL)).unwrap())
                .collect()
        };
        assert_eq!(items(&with), items(&without), "{name}");
        assert_eq!(with.to_value(), without.to_value(), "{name}");
    }
    // What the recorded tool results show.
    let t = replay(&lines_of(TOOL_RESULTS_FIXTURE));
    let tools: Vec<&ToolItem> = t
        .items
        .iter()
        .filter_map(|i| match &i.body {
            ItemBody::Tool(tool) => Some(&**tool),
            _ => None,
        })
        .collect();
    assert_eq!(tools.len(), 3);
    assert!(tools.iter().all(|t| t.phase == ToolPhase::Done));
    assert!(tools.iter().all(|t| t.duration_ms.is_some()));
    assert!(!tools[0].links.is_empty() && !tools[0].is_error);
    assert!(!tools[1].links.is_empty() && tools[1].is_error);
    let image = tools[2].result.as_ref().unwrap()["content"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["type"] == "image");
    assert!(image);
}

fn resp(command: &str, data: Value) -> Line {
    line(json!({"type": "response", "command": command, "success": true, "data": data}))
}

fn model(provider: &str, id: &str, name: Option<&str>, reasoning: bool) -> Value {
    let mut m =
        json!({"provider": provider, "id": id, "reasoning": reasoning, "contextWindow": 1000});
    if let Some(n) = name {
        m["name"] = json!(n);
    }
    m
}

/// The model settings come from pi's answers only: the current model and
/// level from `get_state`, the options from `get_available_models` and
/// `get_available_thinking_levels`; nothing is known before them.
#[test]
fn model_settings_come_from_pis_answers() {
    let mut t = Transcript::new();
    let s = t.model_settings();
    assert_eq!(s, crate::agent::ModelSettingsData::default());

    let opus = model(
        "anthropic",
        "claude-opus-5-5",
        Some("Claude Opus 5.5"),
        true,
    );
    let mini = model("openrouter", "openai/gpt-mini", None, false);
    apply(
        &mut t,
        &resp("get_state", json!({"model": opus, "thinkingLevel": "high"})),
    );
    apply(
        &mut t,
        &resp(
            "get_available_models",
            json!({"models": [opus, mini, {"id": "no-provider"}]}),
        ),
    );
    apply(
        &mut t,
        &resp(
            "get_available_thinking_levels",
            json!({"levels": ["off", "low", "high"]}),
        ),
    );
    let s = serde_json::to_value(t.model_settings()).unwrap();
    assert_eq!(
        s,
        json!({
            "model": {"value": "anthropic/claude-opus-5-5", "id": "claude-opus-5-5", "label": "Claude Opus 5.5",
                "qualified_id": "anthropic/claude-opus-5-5"},
            "thinking": {"value": "high", "label": "high"},
            "models": [
                {"value": "anthropic/claude-opus-5-5", "id": "claude-opus-5-5",
                 "label": "Claude Opus 5.5", "group": "anthropic", "checked": true},
                {"value": "openrouter/openai/gpt-mini", "id": "openai/gpt-mini",
                 "label": "openai/gpt-mini", "group": "openrouter", "checked": false},
            ],
            "thinking_levels": [
                {"value": "off", "label": "off", "checked": false},
                {"value": "low", "label": "low", "checked": false},
                {"value": "high", "label": "high", "checked": true},
            ],
        })
    );
    assert!(kinds(&t).is_empty(), "answers make no items");

    // A level reported by pi (any client's change) shows at once.
    apply(
        &mut t,
        &line(json!({"type": "thinking_level_changed", "level": "off"})),
    );
    let s = t.model_settings();
    assert_eq!(s.thinking.as_ref().unwrap().label, "thinking off");
    assert!(s.thinking_levels[0].checked);
    assert!(kinds(&t).is_empty(), "no raw record for it");

    // An accepted model change shows at once; the levels known were the
    // old model's, and a model without reasoning has none.
    apply(&mut t, &resp("set_model", mini.clone()));
    let s = t.model_settings();
    assert_eq!(
        s.model.as_ref().unwrap().value,
        "openrouter/openai/gpt-mini"
    );
    assert!(s.models[1].checked && !s.models[0].checked);
    assert_eq!(s.thinking, None);
    assert!(s.thinking_levels.is_empty());
    assert_eq!(t.pi().thinking_levels, None);
}

/// A pi without the list commands answers them with an error: no choice,
/// and no notice on every attachment. A refused change is a notice.
#[test]
fn failed_option_answers_are_silent_and_refused_changes_are_notices() {
    let mut t = Transcript::new();
    for command in ["get_available_models", "get_available_thinking_levels"] {
        apply(
            &mut t,
            &line(
                json!({"type": "response", "command": command, "success": false,
                "error": format!("Unknown command: {command}")}),
            ),
        );
    }
    assert!(kinds(&t).is_empty());
    assert_eq!(t.pi().models, None);
    apply(
        &mut t,
        &line(
            json!({"type": "response", "command": "set_model", "success": false,
            "error": "No API key for x/y"}),
        ),
    );
    assert_eq!(kinds(&t), ["notice"]);
}

/// The option answers are not kept in a transcript's history (they are
/// asked for again on every attachment); a rebuild keeps those of the
/// transcript it replaces, the levels only for the same model.
#[test]
fn option_answers_are_kept_by_the_history_and_rebuilds() {
    use crate::agent::Keep;
    let models = resp("get_available_models", json!({"models": []}));
    let levels = resp("get_available_thinking_levels", json!({"levels": []}));
    let state = resp("get_state", json!({}));
    // Shown and kept, as every record a transcript does not omit.
    assert_eq!(crate::pi::agent::keep(&models), Keep::Line);
    assert_eq!(crate::pi::agent::keep(&levels), Keep::Line);
    assert_eq!(crate::pi::agent::keep(&state), Keep::Line);

    let opus = model("anthropic", "claude-opus-5-5", None, true);
    let mut old = Transcript::new();
    apply(
        &mut old,
        &resp("get_state", json!({"model": opus, "thinkingLevel": "low"})),
    );
    apply(
        &mut old,
        &resp("get_available_models", json!({"models": [opus]})),
    );
    apply(
        &mut old,
        &resp(
            "get_available_thinking_levels",
            json!({"levels": ["off", "low"]}),
        ),
    );
    let mut same = Transcript::new();
    apply(
        &mut same,
        &resp("get_state", json!({"model": opus, "thinkingLevel": "low"})),
    );
    same.keep_status_of(&old);
    assert_eq!(same.model_settings(), old.model_settings());

    let other = model("anthropic", "claude-haiku-5-5", None, true);
    let mut changed = Transcript::new();
    apply(
        &mut changed,
        &resp("get_state", json!({"model": other, "thinkingLevel": "low"})),
    );
    changed.keep_status_of(&old);
    assert_eq!(changed.model_settings().models.len(), 1);
    assert!(changed.model_settings().thinking_levels.is_empty());
}

/// A `message_update` whose `contentIndex` is far past the message's
/// blocks is shown as a record that could not be parsed, and makes no
/// blocks; one a few blocks ahead (a stream joined mid-message) fills the
/// blocks before it.
#[test]
fn a_content_index_far_past_the_blocks_is_malformed() {
    let update = |ci: u64| {
        line(json!({"type": "message_update", "assistantMessageEvent":
            {"type": "text_delta", "contentIndex": ci, "delta": "x"}}))
    };
    let mut t = Transcript::new();
    apply(&mut t, &update(u64::MAX));
    apply(&mut t, &update(65));
    assert_eq!(kinds(&t), ["raw", "raw"]);
    assert!(
        t.items[0].to_value()["reason"]
            .as_str()
            .unwrap()
            .starts_with("could not parse: contentIndex")
    );
    let mut t = Transcript::new();
    apply(&mut t, &update(64));
    let ItemBody::Assistant { blocks, .. } = &t.items[0].body else {
        panic!("{:?}", t.items)
    };
    assert_eq!(blocks.len(), 65);
    // Up to as far again past the 65 blocks it has (130 then), and no
    // further.
    apply(&mut t, &update(129));
    apply(&mut t, &update(195));
    assert_eq!(kinds(&t), ["assistant", "raw"]);
    let ItemBody::Assistant { blocks, .. } = &t.items[0].body else {
        panic!("{:?}", t.items)
    };
    assert_eq!(blocks.len(), 130);
}

/// After a compaction the line shows the context as unknown, as pi does,
/// until pi tells it again: the stats answered before it do not count.
#[test]
fn a_compaction_makes_the_context_unknown() {
    let stats = |percent: Value| {
        line(
            json!({"type": "response", "command": "get_session_stats", "success": true,
            "data": {"cost": 1.5, "contextUsage": {"tokens": 546000, "contextWindow": 1000000,
                     "percent": percent}}}),
        )
    };
    let text = |t: &Transcript| t.to_value()["stats"]["text"].as_str().unwrap().to_owned();
    for compaction in [
        json!({"type": "compaction_end", "reason": "threshold", "aborted": false,
            "result": {"summary": "s", "tokensBefore": 546000}}),
        json!({"type": "message_end", "message": {"role": "compactionSummary",
            "summary": "s", "tokensBefore": 546000}}),
    ] {
        let mut t = Transcript::new();
        apply(&mut t, &stats(json!(54.6)));
        assert_eq!(text(&t), "$1.500 54.6%/1.0M (auto)");
        apply(&mut t, &line(compaction.clone()));
        assert_eq!(text(&t), "$1.500 ?/1.0M (auto)", "{compaction}");
        apply(&mut t, &stats(json!(3.2)));
        assert_eq!(text(&t), "$1.500 3.2%/1.0M (auto)");
    }
    // Stats without a context usage: unknown too.
    let mut t = Transcript::new();
    apply(
        &mut t,
        &line(
            json!({"type": "response", "command": "get_session_stats", "success": true,
            "data": {"cost": 0.5}}),
        ),
    );
    apply(
        &mut t,
        &line(json!({"type": "compaction_end", "aborted": false, "result": {}})),
    );
    assert_eq!(text(&t), "$0.500 ?/0 (auto)");
    // An aborted compaction changes nothing.
    let mut t = Transcript::new();
    apply(&mut t, &stats(json!(54.6)));
    apply(
        &mut t,
        &line(json!({"type": "compaction_end", "aborted": true, "result": null})),
    );
    assert_eq!(text(&t), "$1.500 54.6%/1.0M (auto)");
}

/// pi's state saying a run no longer streams settles it, as an
/// `agent_settled` the transcript did not read would: unfinished tools are
/// interrupted, the message stops streaming, and the run's dialogs close
/// (not one asked outside a run).
#[test]
fn a_state_that_no_longer_streams_settles_the_run() {
    let state = |streaming: bool| {
        line(
            json!({"type": "response", "command": "get_state", "success": true,
            "data": {"isStreaming": streaming}}),
        )
    };
    let request = |id: &str| {
        line(
            json!({"type": "extension_ui_request", "id": id, "method": "confirm",
            "title": "?"}),
        )
    };
    let mut t = Transcript::new();
    apply(&mut t, &request("outside"));
    apply(&mut t, &line(json!({"type": "agent_start"})));
    apply(&mut t, &request("inside"));
    apply(
        &mut t,
        &line(json!({"type": "message_update", "assistantMessageEvent":
            {"type": "toolcall_start", "contentIndex": 0, "id": "c1", "toolName": "bash"}})),
    );
    apply(&mut t, &state(true));
    assert!(t.streaming);
    assert_eq!(t.request("inside"), Some(("confirm", true)));
    apply(&mut t, &state(false));
    assert!(!t.streaming);
    assert_eq!(t.request("inside"), Some(("confirm", false)));
    assert_eq!(t.request("outside"), Some(("confirm", true)));
    assert_eq!(tools(&t)[0]["status"], "interrupted");
    assert!(t.items.iter().all(|i| !matches!(
        i.body,
        ItemBody::Assistant {
            streaming: true,
            ..
        }
    )));
    assert_eq!(t.pi().open_assistant, None);
    // Not streaming before: nothing to settle.
    let mut t = Transcript::new();
    apply(&mut t, &request("outside"));
    apply(&mut t, &state(false));
    assert_eq!(t.request("outside"), Some(("confirm", true)));
}

/// Our answer marks only a dialog that still waits: one that ended
/// (closed, timed out, answered) keeps how it ended.
#[test]
fn an_answer_marks_only_a_pending_dialog() {
    let mut t = Transcript::new();
    apply(&mut t, &line(json!({"type": "agent_start"})));
    apply(
        &mut t,
        &line(
            json!({"type": "extension_ui_request", "id": "d1", "method": "confirm",
            "title": "?"}),
        ),
    );
    apply(
        &mut t,
        &line(json!({"type": "agent_settled", "aborted": false})),
    );
    assert!(!t.request_answered("d1", &json!({"confirmed": true})));
    assert_eq!(content(&t).next().unwrap().to_value()["response"], "closed");
    apply(
        &mut t,
        &line(
            json!({"type": "extension_ui_request", "id": "d2", "method": "confirm",
            "title": "?"}),
        ),
    );
    assert!(t.request_answered("d2", &json!({"confirmed": true})));
    assert!(!t.request_answered("d2", &json!({"cancelled": true})));
    let d2 = t.items.iter().rev().find_map(|i| match &i.body {
        ItemBody::Request { response, .. } => response.clone(),
        _ => None,
    });
    assert_eq!(d2.as_deref(), Some("confirmed: true"));
}

/// What a tool item's data derives from its arguments (the pretty
/// arguments, an edit's diff) is made once per arguments: kept while
/// other parts of the item change, made again when they change.
#[test]
fn tool_arguments_are_derived_once_per_arguments() {
    let edit = |new: &str| json!({"path": "a.rs", "oldText": "a\nb", "newText": new});
    let mut tool = ToolItem::new(
        "c1".into(),
        "edit".into(),
        None,
        edit("a\nc"),
        ToolPhase::Running,
    );
    let first: *const _ = tool.derived();
    assert_eq!(tool.derived().diff_text, "  a\n- b\n+ c");
    // Another part changes; the same arguments again.
    tool.partial = Some(json!({"content": [{"type": "text", "text": "…"}]}));
    tool.set_args(edit("a\nc"));
    assert!(std::ptr::eq(first, tool.derived()), "kept");
    tool.set_args(edit("a\nd"));
    assert_eq!(tool.derived().diff_text, "  a\n- b\n+ d");
    let data = Item {
        key: 1,
        body: ItemBody::Tool(Box::new(tool)),
        rev: 1,
    }
    .to_value();
    assert_eq!(data["diff_text"], "  a\n- b\n+ d");
    assert_eq!(data["has_diff"], true);
    assert!(
        data["args_text"]
            .as_str()
            .unwrap()
            .contains("\"newText\": \"a\\nd\"")
    );
}

/// An edit too large to compare in [`EDIT_DIFF_TIMEOUT`] still shows
/// every line, without holding the view up for long.
#[test]
fn a_huge_edit_diff_is_bounded_in_time() {
    use crate::transcript::data::EDIT_DIFF_TIMEOUT;
    let lines = |tag: &str| {
        (0..20_000)
            .map(|i| format!("{tag} {}", (i * 7919) % 20_000))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let args = json!({"oldText": lines("old"), "newText": lines("new")});
    let start = std::time::Instant::now();
    let diff = edit_diff(&args);
    assert!(
        start.elapsed() < EDIT_DIFF_TIMEOUT * 30,
        "{:?}",
        start.elapsed()
    );
    assert_eq!(diff.lines().filter(|l| l.starts_with("- ")).count(), 20_000);
    assert_eq!(diff.lines().filter(|l| l.starts_with("+ ")).count(), 20_000);
}

/// The dialog fixture (rendered by the pixel comparison of pi's
/// rendering) ends with a run that waits on a select and a confirm
/// dialog.
#[test]
fn the_dialog_fixture_leaves_two_dialogs_open() {
    let mut t = Transcript::new();
    for l in include_str!("../../../tests/fixtures/pi-session-dialog.jsonl").lines() {
        apply(&mut t, &Line::parse(l.as_bytes()));
    }
    let open: Vec<_> = t.pending_requests().into_iter().map(|d| d.id).collect();
    assert_eq!(open, ["dlg-select-1", "dlg-confirm-1"]);
    assert_eq!(t.request("dlg-select-1"), Some(("select", true)));
    assert_eq!(t.request("dlg-confirm-1"), Some(("confirm", true)));
}

//! Integration test: a fake Claude Code (`tests/fake_claude.py`, written
//! from the documented stream-json format, not captured) under local
//! babysit, driven through the engine as the app drives it.
//!
//! Covers detection (a `claude` program run directly with stream-json
//! input and output is a controlled `claude` session), the transcript built
//! from its output by the read-only driver, and the keyed-send prompt path
//! (a prompt goes through the outbox with `babysit send --key` and leaves
//! it once written).
//!
//! Needs `babysit` on PATH (or `BABYSIT_APP_BABYSIT`) and `python3`. Without
//! babysit the test is skipped unless `BABYSIT_APP_REQUIRE_BABYSIT` is set (CI).

#![cfg(unix)]

use std::time::{Duration, Instant};

use babysit_app_core::engine::{Action, Engine, EngineHandle};
use babysit_app_core::transport::{CliTransport, RunSpec, SharedTransport, Transport};
use serde_json::{Value, json};

fn babysit_available() -> bool {
    let program = std::env::var(CliTransport::ENV_OVERRIDE).unwrap_or_else(|_| "babysit".into());
    std::process::Command::new(program)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn block<T>(f: impl std::future::Future<Output = T>) -> T {
    futures::executor::block_on(f)
}

fn state(h: &EngineHandle) -> Value {
    block(h.state()).expect("state")
}

/// Waits until `f` holds for `$`, and returns that `$`.
fn wait(h: &EngineHandle, what: &str, f: impl Fn(&Value) -> bool) -> Value {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let d = state(h);
        if f(&d) {
            return d;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}: {d:#}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn act(h: &EngineHandle, action: Value) -> Result<Value, String> {
    let action: Action = serde_json::from_value(action).expect("an action");
    block(h.action(action))
}

fn items(d: &Value) -> Vec<Value> {
    d["current"]["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// The items of `kind` with `field` equal to `value`.
fn has(d: &Value, kind: &str, field: &str, value: &str) -> bool {
    items(d)
        .iter()
        .any(|i| i["kind"] == kind && i[field] == value)
}

/// A `claude` executable (by name) in a scratch directory that runs the
/// fake.
fn fake_claude() -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = std::env::temp_dir().join(format!("babysit-app-claude-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_claude.py");
    let path = dir.join("claude");
    std::fs::write(
        &path,
        format!("#!/bin/sh\nexec python3 -u '{script}' \"$@\"\n"),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn a_claude_session_is_detected_shown_and_prompted() {
    if !babysit_available() {
        assert!(
            std::env::var_os("BABYSIT_APP_REQUIRE_BABYSIT").is_none(),
            "babysit is required but not found"
        );
        eprintln!("skipping: babysit not found");
        return;
    }
    let claude = fake_claude();
    let cli = CliTransport::new();
    let session = block(cli.run(&RunSpec {
        host: "local".into(),
        id: None,
        command: vec![
            claude.to_string_lossy().into_owned(),
            "-p".into(),
            "--input-format".into(),
            "stream-json".into(),
            "--output-format=stream-json".into(),
            "--verbose".into(),
            "--replay-user-messages".into(),
        ],
    }))
    .expect("start fake claude");
    let h = Engine::spawn(SharedTransport::new(CliTransport::new()), None);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Detected: a controlled `claude` session, shown by the default
        // filter.
        let d = wait(&h, "the session's row", |d| {
            d["sessions"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|r| r["id"] == session.id.as_str()))
        });
        let row = d["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == session.id.as_str())
            .unwrap()
            .clone();
        assert_eq!(row["session_kind"], "agent");
        assert_eq!(row["agent"], true);
        assert_eq!(row["read_only"], false);

        act(
            &h,
            json!({"name": "open_session", "host": "local", "id": session.id}),
        )
        .unwrap();
        let d = wait(&h, "the open session", |d| {
            d["session"]["id"] == session.id.as_str() && d["session"]["connected"] == true
        });
        assert_eq!(d["session"]["kind"], "agent");
        assert_eq!(d["session"]["kind_label"], "Claude");
        assert_eq!(d["actions"]["send_prompt"]["enabled"], true);
        assert!(d["actions"]["abort"]["enabled"] != true || d["current"]["streaming"] != true);

        // A prompt goes through the outbox, Claude echoes it back
        // (`--replay-user-messages`) and answers; the outbox empties
        // once it is written.
        let prompt = |text: &str| {
            act(
                &h,
                json!({"name": "send_prompt", "host": "local", "id": session.id, "text": text}),
            )
            .unwrap();
        };
        prompt("hello");
        let d = wait(&h, "the answer", |d| {
            has(d, "assistant", "text", "echo: hello") && d["current"]["streaming"] == false
        });
        assert!(has(&d, "user", "text", "hello"), "{:#}", d["current"]);
        assert!(has(&d, "assistant", "thinking", "thinking about hello"));
        wait(&h, "the outbox emptied", |d| {
            d["session"]["outbox"].as_array().is_some_and(Vec::is_empty)
        });
        assert_eq!(d["current"]["stats"]["model_text"], "fake-claude-model");
        assert_eq!(d["current"]["stats"]["cost_text"], "$0.010 (sub)");

        // A tool call and its result.
        prompt("/tool ls");
        let d = wait(&h, "the tool", |d| {
            has(d, "assistant", "text", "echo: /tool ls") && d["current"]["streaming"] == false
        });
        let tool = items(&d)
            .into_iter()
            .find(|i| i["kind"] == "tool")
            .expect("a tool item");
        assert_eq!(tool["tool_name"], "Bash");
        assert_eq!(tool["summary"], "ls");
        assert_eq!(tool["result_text"], "ran: ls");
        assert_eq!(tool["status"], "done");
        assert_eq!(d["current"]["stats"]["cost_text"], "$0.020 (sub)");
        // Every record is shown: the rate limit events as raw rows; only
        // the partial messages (`stream_event`) are omitted.
        let raw: Vec<_> = items(&d)
            .into_iter()
            .filter(|i| i["kind"] == "raw")
            .collect();
        assert!(
            raw.iter().all(|i| i["label"] == "rate_limit_event"),
            "{:#}",
            d["current"]
        );
        // Two prompts, each once.
        let users = items(&d).iter().filter(|i| i["kind"] == "user").count();
        assert_eq!(users, 2);

        // A slow tool, interrupted: one keyed control request; Claude ends
        // the run (the interrupted notice), and takes a prompt after it.
        prompt("/slow 30");
        wait(&h, "the slow tool running", |d| {
            d["actions"]["abort"]["enabled"] == true
                && d["current"]["streaming"] == true
                && items(d)
                    .iter()
                    .any(|i| i["kind"] == "tool" && i["status"] == "running")
        });
        act(
            &h,
            json!({"name": "abort", "host": "local", "id": session.id}),
        )
        .unwrap();
        let d = wait(&h, "the interrupted run", |d| {
            has(d, "notice", "text", "interrupted") && d["current"]["streaming"] == false
        });
        assert!(d["actions"]["abort"]["enabled"] != true || d["current"]["streaming"] != true);
        prompt("after");
        wait(&h, "the answer after the interrupt", |d| {
            has(d, "assistant", "text", "echo: after") && d["current"]["streaming"] == false
        });
    }));
    drop(h);
    block(cli.kill(&session)).expect("kill fake claude");
    let _ = std::fs::remove_dir_all(claude.parent().unwrap());
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

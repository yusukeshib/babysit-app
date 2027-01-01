//! The control commands (`action`, `actions`, `schema`, `state`, `watch`,
//! `wait`) run as processes against an engine on a fake transport served
//! on a socket of its own (`--socket`), as the app serves its engine.

#![cfg(all(unix, not(target_os = "ios")))]

use std::io::{BufRead as _, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use babysit_app_core::control::{Bound, Hooks, bind_or_connect};
use babysit_app_core::engine::{self, Engine, EngineHandle};
use babysit_app_core::screen::Screen;
use babysit_app_core::transport::{
    Attachment, KeyedSend, LogStream, RemoteHost, RunSpec, SessionInfo, SessionRef, SessionScope,
    SessionStatus, SharedTransport, Transport,
};
use serde_json::{Value, json};

/// Two running pi sessions on `local`, `s1` and `s2`, which take titles,
/// keyed sends (`babysit send --key`, recorded) and can be killed;
/// nothing else works.
#[derive(Default)]
struct Fake {
    titles: std::sync::Mutex<std::collections::HashMap<String, String>>,
    killed: std::sync::Mutex<Vec<String>>,
    sent: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
}

impl Transport for Fake {
    async fn status(&self, _: &SessionRef) -> Result<SessionStatus> {
        bail!("none")
    }
    fn attach(&self, _: &SessionRef, _: u64) -> Result<Attachment> {
        bail!("none")
    }
    fn log(&self, _: &SessionRef, _: u64, _: bool) -> Result<LogStream> {
        bail!("none")
    }
    async fn screenshot(&self, _: &SessionRef) -> Result<Screen> {
        bail!("none")
    }
    async fn list(&self, host: &str, _: SessionScope) -> Result<Vec<SessionInfo>> {
        if host != "local" {
            return Ok(Vec::new());
        }
        let titles = self.titles.lock().unwrap().clone();
        let killed = self.killed.lock().unwrap().clone();
        ["s1", "s2"]
            .into_iter()
            .map(|id| {
                let state = if killed.iter().any(|k| k == id) {
                    "exited"
                } else {
                    "running"
                };
                SessionInfo::from_value(json!({"id": id, "host": "local",
                    "state": state, "started_at": "2020-01-01T00:00:00Z",
                    "title": titles.get(id), "cmd": ["pi", "--mode", "rpc"]}))
            })
            .collect()
    }
    async fn hosts(&self, _: &[String]) -> Result<Vec<RemoteHost>> {
        Ok(Vec::new())
    }
    async fn run(&self, _: &RunSpec) -> Result<SessionRef> {
        bail!("none")
    }
    async fn kill(&self, s: &SessionRef) -> Result<()> {
        self.killed.lock().unwrap().push(s.id.clone());
        Ok(())
    }
    async fn send_keyed(&self, s: &SessionRef, _: &str, text: &str) -> Result<KeyedSend> {
        self.sent
            .lock()
            .unwrap()
            .push((s.id.clone(), text.to_owned()));
        Ok(KeyedSend::Sent {
            offset: 0,
            duplicate: false,
        })
    }
    async fn set_title(&self, s: &SessionRef, title: Option<&str>) -> Result<()> {
        let mut titles = self.titles.lock().unwrap();
        match title {
            Some(t) => titles.insert(s.id.clone(), t.to_owned()),
            None => titles.remove(&s.id),
        };
        Ok(())
    }
}

/// The local host's sidebar section: whether it is closed.
const COLLAPSED: &str = "$.sessions[0].collapsed";

/// An engine served on a socket of its own.
struct App {
    socket: PathBuf,
    _engine: EngineHandle,
    /// What the fake transport sent with `babysit send --key`.
    sent: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
}

impl App {
    /// Serves an engine for test `name`, once its session list has loaded.
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("bsa-cli-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let socket = dir.join("control.sock");
        let fake = Fake::default();
        let sent = fake.sent.clone();
        let engine = Engine::spawn_with(SharedTransport::new(fake), engine::Options::default());
        let Bound::Listening(listener) = bind_or_connect(&socket).unwrap() else {
            panic!("no app answers yet");
        };
        listener.serve(engine.clone(), Hooks::none());
        let app = Self {
            socket,
            _engine: engine,
            sent,
        };
        let loaded = app.run(&[
            "wait",
            "--path",
            "$.deck.list_loaded",
            "--equals",
            "true",
            "--timeout",
            "20s",
        ]);
        assert_eq!(code(&loaded), 0, "{}", text(&loaded.stderr));
        let section = app.json(&["state", "--path", "$.sessions[0]"]);
        assert_eq!(section["collapsed"], false, "{section}");
        app
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_babysit-app"));
        c.args(args)
            .arg("--socket")
            .arg(&self.socket)
            .env_remove("BABYSIT_SESSION_ID");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Runs `args`, which succeeds, and reads its output.
    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert_eq!(code(&out), 0, "{args:?}: {}", text(&out.stderr));
        parse(&out.stdout)
    }

    /// Starts `args`, reading its stdout lines.
    fn spawn(&self, args: &[&str]) -> (Child, mpsc::Receiver<String>) {
        let mut child = self
            .command(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        (child, rx)
    }

    /// Toggles the local section: the action's revision.
    fn toggle(&self) -> u64 {
        self.json(&["action", "toggle_host", "host=local"])["rev"]
            .as_u64()
            .unwrap()
    }
}

fn code(out: &Output) -> i32 {
    out.status.code().expect("an exit status")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn parse(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or_else(|e| panic!("{e}: {}", text(bytes)))
}

/// Waits for `child` to exit, up to `limit`.
fn wait_exit(child: &mut Child, limit: Duration) -> i32 {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code().expect("an exit status");
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("still running after {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn actions_run_and_refusals_exit_1() {
    let app = App::new("action");
    // `key=value`: a string.
    let rev = app.toggle();
    // The state of the action's revision, as one line in a pipe.
    let out = app.run(&["state", "--path", COLLAPSED, "--min-rev", &rev.to_string()]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "true\n");
    let s = app.json(&[
        "state",
        "--path",
        COLLAPSED,
        "--min-rev",
        &rev.to_string(),
        "--rev",
    ]);
    assert!(s["rev"].as_u64().unwrap() >= rev, "{s}");
    assert_eq!(s["value"], true);
    // `key:=json`: JSON, here a string.
    let r = app.json(&["action", "toggle_host", r#"host:="local""#]);
    let s = app.json(&[
        "state",
        "--path",
        COLLAPSED,
        "--min-rev",
        &r["rev"].to_string(),
    ]);
    assert_eq!(s, false);
    // The whole action as JSON.
    let r = app.json(&["action", r#"{"name": "toggle_host", "host": "local"}"#]);
    let s = app.json(&[
        "state",
        "--path",
        COLLAPSED,
        "--min-rev",
        &r["rev"].to_string(),
    ]);
    assert_eq!(s, true);
    // A JSON argument of another type than the action takes: the app's
    // error.
    let out = app.run(&["action", "toggle_host", "host:=1"]);
    assert_eq!(code(&out), 1);
    // A guard: no update is offered.
    let out = app.run(&["action", "apply_update"]);
    assert_eq!(code(&out), 1);
    assert!(text(&out.stdout).is_empty());
    assert!(!text(&out.stderr).trim().is_empty());
    // Not an action.
    let out = app.run(&["action", "no_such_action"]);
    assert_eq!(code(&out), 1, "{}", text(&out.stderr));
    // Usage errors.
    for args in [
        &["action", "toggle_host", "host:=nope"][..],
        &["action", "toggle_host", "host"],
        &["action", "toggle_host", "host=a", "host=b"],
        &["action", "{1}"],
        &["action", r#"{"name": "toggle_host"}"#, "host=local"],
        &["action"],
    ] {
        let out = app.run(args);
        assert_eq!(code(&out), 2, "{args:?}: {}", text(&out.stderr));
    }
    // A bad path is refused.
    let out = app.run(&["state", "--path", "sessions"]);
    assert_eq!(code(&out), 1);
}

#[test]
fn the_actor_is_named_in_notices() {
    let app = App::new("actor");
    // `--as`, else the babysit session's id, else `cli`.
    for (args, env, prefix) in [
        (&["--as", "tester"][..], Some("0151"), "tester: "),
        (&[], Some("0151"), "babysit 0151: "),
        (&[], None, "cli: "),
    ] {
        app.json(&["action", "hide_settings"]);
        let mut c = app.command(&["action", "show_settings"]);
        c.args(args);
        if let Some(id) = env {
            c.env("BABYSIT_SESSION_ID", id);
        }
        let out = c.output().unwrap();
        assert_eq!(code(&out), 0, "{}", text(&out.stderr));
        let rev = parse(&out.stdout)["rev"].to_string();
        let notices = app.json(&["state", "--path", "$.deck.notices", "--min-rev", &rev]);
        let texts: Vec<&str> = notices
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|n| n["text"].as_str())
            .collect();
        assert!(texts.iter().any(|t| t.starts_with(prefix)), "{texts:?}");
    }
}

/// What opens and closes the UI's sheets reaches the UI from the command
/// line, with what it names (`window::tests` has the sheets themselves).
#[test]
fn the_sheets_are_asked_for_from_the_command_line() {
    let app = App::new("sheets");
    for (args, want) in [
        (&["show_settings"][..], r#"{"kind": "show_settings"}"#),
        (&["hide_settings"], r#"{"kind": "hide_settings"}"#),
        (
            &["begin_rename", "host=local", "id=0151", "title=Mine"],
            r#"{"kind": "begin_rename", "host": "local", "id": "0151",
                "label": "Mine", "title": "Mine"}"#,
        ),
        (
            &["begin_rename_host", "host=ts://far", "label=Mine"],
            r#"{"kind": "begin_rename_host", "host": "ts://far", "name": "far",
                "label": "Mine", "custom_label": "Mine"}"#,
        ),
        (&["cancel_rename"], r#"{"kind": "cancel_rename"}"#),
    ] {
        let rev = app.json(&[&["action"][..], args].concat())["rev"].to_string();
        let requests = app.json(&["state", "--path", "$.app.requests", "--min-rev", &rev]);
        let last = requests.as_array().unwrap().last().unwrap();
        assert_eq!(last["action"], parse(want.as_bytes()));
    }
}

#[test]
fn actions_list_and_say_what_can_run() {
    let app = App::new("actions");
    let out = app.run(&["actions"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let list = text(&out.stdout);
    assert!(
        list.lines().any(|l| l.starts_with("toggle_host ")),
        "{list}"
    );
    // The app's list is this executable's.
    let offline = app.run(&["actions", "--offline"]);
    assert_eq!(text(&offline.stdout), list);
    let out = app.run(&["actions", "--available"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let available = text(&out.stdout);
    let line = |name: &str| {
        let lines: Vec<&str> = available.lines().collect();
        let i = lines
            .iter()
            .position(|l| l.starts_with(&format!("{name} ")))
            .unwrap_or_else(|| panic!("{name}: {available}"));
        (lines[i], lines.get(i + 1).copied().unwrap_or_default())
    };
    let (update, reason) = line("apply_update");
    assert!(update.contains(" no "), "{update}");
    assert!(reason.trim().starts_with('('), "{reason}");
    let (toggle, _) = line("toggle_host");
    assert!(toggle.contains(" yes "), "{toggle}");
    // As JSON: the socket's `schema actions`, with `$.actions`.
    let all = app.json(&["actions", "--available", "--json"]);
    let entry = |name: &str| {
        all["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == name)
            .cloned()
            .unwrap()
    };
    assert_eq!(entry("apply_update")["enabled"], false);
    assert!(entry("apply_update")["reason"].is_string());
    assert_eq!(entry("toggle_host")["enabled"], true);
    assert!(all["schema"]["oneOf"].is_array());
    let plain = app.json(&["actions", "--json"]);
    assert!(plain["actions"][0].get("enabled").is_none());
    // One action: its arguments and their schema.
    let out = app.run(&["actions", "toggle_host", "--available"]);
    let one = text(&out.stdout);
    assert!(one.starts_with("toggle_host: "), "{one}");
    assert!(one.contains("Available now."), "{one}");
    assert!(one.contains("  host (required)"), "{one}");
    assert!(one.contains(r#"schema: {"type":"string"}"#), "{one}");
    let one = app.json(&["actions", "stop_session", "--json"]);
    assert_eq!(one["schema"]["properties"]["confirmed"]["type"], "boolean");
    let out = app.run(&["actions", "no_such_action"]);
    assert_eq!(code(&out), 1);
}

#[test]
fn schemas_come_from_the_app_or_this_executable() {
    let app = App::new("schema");
    let plain = app.run(&["schema"]);
    assert_eq!(code(&plain), 0);
    assert_eq!(app.run(&["schema", "--data"]).stdout, plain.stdout);
    let types = app.run(&["ui", "types"]);
    assert!(text(&types.stdout).contains("export type Ui = {"));
    for which in ["--data", "--actions"] {
        let online = app.json(&["schema", which]);
        let offline = app.json(&["schema", which, "--offline"]);
        assert_eq!(online, offline, "{which}");
    }
    let data = app.json(&["schema", "--data"]);
    assert!(data["properties"]["sessions"].is_object());
    let out = app.run(&["schema", "--data", "--actions"]);
    assert_eq!(code(&out), 2);
}

#[test]
fn watch_prints_only_changes() {
    let app = App::new("watch");
    let (mut child, lines) = app.spawn(&["watch", "--path", COLLAPSED]);
    let next = || {
        let line = lines
            .recv_timeout(Duration::from_secs(20))
            .expect("a line from watch");
        serde_json::from_str::<Value>(&line).unwrap()
    };
    let first = next();
    assert_eq!(first["value"], false, "{first}");
    // A change elsewhere prints nothing.
    let other = app.json(&["action", "show_settings", "--as", "tester"])["rev"]
        .as_u64()
        .unwrap();
    let rev = app.toggle();
    assert!(rev > other);
    let second = next();
    assert_eq!(second["value"], true, "{second}");
    assert!(second["rev"].as_u64().unwrap() >= rev, "{second}");
    assert!(
        second["actors"]
            .as_array()
            .unwrap()
            .contains(&json!({"agent": "cli"})),
        "{second}"
    );
    assert!(lines.recv_timeout(Duration::from_millis(300)).is_err());
    child.kill().unwrap();
    let _ = child.wait();
    // Without a path: the events.
    let (mut child, lines) = app.spawn(&["watch"]);
    let line = lines.recv_timeout(Duration::from_secs(20)).unwrap();
    let snapshot: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(snapshot["event"], "snapshot");
    assert!(snapshot["data"]["sessions"].is_array());
    app.toggle();
    let line = lines.recv_timeout(Duration::from_secs(20)).unwrap();
    let patch: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(patch["event"], "patch", "{patch}");
    child.kill().unwrap();
    let _ = child.wait();
}

#[test]
fn wait_until_a_value_holds_or_time_out() {
    let app = App::new("wait");
    // Equals.
    let (mut child, lines) = app.spawn(&[
        "wait",
        "--path",
        COLLAPSED,
        "--equals",
        "true",
        "--timeout",
        "20s",
    ]);
    let rev = app.toggle();
    assert_eq!(wait_exit(&mut child, Duration::from_secs(20)), 0);
    let out: Value = serde_json::from_str(&lines.recv().unwrap()).unwrap();
    assert_eq!(out["value"], true);
    assert!(out["rev"].as_u64().unwrap() >= rev);
    // Already true: at once.
    let now = app.json(&["wait", "--path", COLLAPSED, "--truthy"]);
    assert_eq!(now["value"], true);
    // Changed: toggled until it sees a change.
    let (mut child, lines) = app.spawn(&["wait", "--path", COLLAPSED, "--changed"]);
    let deadline = Instant::now() + Duration::from_secs(20);
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "wait --changed did not end");
        app.toggle();
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(wait_exit(&mut child, Duration::ZERO), 0);
    let out: Value = serde_json::from_str(&lines.recv().unwrap()).unwrap();
    assert!(out["value"].is_boolean(), "{out}");
    // Timeout: exit status 4.
    let started = Instant::now();
    let out = app.run(&[
        "wait",
        "--path",
        COLLAPSED,
        "--equals",
        "12345",
        "--timeout",
        "300ms",
    ]);
    assert_eq!(code(&out), 4, "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("timed out"),
        "{}",
        text(&out.stderr)
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    // Usage errors: no condition, two, a bad timeout or value.
    for args in [
        &["wait", "--path", COLLAPSED][..],
        &["wait", "--path", COLLAPSED, "--truthy", "--changed"],
        &["wait", "--path", COLLAPSED, "--truthy", "--timeout", "soon"],
        &["wait", "--path", COLLAPSED, "--equals", "nope"],
    ] {
        let out = app.run(args);
        assert_eq!(code(&out), 2, "{args:?}: {}", text(&out.stderr));
    }
}

#[test]
fn no_app_exits_3() {
    let dir = std::env::temp_dir().join(format!("bsa-cli-{}-none", std::process::id()));
    let socket = dir.join("control.sock");
    for args in [
        &["state"][..],
        &["action", "toggle_host", "host=local"],
        &["actions"],
        &["schema", "--data"],
        &["watch"],
        &["wait", "--path", "$.x", "--truthy"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_babysit-app"))
            .args(args)
            .arg("--socket")
            .arg(&socket)
            .output()
            .unwrap();
        assert_eq!(code(&out), 3, "{args:?}");
        assert!(
            text(&out.stderr).contains("not running"),
            "{}",
            text(&out.stderr)
        );
    }
    // What needs no app works without one.
    for args in [
        &["actions", "--offline"][..],
        &["schema", "--actions", "--offline"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_babysit-app"))
            .args(args)
            .arg("--socket")
            .arg(&socket)
            .output()
            .unwrap();
        assert_eq!(code(&out), 0, "{args:?}");
    }
}

#[test]
fn view_and_screenshot_need_a_window() {
    // An engine served without a window (as here): `no window`, exit 1.
    let app = App::new("nowindow");
    for args in [
        &["view"][..],
        &["view", "--json", "--node", "composer"],
        &["screenshot", "--json"],
    ] {
        let out = app.run(args);
        assert_eq!(code(&out), 1, "{args:?}");
        assert!(text(&out.stdout).is_empty(), "{args:?}");
        assert!(
            text(&out.stderr).contains("no window"),
            "{args:?}: {}",
            text(&out.stderr)
        );
    }
}

/// Waits until the value at `path` equals `value` (JSON).
fn wait_for(app: &App, path: &str, value: &str) {
    let out = app.run(&[
        "wait",
        "--path",
        path,
        "--equals",
        value,
        "--timeout",
        "20s",
    ]);
    assert_eq!(code(&out), 0, "{path} = {value}: {}", text(&out.stderr));
}

#[test]
fn shortcuts_open_rename_and_list() {
    let app = App::new("shortcuts");
    // Nothing open: `current` and `prompt` say so, exit 1.
    for args in [&["current"][..], &["prompt", "hi"]] {
        let out = app.run(args);
        assert_eq!(code(&out), 1, "{args:?}");
        assert!(
            text(&out.stderr).contains("no session is open"),
            "{}",
            text(&out.stderr)
        );
    }
    // The global options before the command.
    let mut c = Command::new(env!("CARGO_BIN_EXE_babysit-app"));
    let out = c
        .args(["--as", "tester", "--socket"])
        .arg(&app.socket)
        .args(["open", "local/s1"])
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let rev = parse(&out.stdout)["rev"].to_string();
    let notices = app.json(&["state", "--path", "$.deck.notices", "--min-rev", &rev]);
    assert!(notices.to_string().contains("tester: "), "{notices}");
    let current = app.json(&["current", "--json"]);
    assert_eq!(current["host"], "local");
    assert_eq!(current["id"], "s1");
    let human = app.run(&["current"]);
    assert!(
        text(&human.stdout).contains("id: s1\n"),
        "{}",
        text(&human.stdout)
    );
    // `next` opens the other row.
    let r = app.json(&["next"]);
    let id = app.json(&[
        "state",
        "--path",
        "$.session.id",
        "--min-rev",
        &r["rev"].to_string(),
    ]);
    assert_eq!(id, "s2");
    // An id alone: the host of its row.
    app.json(&["open", "s1"]);
    wait_for(&app, "$.session.id", "\"s1\"");
    // `rename` of the open session shows in `sessions` with the host's next list.
    app.json(&["rename", "Renamed"]);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let rows = app.json(&["sessions", "--json"]);
        let s1 = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "s1")
            .cloned();
        if s1.is_some_and(|r| r["title"] == "Renamed") {
            break;
        }
        assert!(Instant::now() < deadline, "{rows}");
        std::thread::sleep(Duration::from_millis(200));
    }
    let table = app.run(&["sessions"]);
    let table = text(&table.stdout);
    assert!(
        table
            .lines()
            .any(|l| l.starts_with("* local/s1") && l.ends_with("Renamed")),
        "{table}"
    );
}

/// `prompt --session` sends to a session that is not open (the human's
/// view stays), and `outbox ls --all` lists every session's entries.
#[test]
fn prompt_a_session_that_is_not_open() {
    let app = App::new("prompt-elsewhere");
    app.json(&["open", "local/s1"]);
    wait_for(&app, "$.session.id", "\"s1\"");
    // Nothing waits for it yet.
    let all = app.json(&["outbox", "ls", "--all", "--json"]);
    assert_eq!(all, json!([]));
    app.json(&["prompt", "--session", "local/s2", "hello s2"]);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !app
        .sent
        .lock()
        .unwrap()
        .iter()
        .any(|(id, t)| id == "s2" && t.contains("hello s2"))
    {
        assert!(Instant::now() < deadline, "not sent");
        std::thread::sleep(Duration::from_millis(20));
    }
    // Written through s2's connection, made in the background: it stays
    // until the agent answers it (as the open session's do); the open
    // session is still s1.
    wait_for(&app, "$.outbox[0].state", "\"sent\"");
    assert_eq!(app.json(&["state", "--path", "$.session.id"]), "s1");
    // Reads name a session too, without changing the open one.
    assert_eq!(
        app.json(&["state", "--session", "local/s2", "--path", "$.session.id"]),
        "s2"
    );
    assert_eq!(
        app.json(&[
            "state",
            "--session",
            "local/s2",
            "--path",
            "$.session.outbox[0].text"
        ]),
        "hello s2"
    );
    let out = app.run(&["transcript", "--session", "local/s2", "--json"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let out = app.run(&["model", "--session", "local/s2", "--json"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let out = app.run(&["actions", "--available", "--session", "local/s2", "--json"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert_eq!(app.json(&["state", "--path", "$.session.id"]), "s1");
    // A session that is not listed: refused, exit 1, saying why.
    let out = app.run(&["prompt", "--session", "local/nope", "hi"]);
    assert_eq!(code(&out), 1);
    assert!(
        text(&out.stderr).contains("not in the session list"),
        "{}",
        text(&out.stderr)
    );
    // Once stopped, s2 refuses it; its entry cannot have been queued.
    app.json(&["stop", "--yes", "--session", "local/s2"]);
    // (Refused once the host's next list says it ended.)
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let out = app.run(&["notices", "--json"]);
        let ended = text(&out.stdout).contains("stopped s2");
        if ended {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let out = app.run(&["prompt", "--session", "local/s2", "late"]);
        if code(&out) == 1 {
            assert!(
                // Its guard says why, as for the open session.
                text(&out.stderr).contains("not sent"),
                "{}",
                text(&out.stderr)
            );
            break;
        }
        // Sent before the list said so: it fails as the row says, or was written.
        assert!(Instant::now() < deadline, "never refused");
        std::thread::sleep(Duration::from_millis(200));
    }
    wait_for(&app, "$.outbox", "[]");
}

#[test]
fn stop_asks_the_window_without_yes() {
    let app = App::new("stop");
    app.json(&["open", "local/s1"]);
    wait_for(&app, "$.session.id", "\"s1\"");
    let out = app.run(&["stop"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("confirm"),
        "{}",
        text(&out.stderr)
    );
    let rev = parse(&out.stdout)["rev"].to_string();
    let confirm = app.json(&["state", "--path", "$.deck.confirm_stop", "--min-rev", &rev]);
    assert!(!confirm.is_null(), "{confirm}");
    app.json(&["action", "cancel_stop"]);
    // With --yes: at once, for another session too.
    let out = app.run(&["stop", "--yes", "--session", "local/s2"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert!(text(&out.stderr).is_empty(), "{}", text(&out.stderr));
    let rev = parse(&out.stdout)["rev"].to_string();
    let confirm = app.json(&["state", "--path", "$.deck.confirm_stop", "--min-rev", &rev]);
    assert!(confirm.is_null(), "{confirm}");
}

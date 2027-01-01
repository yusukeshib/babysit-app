//! What the data model tests share: an engine on a fake transport, driven
//! through the states of [`engine_states`].

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use babysit_app_core::engine::{Action, Engine, EngineHandle, View};
use babysit_app_core::filter::FilterField;
use babysit_app_core::screen::{Screen, parse_screenshot};
use babysit_app_core::sessions::{GroupBy, ListGroup};
use babysit_app_core::tail::TRANSCRIPT_STEP_BYTES;
use babysit_app_core::transport::{
    Attachment, LogStream, RunSpec, SessionInfo, SessionRef, SessionState, SessionStatus,
    SharedTransport, Transport, parse_list,
};
use babysit_app_core::ui::DataUses;
use futures::io::AsyncRead;
use serde_json::{Value, json};

const ALL_KINDS: &[u8] = include_bytes!("../fixtures/babysit-list-all-kinds.json");
const SESSIONS: [&[u8]; 2] = [
    include_bytes!("../fixtures/pi-session.jsonl"),
    include_bytes!("../fixtures/pi-session-tools.jsonl"),
];
/// Records of the item kinds the recorded sessions lack: a dialog, a title
/// (a notice), unknown records (raw) and a line that is not JSON (text);
/// and, last, the options of the model settings (after the recorded
/// `get_state`, whose model is `anthropic/claude-opus-5-5`).
const EXTRA: &str = r#"{"type":"extension_ui_request","id":"d1","method":"select","title":"Pick","options":["a","b"],"timeout":600000}
{"type":"extension_ui_request","id":"d2","method":"setTitle","title":"Recorded"}
{"type":"mystery_record","n":1}
{"type":"mystery_record","n":2}
not a JSON line
{"type":"response","command":"get_available_models","success":true,"data":{"models":[{"provider":"anthropic","id":"claude-opus-5-5","name":"Claude Opus 5.5","reasoning":true},{"provider":"openai","id":"gpt-6","reasoning":true}]}}
{"type":"response","command":"get_available_thinking_levels","success":true,"data":{"levels":["off","low","high"]}}
"#;

/// A transport without processes: `log` streams the session's output from
/// `outputs` (then waits when following), everything is running, nothing
/// can be started, and lists are polled (no `babysit events`).
struct Fake {
    rows: Vec<SessionInfo>,
    outputs: BTreeMap<String, Arc<Vec<u8>>>,
}

/// `data` from `pos` on, then nothing while following (the session keeps
/// running), else the end.
struct Output {
    data: Arc<Vec<u8>>,
    pos: usize,
    follow: bool,
}

impl AsyncRead for Output {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        let rest = &self.data[self.pos.min(self.data.len())..];
        if rest.is_empty() {
            return if self.follow {
                Poll::Pending
            } else {
                Poll::Ready(Ok(0))
            };
        }
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        self.pos += n;
        Poll::Ready(Ok(n))
    }
}

impl Fake {
    fn output(&self, s: &SessionRef) -> Arc<Vec<u8>> {
        self.outputs.get(&s.id).cloned().unwrap_or_default()
    }
}

impl Transport for Fake {
    /// Its `log` reads the plain output, as a babysit older than 0.30.0:
    /// windows and steps are sized by the output they cover.
    fn log_flags(&self, _: &str) -> babysit_app_core::transport::LogFlags {
        babysit_app_core::transport::LogFlags::Plain
    }
    async fn status(&self, s: &SessionRef) -> Result<SessionStatus> {
        Ok(SessionStatus {
            state: SessionState::Running,
            output_bytes: self.output(s).len() as u64,
            exit_code: None,
        })
    }
    fn attach(&self, _: &SessionRef, _: u64) -> Result<Attachment> {
        bail!("no attach here")
    }
    fn log(&self, s: &SessionRef, since: u64, follow: bool) -> Result<LogStream> {
        Ok(LogStream {
            reader: Box::pin(Output {
                data: self.output(s),
                pos: since as usize,
                follow,
            }),
            guard: Box::new(()),
        })
    }
    async fn screenshot(&self, _: &SessionRef) -> Result<Screen> {
        parse_screenshot(
            br#"{"cols":10,"rows":2,"screen_seq":3,"screen_hash":"h",
                "cells":[{"char":"o","col":0,"row":0},{"char":"k","col":1,"row":0}]}"#,
        )
    }
    async fn list(
        &self,
        host: &str,
        _: babysit_app_core::transport::SessionScope,
    ) -> Result<Vec<SessionInfo>> {
        Ok(self
            .rows
            .iter()
            .filter(|r| r.host == host)
            .cloned()
            .collect())
    }
    async fn hosts(
        &self,
        _known: &[String],
    ) -> Result<Vec<babysit_app_core::transport::RemoteHost>> {
        let mut hosts: Vec<String> = self
            .rows
            .iter()
            .map(|r| r.host.clone())
            .filter(|h| h != "local")
            .collect();
        hosts.sort();
        hosts.dedup();
        Ok(hosts
            .into_iter()
            .map(babysit_app_core::transport::RemoteHost::new)
            .collect())
    }
    async fn run(&self, _: &RunSpec) -> Result<SessionRef> {
        bail!("no new sessions here")
    }
    async fn kill(&self, _: &SessionRef) -> Result<()> {
        Ok(())
    }
}

fn block<T>(f: impl std::future::Future<Output = T>) -> T {
    futures::executor::block_on(f)
}

thread_local! {
    /// The optional fields the states read (see [`engine_states_with`]).
    static USES: std::cell::Cell<Option<DataUses>> = const { std::cell::Cell::new(None) };
}

fn state(h: &EngineHandle) -> Value {
    let uses = USES.get();
    let mut r = block(h.call(babysit_app_core::engine::Method::State {
        uses,
        min_rev: None,
        session: None,
    }))
    .expect("state");
    r["value"].take()
}

/// Waits until `f` holds for `$`, and returns that `$`.
fn wait(h: &EngineHandle, what: &str, f: impl Fn(&Value) -> bool) -> Value {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let d = state(h);
        if f(&d) {
            return d;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}: {d:#}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn act(h: &EngineHandle, action: Action) -> Result<Value, String> {
    block(h.action(action))
}

/// A running session row of `$.sessions` with this kind.
fn running_row(d: &Value, kind: &str) -> SessionRef {
    let row = d["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["kind"] == "session" && r["session_kind"] == kind && r["running"] == true)
        .unwrap_or_else(|| panic!("no running {kind} row in {:#}", d["sessions"]));
    SessionRef::new(row["host"].as_str().unwrap(), row["id"].as_str().unwrap())
}

/// Every `$` of the run described in the data model test, with every
/// optional field.
#[allow(dead_code)] // not every test uses both
pub fn engine_states() -> Vec<Value> {
    engine_states_with(DataUses::ALL)
}

/// Every `$` of that run, with the optional fields in `uses`.
pub fn engine_states_with(uses: DataUses) -> Vec<Value> {
    let rows = parse_list(ALL_KINDS).unwrap();
    // The pi session's output: the recorded sessions and the extra records,
    // repeated until it is more than a read-only transcript reads at first
    // (so it starts with an `earlier` item).
    let mut once: Vec<u8> = SESSIONS.concat();
    once.extend_from_slice(EXTRA.as_bytes());
    let mut transcript = Vec::new();
    while (transcript.len() as u64) < TRANSCRIPT_STEP_BYTES + once.len() as u64 {
        transcript.extend_from_slice(&once);
    }
    let transcript = Arc::new(transcript);
    // A process's log: long lines first, more than a Log view reads at
    // first (so it starts with a `log_earlier` row).
    let mut log = Vec::new();
    for i in 0..6 {
        log.extend(format!("{i} {}\n", "x".repeat(60_000)).into_bytes());
    }
    log.extend_from_slice(b"hello\n\x1b[31mred\x1b[0m line\nlast\n");
    let log = Arc::new(log);
    let outputs = rows
        .iter()
        .map(|r| {
            let out = match babysit_app_core::sessions::classify(r) {
                babysit_app_core::sessions::SessionKind::Process => log.clone(),
                _ => transcript.clone(),
            };
            (r.id.clone(), out)
        })
        .collect();
    let h = Engine::spawn(SharedTransport::new(Fake { rows, outputs }), None);
    h.set_uses(uses);
    USES.set(Some(uses));

    let mut states = Vec::new();
    states.push(wait(&h, "the first list", |d| {
        d["deck"]["list_loaded"] == true
    }));
    // Every session, a closed host section.
    for (field, value) in [
        (FilterField::Kinds, "agent,subagent,process"),
        (FilterField::RunningOnly, "false"),
    ] {
        act(
            &h,
            Action::SetFilter {
                field,
                value: value.into(),
            },
        )
        .unwrap();
    }
    let d = state(&h);
    let closed = d["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|r| r["kind"] == "host")
        .unwrap()["host"]
        .as_str()
        .unwrap()
        .to_owned();
    act(&h, Action::ToggleHost { host: closed }).unwrap();
    states.push(state(&h));

    // Grouped by type, the processes' section closed; then by host again.
    act(
        &h,
        Action::SetGroupBy {
            value: GroupBy::Kind,
        },
    )
    .unwrap();
    act(
        &h,
        Action::ToggleGroup {
            group: "processes".into(),
        },
    )
    .unwrap();
    states.push(state(&h));

    // Grouped by parent below a plugin's group (a `group` item, then a
    // `space` item).
    let marked = running_row(&states[1], "process");
    act(
        &h,
        Action::SetSessionGroups {
            groups: vec![ListGroup {
                id: "folder:f1".into(),
                title: "Work".into(),
                collapsed: Some(false),
                sessions: vec![marked],
                nested: true,
            }],
        },
    )
    .unwrap();
    act(
        &h,
        Action::SetGroupBy {
            value: GroupBy::Parent,
        },
    )
    .unwrap();
    states.push(state(&h));
    act(&h, Action::SetSessionGroups { groups: Vec::new() }).unwrap();
    act(
        &h,
        Action::SetGroupBy {
            value: GroupBy::Host,
        },
    )
    .unwrap();

    // A read-only pi session with earlier output.
    let pi = running_row(&states[1], "subagent");
    act(
        &h,
        Action::OpenSession {
            host: pi.host.clone(),
            id: pi.id.clone(),
        },
    )
    .unwrap();
    states.push(wait(&h, "the transcript", |d| {
        d["session"]["status"] == "live" && d["current"]["items"][0]["kind"] == "earlier"
    }));
    act(
        &h,
        Action::LoadEarlier {
            host: pi.host.clone(),
            id: pi.id.clone(),
        },
    )
    .unwrap();
    states.push(wait(&h, "the earlier output", |d| {
        d["current"]["prepended"].as_u64().is_some_and(|n| n > 0)
    }));
    // A failed action leaves a notice, commands are not sent to it (a
    // warning notice), and a Stop waits for its confirmation (with no other
    // action in between).
    let _ = act(
        &h,
        Action::NewSession {
            host: "local".into(),
            agent: babysit_app_core::agent::AgentId::Pi,
        },
    );
    let _ = act(
        &h,
        Action::SendRpc {
            host: pi.host.clone(),
            id: pi.id.clone(),
            rpc: json!({"type": "get_state"}),
        },
    );
    states.push(wait(&h, "the notices", |d| {
        d["deck"]["notices"]
            .as_array()
            .is_some_and(|n| n.len() == 2)
    }));
    act(
        &h,
        Action::StopSession {
            host: pi.host.clone(),
            id: pi.id.clone(),
            confirmed: false,
        },
    )
    .unwrap();
    states.push(wait(&h, "the Stop", |d| {
        d["deck"]["confirm_stop"].is_object()
    }));

    // A process: Log, then Screen.
    let process = running_row(&states[1], "process");
    act(
        &h,
        Action::OpenSession {
            host: process.host.clone(),
            id: process.id.clone(),
        },
    )
    .unwrap();
    // Read to the end (not still `loading`), so the state is always the
    // same one.
    states.push(wait(&h, "the log", |d| {
        d["log"]["count"].as_u64().is_some_and(|n| n > 0) && d["session"]["status"] == "live"
    }));
    act(
        &h,
        Action::SetView {
            host: process.host,
            id: process.id,
            view: View::Screen,
        },
    )
    .unwrap();
    states.push(wait(&h, "the screen", |d| d["screen"]["loaded"] == true));
    states
}

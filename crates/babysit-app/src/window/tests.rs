//! Window tests: the view side of the engine (list states, resolving
//! actions, the composer, the sheet, collapsibles, filter controls). The
//! engine's behavior is tested in `babysit_app_core::engine`.

use super::drawer::ListSwipe;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use anyhow::Result;
use babysit_app_core::engine::Engine;
use babysit_app_core::screen::Screen;
use babysit_app_core::transport::{
    Attachment, LogStream, RunSpec, SessionInfo, SessionRef, SessionState, SessionStatus,
    SharedTransport, Transport, parse_list,
};
use babysit_app_core::ui::{ActionProp, Picture};
use futures::Stream;
use futures::channel::mpsc;
use futures::io::{AsyncRead, AsyncWrite};
use gpui_kit::{
    App, Entity, Modifiers, PinchEvent, ScrollDelta, ScrollEvent, TestAppContext, TouchEvent,
    TouchId, TouchPhase, VisualTestContext, point, px,
};
use serde_json::{Value, json};

use super::WindowView;

mod text_size;

const ALL_KINDS: &[u8] =
    include_bytes!("../../../babysit-app-core/tests/fixtures/babysit-list-all-kinds.json");

#[derive(Default)]
struct Log {
    runs: Vec<RunSpec>,
    kills: Vec<SessionRef>,
    titles: Vec<(SessionRef, Option<String>)>,
    /// The hosts' labels (`babysit host-label`).
    labels: std::collections::BTreeMap<String, String>,
    writes: Vec<Value>,
    /// The id of the session each of `writes` went to.
    written_to: Vec<String>,
    /// `write_file` calls: the session, the name and the bytes.
    uploads: Vec<Upload>,
}

type Upload = (SessionRef, String, Vec<u8>);

/// A transport without processes. A deck session's attachment answers its
/// `get_state` when told to ([`Fake::sync`]); the open session (deck or
/// read-only) prints what [`Fake::output`] gives it. Each host's `babysit
/// events` stream sends `hello` and a snapshot, and a new snapshot whenever
/// its rows change.
#[derive(Clone)]
struct Fake {
    log: Arc<Mutex<Log>>,
    rows: Arc<Mutex<Vec<SessionInfo>>>,
    output: Arc<Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>>,
    /// The output of each session read, by id.
    outputs: Arc<Mutex<std::collections::HashMap<String, mpsc::UnboundedSender<Vec<u8>>>>>,
    events: Arc<Mutex<Vec<HostStream>>>,
}

/// A host and one of its `babysit events` streams.
type HostStream = (String, mpsc::UnboundedSender<Vec<u8>>);

impl Fake {
    fn new() -> Self {
        let mut rows = parse_list(ALL_KINDS).unwrap();
        for id in ["s1", "s2"] {
            rows.push(
                SessionInfo::from_value(json!({"id": id, "host": "local",
                    "state": "running", "started_at": "2020-01-01T00:00:00Z",
                    "cmd": ["pi", "--mode", "rpc"]}))
                .unwrap(),
            );
        }
        Self {
            log: Arc::default(),
            rows: Arc::new(Mutex::new(rows)),
            output: Arc::default(),
            outputs: Arc::default(),
            events: Arc::default(),
        }
    }
    /// A `snapshot` event line of `host`'s rows.
    fn snapshot(&self, host: &str) -> Vec<u8> {
        let rows: Vec<Value> = self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.host == host)
            .map(|r| r.raw.clone())
            .collect();
        let mut line = serde_json::to_vec(&json!({"type": "snapshot", "sessions": rows})).unwrap();
        line.push(b'\n');
        line
    }
    /// Sends `host`'s rows on its event streams again.
    fn changed(&self, host: &str) {
        let line = self.snapshot(host);
        for (h, tx) in self.events.lock().unwrap().iter() {
            if h == host {
                let _ = tx.unbounded_send(line.clone());
            }
        }
    }
    fn log<R>(&self, f: impl FnOnce(&Log) -> R) -> R {
        f(&self.log.lock().unwrap())
    }
    /// The open attachment answers its `get_state`: the attachment works,
    /// and the session (whose output is empty: its window, at once) is
    /// live.
    fn sync(&self) {
        let id = self.log(|l| {
            l.writes
                .iter()
                .rev()
                .find(|w| w["type"] == "get_state")
                .map(|w| w["id"].clone())
                .unwrap()
        });
        self.output(
            &json!({"type": "response", "command": "get_state", "id": id,
            "success": true, "data": {"isStreaming": false}}),
        );
    }
    /// Session `id` prints `line`.
    fn output_of(&self, id: &str, line: &Value) {
        let mut bytes = serde_json::to_vec(line).unwrap();
        bytes.push(b'\n');
        let outputs = self.outputs.lock().unwrap();
        outputs[id].unbounded_send(bytes).unwrap();
    }
    /// The commands `kind` written to session `id`.
    fn written(&self, id: &str, kind: &str) -> Vec<Value> {
        self.log(|l| {
            let to = l.written_to.iter().zip(&l.writes);
            to.filter(|(s, w)| *s == id && w["type"] == kind)
                .map(|(_, w)| w.clone())
                .collect()
        })
    }
    /// Session `id` answers its `get_state`.
    fn sync_of(&self, id: &str) {
        let asked = self.written(id, "get_state").last().unwrap()["id"].clone();
        self.output_of(
            id,
            &json!({"type": "response", "command": "get_state", "id": asked,
            "success": true, "data": {"isStreaming": false}}),
        );
    }
    /// The open attachment prints `line`.
    fn output(&self, line: &Value) {
        let mut bytes = serde_json::to_vec(line).unwrap();
        bytes.push(b'\n');
        let tx = self.output.lock().unwrap();
        tx.as_ref().unwrap().unbounded_send(bytes).unwrap();
    }
}

struct Reader {
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    pending: Vec<u8>,
}

impl AsyncRead for Reader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.pending.is_empty() {
            match Pin::new(&mut self.rx).poll_next(cx) {
                Poll::Ready(Some(b)) => self.pending = b,
                Poll::Ready(None) | Poll::Pending => return Poll::Pending,
            }
        }
        let n = buf.len().min(self.pending.len());
        buf[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        Poll::Ready(Ok(n))
    }
}

struct Recorder {
    log: Arc<Mutex<Log>>,
    session: String,
    buf: Vec<u8>,
}

impl AsyncWrite for Recorder {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut TaskContext<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.buf.extend_from_slice(data);
        let to = self.session.clone();
        while let Some(p) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=p).collect();
            let v: Value = serde_json::from_slice(&line).unwrap();
            let mut log = self.log.lock().unwrap();
            log.writes.push(v);
            log.written_to.push(to.clone());
        }
        Poll::Ready(Ok(data.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_close(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl Transport for Fake {
    async fn status(&self, _: &SessionRef) -> Result<SessionStatus> {
        Ok(SessionStatus {
            state: SessionState::Running,
            output_bytes: 0,
            exit_code: None,
        })
    }
    fn attach(&self, session: &SessionRef, _since: u64) -> Result<Attachment> {
        let (tx, rx) = mpsc::unbounded();
        *self.output.lock().unwrap() = Some(tx.clone());
        self.outputs.lock().unwrap().insert(session.id.clone(), tx);
        Ok(Attachment {
            reader: Box::pin(Reader {
                rx,
                pending: Vec::new(),
            }),
            writer: Box::pin(Recorder {
                log: self.log.clone(),
                session: session.id.clone(),
                buf: Vec::new(),
            }),
            guard: Box::new(()),
        })
    }
    /// A read-only session's output: what [`Fake::output`] prints, like an
    /// attachment's. Without following, nothing more (the end of what was
    /// printed).
    fn log(&self, session: &SessionRef, _since: u64, follow: bool) -> Result<LogStream> {
        if !follow {
            return Ok(LogStream {
                reader: Box::pin(futures::io::empty()),
                guard: Box::new(()),
            });
        }
        let (tx, rx) = mpsc::unbounded();
        *self.output.lock().unwrap() = Some(tx.clone());
        self.outputs.lock().unwrap().insert(session.id.clone(), tx);
        Ok(LogStream {
            reader: Box::pin(Reader {
                rx,
                pending: Vec::new(),
            }),
            guard: Box::new(()),
        })
    }
    async fn screenshot(&self, _: &SessionRef) -> Result<Screen> {
        anyhow::bail!("no screen")
    }
    /// Records the upload and answers with its path in the uploads
    /// directory; a file named `old.txt` meets an older babysit.
    async fn write_file(
        &self,
        session: &SessionRef,
        name: &str,
        mut data: babysit_app_core::transport::BoxReader,
    ) -> Result<String> {
        use futures::AsyncReadExt as _;
        let mut bytes = Vec::new();
        data.read_to_end(&mut bytes).await?;
        if name == "old.txt" {
            return Err(babysit_app_core::transport::ProcessFailed {
                command: "babysit put".into(),
                code: Some(2),
                stderr: "error: unrecognized subcommand 'put'\n\nUsage: babysit".into(),
            }
            .into());
        }
        self.log
            .lock()
            .unwrap()
            .uploads
            .push((session.clone(), name.to_owned(), bytes));
        Ok(format!("/home/u/.babysit/uploads/{}/{name}", session.id))
    }
    fn events(
        &self,
        host: &str,
        _: babysit_app_core::transport::SessionScope,
    ) -> Result<LogStream> {
        let (tx, rx) = mpsc::unbounded();
        tx.unbounded_send(b"{\"type\":\"hello\",\"protocol\":1}\n".to_vec())
            .unwrap();
        tx.unbounded_send(self.snapshot(host)).unwrap();
        self.events.lock().unwrap().push((host.to_owned(), tx));
        Ok(LogStream {
            reader: Box::pin(Reader {
                rx,
                pending: Vec::new(),
            }),
            guard: Box::new(()),
        })
    }
    async fn list(
        &self,
        _: &str,
        _: babysit_app_core::transport::SessionScope,
    ) -> Result<Vec<SessionInfo>> {
        anyhow::bail!("events instead")
    }
    /// `ts://h1` and the remote hosts of the rows.
    async fn hosts(
        &self,
        _known: &[String],
    ) -> Result<Vec<babysit_app_core::transport::RemoteHost>> {
        let mut hosts = vec!["ts://h1".to_owned()];
        for r in self.rows.lock().unwrap().iter() {
            if r.host != "local" && !hosts.contains(&r.host) {
                hosts.push(r.host.clone());
            }
        }
        Ok(hosts
            .into_iter()
            .map(babysit_app_core::transport::RemoteHost::new)
            .collect())
    }
    async fn run(&self, spec: &RunSpec) -> Result<SessionRef> {
        let mut log = self.log.lock().unwrap();
        log.runs.push(spec.clone());
        let id = format!("new{}", log.runs.len());
        Ok(SessionRef::new(spec.host.clone(), id))
    }
    async fn kill(&self, session: &SessionRef) -> Result<()> {
        self.log.lock().unwrap().kills.push(session.clone());
        Ok(())
    }
    async fn host_label(
        &self,
        host: &str,
        change: babysit_app_core::transport::LabelChange,
    ) -> Result<Option<String>> {
        use babysit_app_core::transport::LabelChange;
        let labels = &mut self.log.lock().unwrap().labels;
        match change {
            LabelChange::Read => {}
            LabelChange::Set(l) => {
                labels.insert(host.to_owned(), l);
            }
            LabelChange::Clear => {
                labels.remove(host);
            }
        }
        Ok(labels.get(host).cloned())
    }
    async fn set_title(&self, session: &SessionRef, title: Option<&str>) -> Result<()> {
        self.log
            .lock()
            .unwrap()
            .titles
            .push((session.clone(), title.map(str::to_owned)));
        for r in self.rows.lock().unwrap().iter_mut() {
            if r.host == session.host && r.id == session.id {
                r.title = title.map(str::to_owned);
                match title {
                    Some(t) => r.raw["title"] = json!(t),
                    None => {
                        r.raw.as_object_mut().unwrap().remove("title");
                    }
                }
            }
        }
        self.changed(&session.host);
        Ok(())
    }
}

fn open_window<'a>(
    cx: &'a mut TestAppContext,
    fake: &Fake,
    state: Option<std::path::PathBuf>,
) -> (Entity<WindowView>, &'a mut VisualTestContext) {
    open_window_with(cx, fake, state, None, false)
}

/// [`open_window`] with the settings of an earlier app's file
/// (`legacy`), on a touch screen or not.
fn open_window_with<'a>(
    cx: &'a mut TestAppContext,
    fake: &Fake,
    state: Option<std::path::PathBuf>,
    legacy: Option<babysit_app_core::ui::data::AppSettings>,
    touch: bool,
) -> (Entity<WindowView>, &'a mut VisualTestContext) {
    // The engine runs on its own thread and wakes the window's tasks.
    cx.executor().allow_parking();
    cx.update(gpui_kit::init);
    let (platform, requests) = crate::platform::AppPlatform::new(touch);
    let engine = {
        Engine::spawn_with(
            SharedTransport::new(fake.clone()),
            babysit_app_core::engine::Options {
                platform: Some(platform.clone()),
                legacy_settings: legacy,
                state: state.map(babysit_app_core::engine::StateFile::read_write),
                ..Default::default()
            },
        )
    };
    let (view, cx) = cx.add_window_view(|window, cx| {
        let mut v = WindowView::new(Some(engine), window, cx);
        v.serve_platform(requests, cx);
        v.test_platform = Some(platform);
        v.touch = touch;
        v
    });
    settle(cx, &view, "the first list", |v, _| {
        v.data()["deck"]["list_loaded"] == true
    });
    (view, cx)
}

/// Runs the window until `f` holds (the engine answers on its own thread).
fn settle(
    cx: &mut VisualTestContext,
    view: &Entity<WindowView>,
    what: &str,
    f: impl Fn(&WindowView, &App) -> bool,
) {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        if view.read_with(cx, |v, cx| f(v, cx)) {
            return;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn action(cx: &mut VisualTestContext, view: &Entity<WindowView>, spec: Value, item: Option<Value>) {
    let spec: ActionProp = serde_json::from_value(spec).unwrap();
    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.run_action(&spec, None, item.as_ref(), window, cx)
        })
    });
    answered(cx, view);
}

/// [`action`] without waiting for the engine's answer (one that waits for
/// the agent, which the test answers after).
fn action_sent(cx: &mut VisualTestContext, view: &Entity<WindowView>, spec: Value) {
    let spec: ActionProp = serde_json::from_value(spec).unwrap();
    cx.update(|window, cx| view.update(cx, |v, cx| v.run_action(&spec, None, None, window, cx)));
    cx.run_until_parked();
}

/// Runs the window until the engine answered every action sent, and the
/// data shows what it answered.
fn answered(cx: &mut VisualTestContext, view: &Entity<WindowView>) {
    settle(cx, view, "the engine's answers", |v, _| {
        v.in_flight.0 == 0 && v.rev >= v.in_flight.1
    });
}

fn data(cx: &mut VisualTestContext, view: &Entity<WindowView>) -> Value {
    view.read_with(cx, |v, _| v.data().clone())
}

/// The ids of the sheets shown.
fn sheets(cx: &mut VisualTestContext, view: &Entity<WindowView>) -> Vec<String> {
    view.read_with(cx, |v, _| {
        let mut shown = Vec::new();
        super::layout::shown_sheets(&v.layout, &mut shown);
        shown.into_iter().map(|n| n.id.clone()).collect()
    })
}

/// What a sheet of the UI's own (`rename`, `rename_host` or `settings`) is
/// about, null while it is not shown.
fn ui_sheet(cx: &mut VisualTestContext, view: &Entity<WindowView>, name: &str) -> Value {
    let id = format!("{}-sheet", name.replace('_', "-"));
    if !sheets(cx, view).contains(&id) {
        return Value::Null;
    }
    let app = data(cx, view)["app"].clone();
    if name == "settings" {
        return app["settings_info"].clone();
    }
    let requests = app["requests"].as_array().unwrap();
    let asked = requests
        .iter()
        .rfind(|r| r["action"]["kind"] == format!("begin_{name}"));
    asked.unwrap()["action"].clone()
}

fn input_text(cx: &mut VisualTestContext, view: &Entity<WindowView>, id: &str) -> String {
    view.read_with(cx, |v, cx| v.inputs[id].read(cx).value().to_string())
}

fn set_input(cx: &mut VisualTestContext, view: &Entity<WindowView>, id: &str, text: &str) {
    let state = view.read_with(cx, |v, _| v.inputs[id].clone());
    cx.update(|window, cx| state.update(cx, |s, cx| s.set_value(text, window, cx)));
}

fn items_len(d: &Value, key: &str) -> usize {
    d.pointer(key).and_then(Value::as_array).map_or(0, Vec::len)
}

#[gpui_kit::test]
fn lists_follow_the_engine(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    let d = data(cx, &view);
    assert!(items_len(&d, "/sessions") > 0);
    view.read_with(cx, |v, _| {
        assert_eq!(v.list_item_count("sessions"), items_len(&d, "/sessions"))
    });
    // Open a row (item scope): the transcript list tracks its items.
    let row = d["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "s1")
        .cloned()
        .unwrap();
    action(cx, &view, json!("open_session"), Some(row));
    settle(cx, &view, "s1 open", |v, _| {
        v.data()["session"]["id"] == "s1"
            && fake.log(|l| l.writes.iter().any(|w| w["type"] == "get_state"))
    });
    fake.sync();
    fake.output(&json!({"type": "message_end", "message": {"role": "user",
        "content": [{"type": "text", "text": "hello"}]}}));
    settle(cx, &view, "an item", |v, _| {
        items_len(v.data(), "/current/items") > 0
    });
    settle(cx, &view, "the transcript list", |v, _| {
        v.list_item_count("transcript") == items_len(v.data(), "/current/items")
    });
    // The row is selected in the list's items too.
    view.read_with(cx, |v, _| {
        let items = &v.lists["sessions"].items;
        assert!(
            items
                .iter()
                .any(|i| i["id"] == "s1" && i["selected"] == true)
        );
        assert_eq!(**items, *v.data()["sessions"].as_array().unwrap());
    });
}

#[gpui_kit::test]
fn composer_clears_only_what_was_sent(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "s1"}),
        None,
    );
    settle(cx, &view, "connecting", |_, _| {
        fake.log(|l| l.writes.iter().any(|w| w["type"] == "get_state"))
    });
    // Not connected: Enter queues it in the outbox and clears the text.
    // (This fake's babysit has no keyed send: it waits for the attachment.)
    set_input(cx, &view, "input", "hello");
    cx.update(|window, cx| view.update(cx, |v, cx| v.submit("input", window, cx)));
    settle(cx, &view, "the cleared input", |v, cx| {
        v.inputs["input"].read(cx).value().is_empty()
    });
    settle(cx, &view, "the queued entry", |v, _| {
        v.data()["session"]["outbox"][0]["text"] == "hello"
    });
    redraw(cx, &view);
    assert!(fake.log(|l| !l.writes.iter().any(|w| w["type"] == "prompt")));
    // An empty composer sends nothing.
    action(
        cx,
        &view,
        json!({"name": "send_prompt", "input": "input"}),
        None,
    );

    // Live: written once.
    fake.sync();
    settle(cx, &view, "the prompt", |_, _| {
        fake.log(|l| l.writes.iter().any(|w| w["type"] == "prompt"))
    });
    let prompts: Vec<Value> = fake.log(|l| {
        l.writes
            .iter()
            .filter(|w| w["type"] == "prompt")
            .cloned()
            .collect()
    });
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0]["message"], "hello");
}

#[gpui_kit::test]
fn sheet_stop_and_unresolved_actions(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);

    // No session open and no item: nothing to stop, a notice says why.
    action(cx, &view, json!("stop_session"), None);
    let d = data(cx, &view);
    assert_eq!(view_notice(&d)["level"], "error");
    // The window's notice is its own: the engine's stays as it was.
    assert_eq!(d["deck"]["notices"][0], Value::Null);
    assert!(fake.log(|l| l.kills.is_empty()));

    // On the Mac a host the UI gives (a host header's +) is
    // known: a session starts there at once, with no sheet (and no folder:
    // the transport starts it in the home folder).
    action(
        cx,
        &view,
        json!({"name": "begin_new_session", "host": "local"}),
        None,
    );
    assert_eq!(data(cx, &view)["app"]["sheets"]["new_session"], Value::Null);
    settle(cx, &view, "the new session", |v, _| {
        v.data()["session"]["id"] == "new1"
    });
    let runs = fake.log(|l| l.runs.clone());
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].host, "local");

    // Without a host (the sidebar's +, ⌘N) the Mac opens the sheet too,
    // the open session's host chosen first; Cancel closes it, starting
    // nothing.
    action(cx, &view, json!("begin_new_session"), None);
    assert_eq!(
        data(cx, &view)["app"]["sheets"]["new_session"]["host"],
        "local"
    );
    action(cx, &view, json!("cancel_new_session"), None);
    assert_eq!(data(cx, &view)["app"]["sheets"]["new_session"], Value::Null);
    assert_eq!(fake.log(|l| l.runs.len()), 1);

    // On a touch screen the sheet chooses the host; starting closes it.
    view.update(cx, |v, _| v.touch = true);
    if let Some(p) = view.read_with(cx, |v, _| v.test_platform.clone()) {
        p.set_touch(true);
    }
    action(
        cx,
        &view,
        json!({"name": "begin_new_session", "host": "local"}),
        None,
    );
    let d = data(cx, &view);
    assert_eq!(d["app"]["sheets"]["new_session"]["host"], "local");
    // The engine's data model has no sheet; a patch keeps it.
    action(
        cx,
        &view,
        json!({"name": "toggle_host", "value": "ts://h1"}),
        None,
    );
    settle(cx, &view, "the patch", |v, _| {
        v.data()["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["key"] == "host:ts://h1" && i["collapsed"] == true)
    });
    assert_eq!(
        data(cx, &view)["app"]["sheets"]["new_session"]["host"],
        "local"
    );
    let form = json!({"name": "new_session", "host": "local"});
    action(cx, &view, form, None);
    assert_eq!(data(cx, &view)["app"]["sheets"]["new_session"], Value::Null);
    settle(cx, &view, "the second new session", |v, _| {
        v.data()["session"]["id"] == "new2"
    });
    let runs = fake.log(|l| l.runs.clone());
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1].host, "local");
    view.update(cx, |v, _| v.touch = false);

    // A read-only row's Stop asks first (item scope).
    let d = data(cx, &view);
    action(
        cx,
        &view,
        json!({"name": "set_filter", "field": "kinds", "value": "deck,pi_rpc,process"}),
        None,
    );
    settle(cx, &view, "every kind", |v, _| {
        v.data()["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["session_kind"] == "process")
    });
    let _ = d;
    let d = data(cx, &view);
    let proc_row = d["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["session_kind"] == "process")
        .cloned()
        .unwrap();
    action(cx, &view, json!("stop_session"), Some(proc_row.clone()));
    settle(cx, &view, "the confirmation", |v, _| {
        v.data()["deck"]["confirm_stop"]["id"] == proc_row["id"]
    });
    assert!(fake.log(|l| l.kills.is_empty()));
    // A double-click's second click is not the confirmation.
    std::thread::sleep(babysit_app_core::engine::CONFIRM_DELAY);
    action(cx, &view, json!("stop_session"), Some(proc_row.clone()));
    settle(cx, &view, "the kill", |_, _| {
        fake.log(|l| l.kills.len()) == 1
    });
}

#[gpui_kit::test]
fn collapsible_state_is_per_session(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "s1"}),
        None,
    );
    settle(cx, &view, "s1", |v, _| v.data()["session"]["id"] == "s1");
    view.update(cx, |v, cx| {
        v.set_expanded(
            "transcript-3-tool".into(),
            true,
            Some(("transcript".into(), 99)),
            cx,
        )
    });
    view.read_with(cx, |v, _| {
        assert_eq!(v.expanded.get("transcript-3-tool"), Some(&true))
    });
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "s2"}),
        None,
    );
    settle(cx, &view, "s2", |v, _| v.data()["session"]["id"] == "s2");
    view.read_with(cx, |v, _| assert!(v.expanded.is_empty()));
}

/// A remembered collapsible's toggle goes to the engine for the session
/// shown, and comes back in its data when the session is shown again.
#[gpui_kit::test]
fn remembered_collapsible_comes_back_with_its_session(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    let open = |cx: &mut VisualTestContext, id: &str| {
        action(
            cx,
            &view,
            json!({"name": "open_session", "host": "local", "session": id}),
            None,
        );
        settle(cx, &view, id, |v, _| v.data()["session"]["id"] == id);
    };
    open(cx, "s1");
    view.update(cx, |v, cx| {
        v.remember_collapsible("children".into(), false, cx)
    });
    settle(cx, &view, "the saved toggle", |v, _| {
        v.data()["session"]["collapsibles"]["children"] == false
    });
    open(cx, "s2");
    view.read_with(cx, |v, _| {
        assert!(v.data()["session"]["collapsibles"]["children"].is_null())
    });
    open(cx, "s1");
    view.read_with(cx, |v, _| {
        assert_eq!(v.data()["session"]["collapsibles"]["children"], false)
    });
}

/// Text typed in the composer and not sent stays with its session: another
/// session starts with its own (empty at first), and going back gives the
/// first one's text back.
#[gpui_kit::test]
fn composer_text_is_per_session(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    let open = |cx: &mut VisualTestContext, id: &str| {
        action(
            cx,
            &view,
            json!({"name": "open_session", "host": "local", "session": id}),
            None,
        );
        settle(cx, &view, id, |v, _| v.data()["session"]["id"] == id);
    };
    let composer = |cx: &mut VisualTestContext| {
        view.read_with(cx, |v, cx| v.inputs["input"].read(cx).value().to_string())
    };
    open(cx, "s1");
    set_input(cx, &view, "input", "half a thought");
    open(cx, "s2");
    assert_eq!(composer(cx), "");
    set_input(cx, &view, "input", "for s2");
    open(cx, "s1");
    assert_eq!(composer(cx), "half a thought");
    // Emptied, it is no longer kept.
    set_input(cx, &view, "input", "");
    open(cx, "s2");
    assert_eq!(composer(cx), "for s2");
    open(cx, "s1");
    assert_eq!(composer(cx), "");
}

/// An edit block starts open with its diff (as pi shows it); a click on its
/// chevron collapses it to the header alone, new output keeps it collapsed,
/// and another click opens it again.
#[gpui_kit::test]
fn an_edit_block_starts_open_and_collapses_to_its_header(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    // Runs tool `name` to completion (`args`, a one-line result).
    let tool = |id: &str, name: &str, args: Value| {
        fake.output(&json!({"type": "tool_execution_start", "toolCallId": id,
            "toolName": name, "args": args}));
        fake.output(&json!({"type": "tool_execution_end", "toolCallId": id,
            "toolName": name, "isError": false, "result": {"content":
            [{"type": "text", "text": "Successfully replaced 1 block(s)."}]}}));
    };
    let edit = |n: u32| {
        json!({"path": format!("src/{n}.rs"),
        "edits": [{"oldText": format!("old {n}\nold {n}"), "newText": format!("new {n}")}]})
    };
    // Waits for `n` finished tools; their chevrons' element ids.
    let tools = |cx: &mut VisualTestContext, n: usize| {
        settle(cx, &view, "the tools", |v, _| {
            v.data()["current"]["items"]
                .as_array()
                .is_some_and(|i| i.iter().filter(|i| i["status"] == "done").count() == n)
        });
        redraw(cx, &view);
        data(cx, &view)["current"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["kind"] == "tool")
            .map(|i| format!("transcript-{}-tool-block-toggle", i["key"]))
            .collect::<Vec<_>>()
    };
    let header = |cx: &mut VisualTestContext, id: &str| {
        cx.update(|window, _| {
            find(window, &[], &id.to_owned().into())
                .unwrap_or_else(|| panic!("{id} is drawn"))
                .bounds()
        })
    };
    // How far the header of tool `i + 1` is below that of tool `i`: the
    // height of tool `i` (and the gap).
    let height = |cx: &mut VisualTestContext, ids: &[String], i: usize| {
        f32::from(header(cx, &ids[i + 1]).top() - header(cx, &ids[i]).top())
    };
    let click = |cx: &mut VisualTestContext, id: &str| {
        let center = header(cx, id).center();
        cx.simulate_click(center, gpui_kit::Modifiers::none());
        redraw(cx, &view);
    };
    // An edit, then a bash block (collapsed, nothing to preview).
    tool("c1", "edit", edit(1));
    tool("c2", "bash", json!({"command": "true"}));
    let ids = tools(cx, 2);
    let open = height(cx, &ids, 0);
    // Header, a three-line diff and the result.
    assert!(open > 80., "the edit starts open: {open}");

    click(cx, &ids[0]);
    let collapsed = height(cx, &ids, 0);
    assert!(collapsed < 32., "collapsed: the header alone: {collapsed}");

    // New output (another edit, which starts open) keeps the toggle.
    tool("c3", "edit", edit(3));
    tool("c4", "bash", json!({"command": "true"}));
    let ids = tools(cx, 4);
    assert_eq!(height(cx, &ids, 0), collapsed, "the first stays collapsed");
    assert_eq!(height(cx, &ids, 2), open, "the new edit starts open");

    click(cx, &ids[0]);
    assert_eq!(height(cx, &ids, 0), open, "open again");
}

/// A tool result's links are drawn in the block's header, collapsed and
/// open. A click on one opens it (a `babysit://open` link its session in
/// the window) and does not toggle the block; a click on the chevron does.
#[gpui_kit::test]
fn tool_links_in_the_header_open_without_toggling(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    fake.output(&json!({"type": "tool_execution_start", "toolCallId": "c1",
        "toolName": "job", "args": {"command": "run it"}}));
    fake.output(&json!({"type": "tool_execution_end", "toolCallId": "c1",
        "toolName": "job", "isError": false, "result": {"content":
        [{"type": "text", "text": "started"}], "details": {"links": [
            {"text": "docs", "url": "https://example.com/docs"},
            {"text": "s2", "url": "babysit://open?host=local&session=s2"}]}}}));
    settle(cx, &view, "the tool", |v, _| {
        v.data()["current"]["items"]
            .as_array()
            .is_some_and(|i| i.iter().any(|i| i["has_links"] == true))
    });
    redraw(cx, &view);
    let key = data(cx, &view)["current"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "tool")
        .unwrap()["key"]
        .clone();
    let block = format!("transcript-{key}-tool-block");
    let head_id = format!("{block}-head");
    let toggle = format!("{block}-toggle");
    let link = |i: usize| format!("transcript-{key}-tool-links-run-{i}");
    let bounds = |cx: &mut VisualTestContext, id: &str| {
        cx.update(|window, _| {
            find(window, &[], &id.to_owned().into())
                .unwrap_or_else(|| panic!("{id} is drawn"))
                .bounds()
        })
    };
    let expanded = |cx: &mut VisualTestContext| {
        view.read_with(cx, |v, _| v.expanded.get(block.as_str()).copied())
    };
    // Both links are in the header, the second after the first.
    let head = bounds(cx, &head_id);
    let (docs, s2) = (bounds(cx, &link(0)), bounds(cx, &link(1)));
    for l in [docs, s2] {
        assert!(
            head.contains(&l.center()),
            "a link is in the header: {l:?} in {head:?}"
        );
    }
    assert!(s2.left() > docs.right(), "in order, apart: {docs:?} {s2:?}");
    // With two links the summary is plain text, not a link.
    let summary = format!("transcript-{key}-tool-summary-text");
    cx.update(|window, _| {
        assert!(
            find(window, &[], &summary.clone().into()).is_none(),
            "the summary is not a link"
        )
    });

    // A web link opens with the system; the block stays collapsed.
    cx.simulate_click(docs.center(), gpui_kit::Modifiers::none());
    redraw(cx, &view);
    assert_eq!(cx.opened_url().as_deref(), Some("https://example.com/docs"));
    assert_eq!(expanded(cx), None, "a link click does not toggle");

    // A click on the chevron opens the block; the links stay in the
    // header.
    let chevron = bounds(cx, &toggle);
    assert!(
        head.contains(&chevron.center()),
        "the chevron is in the header"
    );
    cx.simulate_click(chevron.center(), gpui_kit::Modifiers::none());
    redraw(cx, &view);
    assert_eq!(expanded(cx), Some(true), "the chevron toggles");
    let head = bounds(cx, &head_id);
    let s2 = bounds(cx, &link(1));
    assert!(head.contains(&s2.center()), "open, the links stay");

    // A `babysit://open` link opens its session in this window.
    cx.simulate_click(s2.center(), gpui_kit::Modifiers::none());
    settle(cx, &view, "s2", |v, _| v.data()["session"]["id"] == "s2");
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://example.com/docs"),
        "not handed to the system"
    );
}

/// A tool's file path: its context menu downloads the file from the open
/// session, a click downloads and opens it, and a press dragged away becomes a drag out of the window
/// (none in tests: no AppKit view).
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn a_tool_file_path_downloads_from_its_context_menu(cx: &mut TestAppContext) {
    use super::Download;
    use gpui_kit::base::test_support::find;
    use gpui_kit::{MouseButton, MouseDownEvent, MouseMoveEvent};
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    fake.output(&json!({"type": "tool_execution_start", "toolCallId": "c1",
        "toolName": "read", "args": {"path": "src/a.txt"}}));
    settle(cx, &view, "the tool", |v, _| {
        v.data()["current"]["items"]
            .as_array()
            .is_some_and(|i| i.iter().any(|i| i["file"] == "src/a.txt"))
    });
    redraw(cx, &view);
    let key = data(cx, &view)["current"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "tool")
        .unwrap()["key"]
        .clone();
    let path = format!("transcript-{key}-tool-summary-text");
    let at = cx.update(|window, _| {
        find(window, &[], &path.clone().into())
            .unwrap_or_else(|| panic!("{path} is drawn"))
            .bounds()
            .center()
    });
    cx.simulate_event(MouseDownEvent {
        button: MouseButton::Right,
        position: at,
        click_count: 1,
        ..Default::default()
    });
    redraw(cx, &view);
    view.read_with(cx, |v, _| {
        let menu = v.context_menu.as_ref().expect("a context menu");
        assert!(menu.commands.is_empty(), "the menu of `DownloadMenu`");
        let [entry] = menu.entries.as_slice() else {
            panic!("one Download item");
        };
        assert_eq!(entry.label.as_deref(), Some("Download"));
        assert_eq!(
            serde_json::to_value(&entry.action).unwrap(),
            json!({"name": "download", "file": "src/a.txt"})
        );
        match v.session_file("src/a.txt") {
            Some(Download::File { session, path, .. }) => {
                assert_eq!((session.id.as_str(), path.as_str()), ("s1", "src/a.txt"));
            }
            _ => panic!("a file of the open session"),
        }
    });
    // A press outside the menu only closes it (nothing under the menu
    // takes the pointer).
    cx.simulate_click(point(px(2.), px(2.)), Modifiers::default());
    redraw(cx, &view);
    view.read_with(cx, |v, _| assert!(v.context_menu.is_none(), "closed"));
    // A click downloads it and opens it.
    cx.simulate_click(at, Modifiers::default());
    redraw(cx, &view);
    view.read_with(cx, |v, _| match v.opened.as_slice() {
        [Download::File { session, path, .. }] => {
            assert_eq!((session.id.as_str(), path.as_str()), ("s1", "src/a.txt"));
        }
        _ => panic!("one file opened"),
    });
    // A press, then a move past the slop: the drag starts (and the press
    // is used up).
    cx.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position: at,
        click_count: 1,
        ..Default::default()
    });
    view.read_with(cx, |v, _| assert!(v.pending_drag.is_some()));
    cx.simulate_event(MouseMoveEvent {
        position: at + point(px(20.), px(0.)),
        pressed_button: Some(MouseButton::Left),
        ..Default::default()
    });
    view.read_with(cx, |v, _| assert!(v.pending_drag.is_none()));
}

/// A `babysit://open` link with `host=local` in the transcript of a
/// session on another host opens the session on that host: the pi session
/// there named its own sessions `local`.
#[gpui_kit::test]
fn a_local_link_in_a_remote_transcript_opens_on_that_host(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    let fake = Fake::new();
    for id in ["r1", "r2"] {
        fake.rows.lock().unwrap().push(
            SessionInfo::from_value(json!({"id": id, "host": "ts://h2",
                "state": "running", "started_at": "2020-01-01T00:00:00Z",
                "cmd": ["pi", "--mode", "rpc"]}))
            .unwrap(),
        );
    }
    let (view, cx) = open_window(cx, &fake, None);
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "ts://h2", "session": "r1"}),
        None,
    );
    settle(cx, &view, "connecting", |_, _| {
        fake.log(|l| l.writes.iter().any(|w| w["type"] == "get_state"))
    });
    fake.sync();
    settle(cx, &view, "live", |v, _| {
        v.data()["session"]["connected"] == true
    });
    fake.output(&json!({"type": "tool_execution_start", "toolCallId": "c1",
        "toolName": "job", "args": {"command": "run it"}}));
    fake.output(&json!({"type": "tool_execution_end", "toolCallId": "c1",
        "toolName": "job", "isError": false, "result": {"content":
        [{"type": "text", "text": "started"}], "details": {"links": [
            {"text": "docs", "url": "https://example.com/docs"},
            {"text": "r2", "url": "babysit://open?host=local&session=r2"}]}}}));
    settle(cx, &view, "the tool", |v, _| {
        v.data()["current"]["items"]
            .as_array()
            .is_some_and(|i| i.iter().any(|i| i["has_links"] == true))
    });
    redraw(cx, &view);
    let key = data(cx, &view)["current"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "tool")
        .unwrap()["key"]
        .clone();
    let link = format!("transcript-{key}-tool-links-run-1");
    let r2 = cx.update(|window, _| {
        find(window, &[], &link.clone().into())
            .unwrap_or_else(|| panic!("{link} is drawn"))
            .bounds()
    });
    cx.simulate_click(r2.center(), gpui_kit::Modifiers::none());
    settle(cx, &view, "r2 on ts://h2", |v, _| {
        v.data()["session"]["host"] == "ts://h2" && v.data()["session"]["id"] == "r2"
    });
    assert_eq!(data(cx, &view)["deck"]["notices"][0], Value::Null);
    assert_eq!(cx.opened_url(), None, "not handed to the system");
}

/// A click on a running child's id opens the child on its own host, as
/// the list keys it: a child on this machine (`local`) of a session on
/// another host opens here, not on the parent's host.
#[gpui_kit::test]
fn a_child_row_opens_the_child_on_its_own_host(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    let fake = Fake::new();
    {
        let mut rows = fake.rows.lock().unwrap();
        rows.push(pi_row("ts://h2", "lead", None));
        rows.push(pi_row("local", "sub", Some("lead")));
    }
    let (view, cx) = open_window(cx, &fake, None);
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "ts://h2", "session": "lead"}),
        None,
    );
    settle(cx, &view, "lead and its child", |v, _| {
        v.data()["session"]["id"] == "lead" && v.data()["children"][0]["key"] == "local/sub"
    });
    redraw(cx, &view);
    let row = cx.update(|window, _| {
        find(window, &[], &"child-0-child-id-text".into())
            .expect("the child's id is drawn")
            .bounds()
    });
    // Only the id is a link: the row beside it (its label) opens nothing.
    let beside = gpui::point(row.left() - gpui::px(40.), row.center().y);
    cx.simulate_click(beside, gpui_kit::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(data(cx, &view)["session"]["id"], "lead");
    cx.simulate_click(row.center(), gpui_kit::Modifiers::none());
    settle(cx, &view, "sub on local", |v, _| {
        v.data()["session"]["host"] == "local" && v.data()["session"]["id"] == "sub"
    });
    assert_eq!(data(cx, &view)["deck"]["notices"][0], Value::Null);
}

/// A tool result with exactly one link shows it after the summary, as it
/// shows two or more; the summary stays plain text. A click on the link
/// opens it and does not toggle the block.
#[gpui_kit::test]
fn one_tool_link_is_shown_after_the_summary(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    fake.output(&json!({"type": "tool_execution_start", "toolCallId": "c1",
        "toolName": "job", "args": {"description": "Start the job", "command": "x"}}));
    fake.output(&json!({"type": "tool_execution_end", "toolCallId": "c1",
        "toolName": "job", "isError": false, "durationMs": 1200, "result": {"content":
        [{"type": "text", "text": "started"}], "details": {"links": [
            {"text": "job-1", "url": "https://example.com/job-1"}]}}}));
    settle(cx, &view, "the tool", |v, _| {
        v.data()["current"]["items"]
            .as_array()
            .is_some_and(|i| i.iter().any(|i| i["has_links"] == true))
    });
    redraw(cx, &view);
    let key = data(cx, &view)["current"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "tool")
        .unwrap()["key"]
        .clone();
    let block = format!("transcript-{key}-tool-block");
    let bounds = |cx: &mut VisualTestContext, id: &str| {
        cx.update(|window, _| {
            find(window, &[], &id.to_owned().into())
                .unwrap_or_else(|| panic!("{id} is drawn"))
                .bounds()
        })
    };
    let expanded = |cx: &mut VisualTestContext| {
        view.read_with(cx, |v, _| v.expanded.get(block.as_str()).copied())
    };
    let head = bounds(cx, &format!("{block}-head"));
    let link = bounds(cx, &format!("transcript-{key}-tool-links-run-0"));
    assert!(
        head.contains(&link.center()),
        "the link is in the header: {link:?} in {head:?}"
    );
    let summary = format!("transcript-{key}-tool-summary");
    cx.update(|window, _| {
        assert!(
            find(window, &[], &summary.clone().into()).is_none(),
            "the summary is not a link"
        )
    });

    // A click on the link opens it; the block stays collapsed.
    cx.simulate_click(link.center(), gpui_kit::Modifiers::none());
    redraw(cx, &view);
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://example.com/job-1")
    );
    assert_eq!(expanded(cx), None, "a link click does not toggle");
}

/// Only a collapsible's chevron and its toggle target (a tool's name)
/// toggle it: a click on the summary, the room beside it or the status
/// does not.
#[gpui_kit::test]
fn only_the_chevron_and_the_tool_name_toggle_a_tool_block(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    fake.output(&json!({"type": "tool_execution_start", "toolCallId": "c1",
        "toolName": "job", "args": {"description": "Start the job", "command": "x"}}));
    fake.output(&json!({"type": "tool_execution_end", "toolCallId": "c1",
        "toolName": "job", "isError": false, "durationMs": 1200, "result": {"content":
        [{"type": "text", "text": "started"}]}}));
    settle(cx, &view, "the tool", |v, _| {
        v.data()["current"]["items"].as_array().is_some_and(|i| {
            i.iter()
                .any(|i| i["kind"] == "tool" && i["status"] == "done")
        })
    });
    redraw(cx, &view);
    let key = data(cx, &view)["current"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "tool")
        .unwrap()["key"]
        .clone();
    let block = format!("transcript-{key}-tool-block");
    let bounds = |cx: &mut VisualTestContext, id: &str| {
        cx.update(|window, _| {
            find(window, &[], &id.to_owned().into())
                .unwrap_or_else(|| panic!("{id} is drawn"))
                .bounds()
        })
    };
    let expanded = |cx: &mut VisualTestContext| {
        view.read_with(cx, |v, _| v.expanded.get(block.as_str()).copied())
    };
    let click = |cx: &mut VisualTestContext, at: gpui_kit::Point<gpui_kit::Pixels>| {
        cx.simulate_click(at, gpui_kit::Modifiers::none());
        redraw(cx, &view);
    };
    let head = bounds(cx, &format!("{block}-head"));
    let chevron = bounds(cx, &format!("{block}-toggle"));
    let name = bounds(cx, &format!("{block}-toggle-label"));
    // The chevron, then the name, meet at the header's left edge.
    assert_eq!(chevron.left(), head.left());
    assert_eq!(chevron.right(), name.left(), "no gap between them");
    assert!(
        name.right() < head.left() + gpui_kit::px(80.),
        "the name's button is as wide as the name: {name:?} in {head:?}"
    );

    // The summary, the room beside it and the status do not toggle.
    let y = head.center().y;
    for x in [
        name.right() + gpui_kit::px(30.),
        head.center().x,
        head.right() - gpui_kit::px(4.),
    ] {
        click(cx, gpui_kit::point(x, y));
        assert_eq!(expanded(cx), None, "a click at {x:?} does not toggle");
    }

    // The name and the chevron do.
    click(cx, name.center());
    assert_eq!(expanded(cx), Some(true), "the name toggles");
    let chevron = bounds(cx, &format!("{block}-toggle"));
    click(cx, chevron.center());
    assert_eq!(expanded(cx), Some(false), "the chevron toggles");
}

#[gpui_kit::test]
fn filter_controls_show_saved_and_reset_values(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("babysit-app-window-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");
    std::fs::write(&path, r#"{"filter": {"query": "make"}}"#).unwrap();
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, Some(path.clone()));
    // The controls start from the saved values.
    assert_eq!(input_text(cx, &view, "filter-query"), "make");
    // Typing runs the query's `change` action.
    set_input(cx, &view, "filter-query", "worker");
    cx.update(|window, cx| view.update(cx, |v, cx| v.input_changed("filter-query", window, cx)));
    settle(cx, &view, "the query", |v, _| {
        v.data()["filter"]["query"] == "worker"
    });
    // Reset restores the default and the controls show it.
    action(cx, &view, json!("reset_filter"), None);
    settle(cx, &view, "the reset controls", |v, cx| {
        v.data()["filter"]["is_default"] == true
            && v.inputs["filter-query"].read(cx).value().is_empty()
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn update_notice(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    assert_eq!(data(cx, &view)["app"]["update"], Value::Null);
    // Nothing offered: apply_update only says so.
    action(cx, &view, json!("apply_update"), None);
    assert_eq!(data(cx, &view)["app"]["update"], Value::Null);
    // `$.actions` refuses it, so the window does not send it: no notice.
    assert_eq!(data(cx, &view)["deck"]["notices"], json!([]));

    let dir =
        std::env::temp_dir().join(format!("babysit-app-window-update-{}", std::process::id()));
    let staged = crate::update::Staged {
        version: crate::update::Version::parse("0.1.99").unwrap(),
        app: dir.join("missing/babysit.app"),
    };
    offer_update(cx, &view, dir.join("babysit.app"), staged);
    let u = data(cx, &view)["app"]["update"].clone();
    assert_eq!(
        u,
        json!({"version": "0.1.99", "state": "ready", "ready": true, "installing": false,
            "failed": false, "toast": true, "error": null})
    );
    // The install fails (no staged app, no bundle): the notice says why and
    // offers it again; nothing quits.
    action(cx, &view, json!("apply_update"), None);
    settle(cx, &view, "the failed install", |v, _| {
        v.data()["app"]["update"]["state"] == "failed"
    });
    let u = data(cx, &view)["app"]["update"].clone();
    assert_eq!(u["installing"], false);
    assert_eq!(u["failed"], true);
    assert!(u["error"].as_str().is_some_and(|e| !e.is_empty()), "{u}");
}

/// The update thread of `bundle` is `checker` (as in a release app
/// bundle).
fn watch_updates(
    cx: &mut VisualTestContext,
    view: &Entity<WindowView>,
    bundle: std::path::PathBuf,
    checker: crate::update::Checker,
) {
    view.update(cx, |v, cx| {
        if let Some(p) = &v.test_platform {
            p.set_checker(checker.clone());
        }
        v.watch_updates(bundle, checker, cx)
    });
    answered(cx, view);
}

/// The update thread verified and staged `staged`, an update of `bundle`.
fn offer_update(
    cx: &mut VisualTestContext,
    view: &Entity<WindowView>,
    bundle: std::path::PathBuf,
    staged: crate::update::Staged,
) {
    if view.read_with(cx, |v, _| v.updates.is_none()) {
        let (checker, _) = crate::update::Checker::channel();
        watch_updates(cx, view, bundle, checker);
    }
    view.update(cx, |v, _| {
        v.update_reported(crate::update::Report::Ready(staged))
    });
    answered(cx, view);
}

/// The babysit menu's items: name and whether it is disabled.
fn app_menu(cx: &mut VisualTestContext) -> Vec<(String, bool)> {
    cx.update(|_, cx| {
        let menus = cx.get_menus().expect("menus");
        menus
            .iter()
            .filter(|m| m.name == "Babysit")
            .flat_map(|m| &m.items)
            .filter_map(|i| match i {
                gpui_kit::OwnedMenuItem::Action { name, disabled, .. } => {
                    Some((name.to_string(), *disabled))
                }
                _ => None,
            })
            .collect()
    })
}

/// Whether the window handles `action` now (macOS enables a menu item
/// only then).
fn available(cx: &mut VisualTestContext, action: &dyn gpui_kit::Action) -> bool {
    cx.update(|window, cx| window.is_action_available(action, cx))
}

/// The update toast floats at the top center over the content; its
/// Restart to Update runs `apply_update` (shown failing in the toast), its
/// close button hides it for that version while the app menu's Restart to
/// Update item stays and retries, and a newer version shows it again. No
/// sidebar notice is drawn.
#[gpui_kit::test]
fn update_toast(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    let bounds = |cx: &mut VisualTestContext, id: &str| {
        cx.update(|window, _| find(window, &[], &id.to_owned().into()).map(|e| e.bounds()))
    };
    let click = |cx: &mut VisualTestContext, id: &str| {
        let b = bounds(cx, id).unwrap_or_else(|| panic!("{id} is drawn"));
        cx.simulate_click(b.center(), gpui_kit::Modifiers::none());
        redraw(cx, &view);
    };
    // The update's toast in the stack, and its children.
    let tb = |cx: &mut VisualTestContext, id: &str| {
        toast_element(cx, &view, "update", id).and_then(|e| bounds(cx, &e))
    };
    let tclick = |cx: &mut VisualTestContext, id: &str| {
        let e = toast_element(cx, &view, "update", id).expect("the update toast");
        click(cx, &e)
    };
    redraw(cx, &view);
    assert!(tb(cx, "toast").is_none(), "no toast without an update");
    // Dismissing with nothing offered only says so.
    action(cx, &view, json!("dismiss_update"), None);
    // `$.actions` refuses it, so the window does not send it: no notice.
    assert_eq!(data(cx, &view)["deck"]["notices"], json!([]));

    let dir = std::env::temp_dir().join(format!("babysit-app-window-toast-{}", std::process::id()));
    let offer = |cx: &mut VisualTestContext, patch: u64| {
        let staged = crate::update::Staged {
            version: crate::update::Version {
                major: 0,
                minor: 1,
                patch,
            },
            app: dir.join("missing/babysit.app"),
        };
        let bundle = dir.join("missing/bundle/babysit.app");
        offer_update(cx, &view, bundle, staged);
        redraw(cx, &view);
    };
    offer(cx, 99);
    let toast = tb(cx, "toast").expect("the toast is drawn");
    let window = cx.update(|window, _| window.bounds());
    // Under the title bar, centered in the window.
    assert!(
        f32::from(toast.top()) >= crate::style::TITLEBAR_HEIGHT,
        "{toast:?}"
    );
    let center = f32::from(toast.center().x);
    let middle = f32::from(window.size.width) / 2.;
    assert!((center - middle).abs() < 1., "{center} vs {middle}");
    for id in ["toast-restart", "toast-dismiss"] {
        let b = tb(cx, id).unwrap_or_else(|| panic!("{id} is drawn"));
        assert!(toast.contains(&b.center()), "{id} inside the toast");
    }
    // No notice in the sidebar; the app menu offers it.
    assert!(bounds(cx, "sidebar-update").is_none());
    assert!(
        app_menu(cx).contains(&("Restart to Update (0.1.99)…".into(), false)),
        "{:?}",
        app_menu(cx)
    );
    assert!(available(cx, &super::keys::RestartToUpdate));

    // Restart to Update runs apply_update: the install fails (nothing is
    // staged) and the toast says so, still offering it.
    tclick(cx, "toast-restart");
    settle(cx, &view, "the failed install", |v, _| {
        v.data()["app"]["update"]["failed"] == true
    });
    redraw(cx, &view);
    let failed = tb(cx, "toast").expect("the toast stays");
    // A second line: the error under the title.
    assert!(failed.size.height > toast.size.height, "{failed:?}");
    assert!(tb(cx, "toast-restart").is_some(), "retrying is offered");

    // The close button hides the toast; the update stays offered in the
    // app menu, whose item retries (failing again, shown in the toast).
    tclick(cx, "toast-dismiss");
    assert_eq!(data(cx, &view)["app"]["update"]["toast"], false);
    assert!(tb(cx, "toast").is_none(), "dismissed");
    assert_eq!(data(cx, &view)["app"]["update"]["version"], "0.1.99");
    assert!(app_menu(cx).contains(&("Restart to Update (0.1.99)…".into(), false)));
    assert!(available(cx, &super::keys::RestartToUpdate));
    // The menu item runs apply_update: it fails again, and the toast
    // shows the error again.
    cx.dispatch_action(super::keys::RestartToUpdate);
    settle(cx, &view, "the failed retry", |v, _| {
        v.data()["app"]["update"]["failed"] == true && v.data()["app"]["update"]["toast"] == true
    });
    redraw(cx, &view);
    assert!(tb(cx, "toast").is_some(), "the error shows");
    // While installing: Installing Update…, disabled, not handled.
    // (As the engine's data and header say while it installs.)
    let stage = |cx: &mut VisualTestContext, stage| {
        view.update(cx, |v, cx| {
            let update = babysit_app_core::ui::data::UpdateData::new("0.1.99", stage, true);
            v.data_mut()["app"]["update"] = serde_json::to_value(&update).unwrap();
            v.header.app.update = Some(update);
            v.update_changed(cx);
        })
    };
    stage(cx, babysit_app_core::ui::data::UpdateStage::Installing);
    redraw(cx, &view);
    let menu = app_menu(cx);
    assert!(
        menu.contains(&("Installing Update…".into(), true)),
        "{menu:?}"
    );
    assert!(!menu.iter().any(|(n, _)| n.starts_with("Restart to Update")));
    assert!(!available(cx, &super::keys::RestartToUpdate));
    stage(cx, babysit_app_core::ui::data::UpdateStage::Ready);
    tclick(cx, "toast-dismiss");
    // The same version offered again stays dismissed; a newer one shows.
    offer(cx, 99);
    assert!(tb(cx, "toast").is_none(), "still dismissed");
    offer(cx, 100);
    assert!(tb(cx, "toast").is_some(), "a newer version shows");
    assert_eq!(data(cx, &view)["app"]["update"]["toast"], true);
}

/// babysit > Check for Updates… is always there: disabled without an
/// update checker (not a release app bundle), else it asks for a check at
/// once, is disabled while it runs, and its result shows in a toast (up to
/// date, an error) or as the offered update.
#[gpui_kit::test]
fn check_for_updates(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    // Whether the toast with `key` is drawn.
    let drawn = |cx: &mut VisualTestContext, key: &str| {
        redraw(cx, &view);
        let Some(id) = toast_element(cx, &view, key, "toast") else {
            return false;
        };
        cx.update(|window, _| find(window, &[], &id.into()).is_some())
    };
    let toast = |cx: &mut VisualTestContext, key: &str| {
        data(cx, &view)["view"]["toasts"]
            .as_array()
            .and_then(|a| a.iter().find(|t| t["key"] == key).cloned())
            .unwrap_or(Value::Null)
    };
    let check_item = |cx: &mut VisualTestContext| {
        app_menu(cx)
            .into_iter()
            .find(|(n, _)| n == "Check for Updates…")
            .map(|(_, disabled)| disabled)
    };
    // Not a release bundle: there, disabled, and nothing happens.
    view.update(cx, |v, cx| v.update_changed(cx));
    assert_eq!(check_item(cx), Some(true));
    assert!(!available(cx, &super::keys::CheckForUpdates));
    assert_eq!(data(cx, &view)["app"]["update_check"], Value::Null);

    let (checker, requests) = crate::update::Checker::channel();
    let bundle = std::env::temp_dir().join("babysit-app-window-check-bundle/babysit.app");
    watch_updates(cx, &view, bundle, checker);
    redraw(cx, &view);
    assert_eq!(check_item(cx), Some(false));
    assert!(available(cx, &super::keys::CheckForUpdates));
    cx.dispatch_action(super::keys::CheckForUpdates);
    answered(cx, &view);
    assert_eq!(requests.try_recv(), Ok(crate::update::Request::CheckNow));
    assert_eq!(data(cx, &view)["app"]["update_check"]["checking"], true);
    // A toast at once, with a spinner.
    assert!(drawn(cx, "update-check"), "a toast while checking");
    let t = toast(cx, "update-check");
    assert_eq!(t["title"], "Checking for Updates…");
    assert_eq!(t["progress"], true);
    assert_eq!(t["has_bar"], false);
    assert_eq!(check_item(cx), Some(true));
    assert!(!available(cx, &super::keys::CheckForUpdates));

    let dir = std::env::temp_dir().join(format!("babysit-app-window-check-{}", std::process::id()));
    let report = |cx: &mut VisualTestContext, r: crate::update::Report| {
        view.update(cx, |v, _| v.update_reported(r));
        answered(cx, &view);
        redraw(cx, &view);
    };
    // The download's progress, then verifying: the same toast.
    report(
        cx,
        crate::update::Report::Progress(crate::update::Progress::Downloading {
            version: "0.1.51".into(),
            received: 512,
            total: 1024,
        }),
    );
    let t = toast(cx, "update-check");
    assert_eq!(t["title"], "Downloading Babysit 0.1.51…");
    assert_eq!(
        (t["has_bar"].clone(), t["fraction"].clone()),
        (json!(true), json!(0.5))
    );
    assert_eq!(t["percent_text"], "50%");
    assert!(drawn(cx, "update-check"));
    report(
        cx,
        crate::update::Report::Progress(crate::update::Progress::Downloading {
            version: "0.1.51".into(),
            received: 512,
            total: 0,
        }),
    );
    let t = toast(cx, "update-check");
    assert_eq!(
        (t["fraction"].clone(), t["percent_text"].clone()),
        (Value::Null, json!(""))
    );
    report(
        cx,
        crate::update::Report::Progress(crate::update::Progress::Verifying {
            version: "0.1.51".into(),
        }),
    );
    assert_eq!(
        toast(cx, "update-check")["title"],
        "Verifying Babysit 0.1.51…"
    );
    assert_eq!(check_item(cx), Some(true), "still running");
    // Up to date: a toast says so; its ✕ closes it.
    report(
        cx,
        crate::update::Report::UpToDate {
            version: "0.1.50".into(),
        },
    );
    let c = data(cx, &view)["app"]["update_check"].clone();
    assert_eq!(c["up_to_date"], true, "{c}");
    assert_eq!(c["version"], "0.1.50");
    assert!(drawn(cx, "update-check"));
    assert_eq!(check_item(cx), Some(false));
    action(cx, &view, json!("dismiss_update"), None);
    assert_eq!(data(cx, &view)["app"]["update_check"], Value::Null);
    assert!(!drawn(cx, "update-check"));

    // An error: shown in the toast.
    cx.dispatch_action(super::keys::CheckForUpdates);
    answered(cx, &view);
    report(cx, crate::update::Report::Failed("offline".into()));
    assert!(drawn(cx, "update-check"));
    assert_eq!(data(cx, &view)["app"]["update_check"]["error"], "offline");

    // An update: offered as usual (toast and menu item), the check's
    // toast gone.
    cx.dispatch_action(super::keys::CheckForUpdates);
    answered(cx, &view);
    let staged = crate::update::Staged {
        version: crate::update::Version::parse("0.1.51").unwrap(),
        app: dir.join("missing/babysit.app"),
    };
    report(cx, crate::update::Report::Ready(staged));
    assert_eq!(data(cx, &view)["app"]["update_check"], Value::Null);
    assert_eq!(data(cx, &view)["app"]["update"]["toast"], true);
    assert!(drawn(cx, "update"));
    assert!(app_menu(cx).contains(&("Restart to Update (0.1.51)…".into(), false)));
    // Its toast closed, checking again with nothing newer shows the
    // offered update again rather than "up to date".
    action(cx, &view, json!("dismiss_update"), None);
    assert!(!drawn(cx, "update"));
    cx.dispatch_action(super::keys::CheckForUpdates);
    answered(cx, &view);
    report(
        cx,
        crate::update::Report::UpToDate {
            version: "0.1.50".into(),
        },
    );
    assert_eq!(data(cx, &view)["app"]["update_check"], Value::Null);
    assert!(drawn(cx, "update"));
    assert_eq!(requests.try_iter().count(), 3);
}

#[gpui_kit::test]
fn rename_sheet(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    settle(cx, &view, "the list", |v, _| {
        v.data()["sessions"]
            .as_array()
            .is_some_and(|a| a.iter().any(|r| r["id"] == "s1"))
    });
    let row = |cx: &mut VisualTestContext| {
        data(cx, &view)["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "s1")
            .cloned()
            .unwrap()
    };

    // Opened for a row; Cancel closes it without renaming.
    let r = row(cx);
    action(cx, &view, json!("begin_rename"), Some(r));
    assert_eq!(ui_sheet(cx, &view, "rename")["id"], "s1");
    assert_eq!(ui_sheet(cx, &view, "rename")["label"], "s1");
    assert_eq!(ui_sheet(cx, &view, "rename")["title"], Value::Null);
    action(cx, &view, json!("cancel_rename"), None);
    assert_eq!(ui_sheet(cx, &view, "rename"), Value::Null);
    assert!(fake.log(|l| l.titles.is_empty()));

    // Renaming closes the sheet, sets the title, and the row shows it.
    let r = row(cx);
    action(cx, &view, json!("begin_rename"), Some(r));
    action(
        cx,
        &view,
        json!({"name": "rename_session", "host": "local", "session": "s1", "value": "  Fix the build  "}),
        None,
    );
    assert_eq!(ui_sheet(cx, &view, "rename"), Value::Null);
    settle(cx, &view, "the new label", |v, _| {
        v.data()["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == "s1" && r["label"] == "Fix the build")
    });
    assert_eq!(
        fake.log(|l| l.titles.clone()),
        [(SessionRef::new("local", "s1"), Some("Fix the build".into()))]
    );
    // The sheet starts from the current title.
    let r = row(cx);
    action(cx, &view, json!("begin_rename"), Some(r));
    assert_eq!(ui_sheet(cx, &view, "rename")["title"], "Fix the build");

    // An empty title removes it: the row shows the id again.
    action(
        cx,
        &view,
        json!({"name": "rename_session", "host": "local", "session": "s1", "value": " "}),
        None,
    );
    settle(cx, &view, "the id label", |v, _| {
        v.data()["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == "s1" && r["label"] == "s1")
    });
    assert_eq!(
        fake.log(|l| l.titles.last().cloned()),
        Some((SessionRef::new("local", "s1"), None))
    );
}

/// A host's Rename sheet (the host header's Rename…): it starts from the
/// host's label, a label (set on the host) replaces its own name in its header
/// (which shows its own name beside it), and an empty one clears it.
#[gpui_kit::test]
fn rename_host_sheet(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    let host_row = |d: &Value| {
        d["sessions"]
            .as_array()
            .and_then(|a| {
                a.iter()
                    .find(|r| r["kind"] == "host" && r["host"] == "local")
                    .cloned()
            })
            .unwrap_or(Value::Null)
    };
    settle(cx, &view, "the host row", |v, _| {
        !host_row(v.data()).is_null()
    });

    // Opened for a host row; Cancel closes it without renaming.
    let row = host_row(&data(cx, &view));
    action(cx, &view, json!("begin_rename_host"), Some(row.clone()));
    assert_eq!(
        ui_sheet(cx, &view, "rename_host"),
        json!({"kind": "begin_rename_host", "host": "local", "name": "This Mac", "label": "This Mac", "custom_label": null})
    );
    assert_eq!(ui_sheet(cx, &view, "rename"), Value::Null);
    action(cx, &view, json!("cancel_rename"), None);
    assert_eq!(ui_sheet(cx, &view, "rename_host"), Value::Null);

    // Renaming closes the sheet; the header shows the name, and its own
    // name beside it.
    action(cx, &view, json!("begin_rename_host"), Some(row.clone()));
    set_input(cx, &view, "rename-host-label", "Studio");
    action(
        cx,
        &view,
        json!({"name": "rename_host", "host": "local",
               "value": "Studio"}),
        None,
    );
    assert_eq!(ui_sheet(cx, &view, "rename_host"), Value::Null);
    settle(cx, &view, "the new name", |v, _| {
        host_row(v.data())["label"] == "Studio"
    });
    let d = data(cx, &view);
    assert_eq!(host_row(&d)["name"], "This Mac");
    assert_eq!(d["host_items"][0]["label"], "Studio");

    // The sheet starts from the name given.
    let row = host_row(&data(cx, &view));
    action(cx, &view, json!("begin_rename_host"), Some(row));
    assert_eq!(ui_sheet(cx, &view, "rename_host")["custom_label"], "Studio");
    assert_eq!(input_text(cx, &view, "rename-host-label"), "Studio");

    // An empty name gives the host its own name back.
    action(
        cx,
        &view,
        json!({"name": "rename_host", "host": "local", "value": " "}),
        None,
    );
    settle(cx, &view, "the host's own name", |v, _| {
        host_row(v.data())["label"] == "This Mac"
    });
    assert_eq!(host_row(&data(cx, &view))["custom_label"], Value::Null);
}

/// The rows of the session list.
fn list_rows(v: &WindowView) -> Vec<Value> {
    v.data()["sessions"].as_array().cloned().unwrap_or_default()
}

/// The middle of what is drawn with `id`, once it is laid out.
fn center_of(
    cx: &mut VisualTestContext,
    view: &Entity<WindowView>,
    id: &str,
) -> gpui_kit::Point<gpui_kit::Pixels> {
    for _ in 0..3 {
        redraw(cx, view);
    }
    let found = cx.update(|window, _| {
        gpui_kit::base::test_support::find(window, &[], &id.to_owned().into())
            .map(|e| e.bounds().center())
    });
    found.unwrap_or_else(|| {
        let problems = babysit_app_core::ui::script::current().problems();
        panic!("{id} is not drawn: {problems:?}")
    })
}

fn click_on(cx: &mut VisualTestContext, view: &Entity<WindowView>, id: &str) {
    let at = center_of(cx, view, id);
    cx.simulate_click(at, Modifiers::default());
    redraw(cx, view);
    answered(cx, view);
}

/// Drags what is drawn with the id `from` onto `to`.
fn drag_onto(cx: &mut VisualTestContext, view: &Entity<WindowView>, from: &str, to: &str) {
    use gpui_kit::{MouseDownEvent, MouseMoveEvent, MouseUpEvent};
    let (a, b) = (center_of(cx, view, from), center_of(cx, view, to));
    cx.simulate_event(MouseDownEvent {
        button: gpui_kit::MouseButton::Left,
        position: a,
        click_count: 1,
        ..Default::default()
    });
    for p in [a + point(px(0.), px(10.)), b] {
        cx.simulate_event(MouseMoveEvent {
            position: p,
            pressed_button: Some(gpui_kit::MouseButton::Left),
            ..Default::default()
        });
    }
    cx.simulate_event(MouseUpEvent {
        button: gpui_kit::MouseButton::Left,
        position: b,
        click_count: 1,
        ..Default::default()
    });
    redraw(cx, view);
    answered(cx, view);
}

/// Runs the entry `label` of the context menu of what is drawn with `on`.
fn choose(cx: &mut VisualTestContext, view: &Entity<WindowView>, on: &str, label: &str) {
    let at = center_of(cx, view, on);
    cx.simulate_event(gpui_kit::MouseDownEvent {
        button: gpui_kit::MouseButton::Right,
        position: at,
        click_count: 1,
        ..Default::default()
    });
    redraw(cx, view);
    let (entry, item) = view.read_with(cx, |v, _| {
        let m = v.context_menu.as_ref().expect("a menu");
        let of = |e: &&babysit_app_core::ui::MenuEntry| e.label.as_deref() == Some(label);
        let entry = m.entries.iter().find(of);
        let entry = entry.unwrap_or_else(|| panic!("{label} in {:?}", m.entries));
        (entry.clone(), m.item.clone())
    });
    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.close_context_menu(cx);
            v.run_action(&entry.action.unwrap(), None, item.as_deref(), window, cx)
        })
    });
    redraw(cx, view);
    answered(cx, view);
}

/// A new folder `name`, by the sidebar's button and the sheet.
fn new_folder(cx: &mut VisualTestContext, view: &Entity<WindowView>, name: &str) {
    click_on(cx, view, "sidebar-titlebar-folder");
    center_of(cx, view, "folder-save");
    set_input(cx, view, "folder-name", name);
    click_on(cx, view, "folder-save");
    settle(cx, view, "the folder", |v, _| {
        list_rows(v).iter().any(|r| r["label"] == name.trim())
    });
}

/// The row id of the folder `name`.
fn folder_row(cx: &mut VisualTestContext, view: &Entity<WindowView>, name: &str) -> String {
    view.read_with(cx, |v, _| {
        let all = list_rows(v);
        let r = all.iter().find(|r| r["label"] == name).expect("the folder");
        format!("sessions-{}-folder-row", r["key"].as_str().unwrap())
    })
}

fn labels(v: &WindowView) -> Vec<String> {
    let all = list_rows(v);
    let groups = all.iter().filter(|r| r["kind"] == "group");
    groups
        .map(|r| format!("{} {}", r["label"].as_str().unwrap(), r["count"]))
        .collect()
}

/// Folders are made, renamed, moved, closed and deleted in the sidebar, and
/// take sessions by drag and by menu.
#[gpui_kit::test]
fn folders_hold_sessions(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    let view = &view;
    cx.update(|_, cx| super::bind_keys(cx));
    settle(cx, view, "the rows", |v, _| {
        list_rows(v).iter().any(|r| r["id"] == "s1")
    });
    new_folder(cx, view, "Work");
    new_folder(cx, view, " Later ");
    let shown = view.read_with(cx, |v, _| format!("{:?}", v.layout));
    assert!(!shown.contains("folder-sheet"), "the sheet is closed");
    settle(cx, view, "two empty folders", |v, _| {
        labels(v) == ["Work 0", "Later 0"]
    });
    let (work, later) = (folder_row(cx, view, "Work"), folder_row(cx, view, "Later"));
    let (s1, s2) = (
        "sessions-local/s1-session-row",
        "sessions-local/s2-session-row",
    );

    // Onto the heading, and onto the text of an empty one.
    drag_onto(cx, view, s1, &later);
    settle(cx, view, "s1 in Later", |v, _| {
        labels(v) == ["Work 0", "Later 1"]
    });
    // A drag is not a click: the row was not opened.
    assert_ne!(data(cx, view)["session"]["id"], "s1");
    drag_onto(cx, view, s2, &work.replace("-row", "-empty"));
    settle(cx, view, "s2 in Work", |v, _| {
        labels(v) == ["Work 1", "Later 1"]
    });

    // A folder onto another takes its place, and is not closed by that.
    drag_onto(cx, view, &later, &work);
    settle(cx, view, "Later first", |v, _| {
        labels(v) == ["Later 1", "Work 1"]
    });
    assert_eq!(
        view.read_with(cx, |v, _| list_rows(v)[0]["collapsed"].clone()),
        false
    );
    choose(cx, view, &later, "Move Down");
    settle(cx, view, "Work first", |v, _| {
        labels(v) == ["Work 1", "Later 1"]
    });
    choose(cx, view, &later, "Move Up");
    settle(cx, view, "Later first", |v, _| {
        labels(v) == ["Later 1", "Work 1"]
    });

    // The keyboard goes as the list does.
    action(
        cx,
        view,
        json!({"name": "select_session", "value": "first"}),
        None,
    );
    cx.simulate_keystrokes("cmd-down");
    answered(cx, view);

    // A click closes it and opens it again.
    for closed in [true, false] {
        click_on(cx, view, &later);
        settle(cx, view, "closed or open", |v, _| {
            let r = list_rows(v);
            r[0]["collapsed"] == closed && r.iter().any(|r| r["id"] == "s1") != closed
        });
    }

    // A session of a folder onto a host heading: out of it.
    let host = view.read_with(cx, |v, _| {
        let all = list_rows(v);
        let r = all.iter().find(|r| r["kind"] == "host").unwrap();
        format!("sessions-{}-host-row", r["key"].as_str().unwrap())
    });
    drag_onto(cx, view, s1, &host);
    settle(cx, view, "s1 out", |v, _| {
        labels(v) == ["Later 0", "Work 1"]
    });
    // By the menu.
    choose(cx, view, s1, "Work");
    settle(cx, view, "s1 in Work", |v, _| {
        labels(v) == ["Later 0", "Work 2"]
    });
    choose(cx, view, s1, "None");
    settle(cx, view, "s1 out", |v, _| {
        labels(v) == ["Later 0", "Work 1"]
    });
    choose(cx, view, s1, "New Folder…");
    center_of(cx, view, "folder-save");
    set_input(cx, view, "folder-name", "Third");
    click_on(cx, view, "folder-save");
    settle(cx, view, "s1 in the new one", |v, _| {
        labels(v) == ["Later 0", "Work 1", "Third 1"]
    });

    choose(cx, view, &work, "Rename…");
    center_of(cx, view, "folder-save");
    assert_eq!(input_text(cx, view, "folder-name"), "Work");
    set_input(cx, view, "folder-name", "Renamed");
    click_on(cx, view, "folder-save");
    settle(cx, view, "renamed", |v, _| {
        labels(v) == ["Later 0", "Renamed 1", "Third 1"]
    });
    // Esc changes nothing.
    choose(cx, view, &work, "Rename…");
    center_of(cx, view, "folder-save");
    cx.simulate_keystrokes("escape");
    redraw(cx, view);
    let shown = view.read_with(cx, |v, _| format!("{:?}", v.layout));
    assert!(!shown.contains("folder-sheet"), "Esc");
    choose(cx, view, &work, "Delete Folder");
    settle(cx, view, "deleted", |v, _| {
        labels(v) == ["Later 0", "Third 1"] && list_rows(v).iter().any(|r| r["id"] == "s2")
    });
    assert_eq!(babysit_app_core::ui::script::current().problems(), []);
}

/// The sessions a member started come with it, under it, also closed.
#[gpui_kit::test]
fn a_folder_holds_what_its_sessions_started(cx: &mut TestAppContext) {
    let fake = Fake::new();
    for r in fake.rows.lock().unwrap().iter_mut() {
        if r.id == "s2" {
            let mut raw = r.raw.clone();
            raw["parent"] = "s1".into();
            raw["host"] = "local".into();
            *r = SessionInfo::from_value(raw).unwrap();
        }
    }
    let (view, cx) = open_window(cx, &fake, None);
    let view = &view;
    settle(cx, view, "the rows", |v, _| {
        list_rows(v).iter().any(|r| r["id"] == "s1")
    });
    new_folder(cx, view, "Work");
    let work = folder_row(cx, view, "Work");
    drag_onto(cx, view, "sessions-local/s1-session-row", &work);
    for group_by in ["host", "kind", "parent"] {
        action(
            cx,
            view,
            json!({"name": "set_group_by", "value": group_by}),
            None,
        );
        settle(cx, view, group_by, |v, _| {
            let r = list_rows(v);
            labels(v)[0] == "Work 2"
                && (&r[1]["id"], &r[1]["depth"]) == (&json!("s1"), &json!(0))
                && (&r[2]["id"], &r[2]["depth"]) == (&json!("s2"), &json!(1))
        });
    }
    // It is there with its parent: there is no folder to leave.
    let at = center_of(cx, view, "sessions-local/s2-session-row");
    cx.simulate_event(gpui_kit::MouseDownEvent {
        button: gpui_kit::MouseButton::Right,
        position: at,
        click_count: 1,
        ..Default::default()
    });
    redraw(cx, view);
    view.read_with(cx, |v, _| {
        let entries = &v.context_menu.as_ref().expect("a menu").entries;
        assert!(entries.iter().all(|e| e.label.as_deref() != Some("None")));
    });
    view.update(cx, |v, cx| v.close_context_menu(cx));
    click_on(cx, view, &work);
    settle(cx, view, "closed", |v, _| {
        let r = list_rows(v);
        r[0]["collapsed"] == true && !r.iter().any(|r| r["id"] == "s1" || r["id"] == "s2")
    });
    assert_eq!(babysit_app_core::ui::script::current().problems(), []);
}

/// ⌘. is the Stop Run button's `shortcut` in the built-in UI: it
/// aborts only while the button is shown (`$.actions.abort` while `$.current.streaming`), and the
/// abort names the open session (the engine refuses one for another
/// session). On a read-only session it sends nothing (no "abort not sent"
/// notice in the transcript).
#[gpui_kit::test]
fn abort_key_follows_can_abort(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    let abort = |cx: &mut VisualTestContext| {
        redraw(cx, &view);
        cx.simulate_keystrokes("cmd-.");
        cx.run_until_parked();
    };
    let refused = |cx: &mut VisualTestContext| {
        data(cx, &view)["current"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["text"].as_str().is_some_and(|t| t.contains("abort")))
    };
    // A read-only session (a running pi subagent): nothing to abort, and
    // nothing refused.
    let d = data(cx, &view);
    let sub = d["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["subagent"] == true)
        .cloned()
        .expect("a pi subagent row");
    action(cx, &view, json!("open_session"), Some(sub.clone()));
    settle(cx, &view, "the subagent", |v, _| {
        v.data()["session"]["id"] == sub["id"]
    });
    view.update(cx, |v, cx| {
        // Even with a (stale) run shown.
        std::rc::Rc::make_mut(&mut v.data)["current"]["streaming"] = json!(true);
        cx.notify();
    });
    abort(cx);
    assert!(!refused(cx), "{:#}", data(cx, &view)["current"]["items"]);
    // Back as the engine has it (it patches only what changes).
    view.update(cx, |v, cx| {
        std::rc::Rc::make_mut(&mut v.data)["current"]["streaming"] = json!(false);
        cx.notify();
    });

    live_s1(cx, &view, &fake);
    let aborts = || fake.log(|l| l.writes.iter().filter(|w| w["type"] == "abort").count());
    // No run: nothing to abort.
    abort(cx);
    // A stale `streaming` alone does not abort either.
    view.update(cx, |v, cx| {
        let d = std::rc::Rc::make_mut(&mut v.data);
        d["current"]["streaming"] = json!(true);
        // The engine refuses it: the key is off although its `when`
        // (`$.current.streaming`) holds.
        d["actions"]["abort"]["enabled"] = json!(false);
        cx.notify();
    });
    abort(cx);
    // Back as the engine has it (it patches only what changes).
    view.update(cx, |v, cx| {
        std::rc::Rc::make_mut(&mut v.data)["actions"]["abort"]["enabled"] = json!(true);
        cx.notify();
    });
    // A run: ⌘. aborts it.
    fake.output(&json!({"type": "agent_start"}));
    settle(cx, &view, "the run", |v, _| can_abort(v.data()));
    abort(cx);
    settle(cx, &view, "the abort", |_, _| aborts() >= 1);
    assert_eq!(aborts(), 1, "only the abort while it could abort");
    assert!(!refused(cx));
}

/// On a touch screen, which has no Esc or ⌘., the built-in UI's
/// composer has a Stop button while `$.actions.abort` and a run streams: beside Send
/// when the composer has text (a prompt steers the run), alone when it
/// has none. Tapping it aborts the run. The Mac has the keys and no such
/// button.
#[gpui_kit::test]
fn touch_stop_button_follows_can_abort(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    let drawn = |cx: &mut VisualTestContext, id: &str| {
        redraw(cx, &view);
        cx.update(|window, _| find(window, &[], &id.to_owned().into()).map(|e| e.bounds()))
    };
    let aborts = || fake.log(|l| l.writes.iter().filter(|w| w["type"] == "abort").count());
    live_s1(cx, &view, &fake);
    fake.output(&json!({"type": "agent_start"}));
    settle(cx, &view, "the run", |v, _| can_abort(v.data()));
    assert!(drawn(cx, "touch-stop").is_none(), "the Mac");

    view.update(cx, |v, _| {
        v.touch = true;
        v.compose();
    });
    let stop = drawn(cx, "touch-stop").expect("Stop while a run can be aborted");
    assert!(drawn(cx, "touch-send").is_none(), "no Send without text");
    set_input(cx, &view, "input", "steer");
    let send = drawn(cx, "touch-send").expect("Send with text");
    let stop_beside = drawn(cx, "touch-stop").expect("Stop beside Send");
    assert!(stop_beside.origin.x < send.origin.x, "Send stays last");
    set_input(cx, &view, "input", "");

    cx.simulate_click(stop.center(), gpui_kit::Modifiers::none());
    settle(cx, &view, "the abort", |_, _| aborts() >= 1);
    assert_eq!(aborts(), 1);

    fake.output(&json!({"type": "agent_settled"}));
    settle(cx, &view, "settled", |v, _| !can_abort(v.data()));
    assert!(drawn(cx, "touch-stop").is_none(), "no run: no Stop");
}

/// Esc in the composer (when there is nothing to dismiss; the composer's
/// `keys`), ⌘. (`shortcuts`) and the `abort` action
/// interrupt the run as pi does: `clear_queue`, then
/// `abort`, and the queued texts go back to the composer before its text,
/// the cursor at the end. ⌥↑ takes them back without aborting.
#[gpui_kit::test]
fn interrupt_puts_the_queue_back_in_the_composer(cx: &mut TestAppContext) {
    use gpui_kit::component::input::Position;
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    live_s1(cx, &view, &fake);
    redraw(cx, &view);
    let count = |ty: &str| fake.log(|l| l.writes.iter().filter(|w| w["type"] == ty).count());
    // pi answers the last clear_queue.
    let answer = |steering: Value, follow_up: Value| {
        let id = fake.log(|l| {
            l.writes
                .iter()
                .rev()
                .find(|w| w["type"] == "clear_queue")
                .map(|w| w["id"].clone())
                .unwrap()
        });
        fake.output(
            &json!({"type": "response", "command": "clear_queue", "id": id,
            "success": true, "data": {"steering": steering, "followUp": follow_up}}),
        );
    };

    // No run: Esc interrupts nothing.
    assert!(focused(cx, &view, "input"));
    cx.simulate_keystrokes("escape");
    redraw(cx, &view);
    assert_eq!(count("clear_queue") + count("abort"), 0);

    fake.output(&json!({"type": "agent_start"}));
    settle(cx, &view, "the run", |v, _| can_abort(v.data()));
    // A sheet is open: Esc closes it and interrupts nothing.
    action(cx, &view, json!("begin_rename"), None);
    redraw(cx, &view);
    assert_ne!(ui_sheet(cx, &view, "rename"), Value::Null);
    cx.simulate_keystrokes("escape");
    redraw(cx, &view);
    assert_eq!(ui_sheet(cx, &view, "rename"), Value::Null);
    assert_eq!(count("clear_queue") + count("abort"), 0);
    // The Filter has focus: Esc there does not interrupt either.
    cx.simulate_keystrokes("cmd-f");
    redraw(cx, &view);
    cx.simulate_keystrokes("escape");
    redraw(cx, &view);
    assert_eq!(count("clear_queue") + count("abort"), 0);

    // Esc in the composer: clear_queue, then abort; the texts come back
    // before the draft.
    let input = view.read_with(cx, |v, _| v.inputs["input"].clone());
    cx.update(|window, cx| input.update(cx, |s, cx| s.focus(window, cx)));
    set_input(cx, &view, "input", "draft");
    cx.simulate_keystrokes("escape");
    settle(cx, &view, "the interrupt", |_, _| {
        count("clear_queue") == 1 && count("abort") == 1
    });
    let order: Vec<Value> = fake.log(|l| {
        l.writes
            .iter()
            .map(|w| w["type"].clone())
            .filter(|t| t == "clear_queue" || t == "abort")
            .collect()
    });
    assert_eq!(order, [json!("clear_queue"), json!("abort")]);
    answer(json!(["one"]), json!(["two\nlines"]));
    settle(cx, &view, "the restored texts", |v, cx| {
        v.inputs["input"].read(cx).value() == "one\n\ntwo\nlines\n\ndraft"
    });
    view.read_with(cx, |v, cx| {
        assert_eq!(
            v.inputs["input"].read(cx).cursor_position(),
            Position::new(5, 5)
        )
    });

    // ⌥↑: clear_queue only.
    set_input(cx, &view, "input", "");
    cx.simulate_keystrokes("alt-up");
    settle(cx, &view, "the dequeue", |_, _| count("clear_queue") == 2);
    answer(json!(["three"]), json!([]));
    settle(cx, &view, "the dequeued text", |v, cx| {
        v.inputs["input"].read(cx).value() == "three"
    });
    assert_eq!(count("abort"), 1);
    // Nothing queued: said so, the text stays.
    cx.simulate_keystrokes("alt-up");
    settle(cx, &view, "the second dequeue", |_, _| {
        count("clear_queue") == 3
    });
    answer(json!([]), json!([]));
    settle(cx, &view, "the notice", |v, _| {
        v.newest_local_toast().map(|n| n.title).as_deref() == Some("No queued messages to restore")
    });
    assert_eq!(input_text(cx, &view, "input"), "three");

    // The `abort` action and ⌘. do the same as Esc.
    action_sent(cx, &view, json!("abort"));
    settle(cx, &view, "the action's interrupt", |_, _| {
        count("clear_queue") == 4 && count("abort") == 2
    });
    answer(json!(["four"]), json!([]));
    settle(cx, &view, "the action's texts", |v, cx| {
        v.inputs["input"].read(cx).value() == "four\n\nthree"
    });
    cx.simulate_keystrokes("cmd-.");
    settle(cx, &view, "⌘.'s interrupt", |_, _| {
        count("clear_queue") == 5 && count("abort") == 3
    });
    answer(json!([]), json!(["five"]));
    settle(cx, &view, "⌘.'s texts", |v, cx| {
        v.inputs["input"].read(cx).value() == "five\n\nfour\n\nthree"
    });
}

/// A patch that does not apply makes the window subscribe again: the next
/// snapshot replaces its copy of the data model.
#[gpui_kit::test]
fn a_bad_patch_resubscribes(cx: &mut TestAppContext) {
    use babysit_app_core::engine::{Event, Op};
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    let sessions = data(cx, &view)["sessions"].clone();
    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            // The window's copy diverged from the engine's.
            std::rc::Rc::make_mut(&mut v.data)
                .as_object_mut()
                .unwrap()
                .remove("sessions");
            let rev = v.rev + 1;
            let ops = vec![Op::Splice {
                path: "/sessions".into(),
                start: 0,
                delete: 1,
                insert: vec![],
            }];
            let header = v.header.clone();
            v.apply_events(
                vec![Event::Patch {
                    rev,
                    ops,
                    header,
                    actors: Vec::new(),
                }],
                window,
                cx,
            );
        })
    });
    settle(cx, &view, "a fresh snapshot", |v, _| {
        v.data()["sessions"] == sessions
    });
}

/// When the engine's event stream ends, the notice says the engine stopped.
#[gpui_kit::test]
fn an_ended_event_stream_is_shown(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            let (tx, rx) = mpsc::unbounded();
            drop(tx);
            v.follow_events(rx.into(), window, cx);
        })
    });
    settle(cx, &view, "the notice", |v, _| {
        view_notice(v.data())["text"]
            .as_str()
            .is_some_and(|t| t.contains("engine stopped"))
    });
}

/// A deck session the app controls has its composer while it runs (also
/// while not connected) and a note instead once it ended (here its row says
/// it died): ⌘., Esc and ⌥↑ then write nothing.
#[gpui_kit::test]
fn an_ended_deck_session_has_no_composer(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    let shown = |cx: &mut VisualTestContext, id: &str| {
        view.read_with(cx, |v, _| {
            let mut out = Vec::new();
            super::layout::shown_nodes(&v.layout, &mut out);
            out.iter().any(|n| n.id == id)
        })
    };
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "s1"}),
        None,
    );
    settle(cx, &view, "connecting", |v, _| {
        v.data()["session"]["status"] == "connecting"
    });
    redraw(cx, &view);
    assert!(shown(cx, "input") && shown(cx, "header-link-waiting"));
    assert!(!shown(cx, "session-ended"));
    live_s1(cx, &view, &fake);
    fake.output(&json!({"type": "agent_start"}));
    settle(cx, &view, "the run", |v, _| can_abort(v.data()));
    redraw(cx, &view);
    assert!(shown(cx, "input"));
    assert!(!shown(cx, "read-only-note"));

    // s1 dies during the run.
    {
        let mut rows = fake.rows.lock().unwrap();
        let row = rows.iter_mut().find(|r| r.id == "s1").unwrap();
        let mut raw = row.raw.clone();
        raw["status"] = json!("dead");
        *row = SessionInfo::from_value(raw).unwrap();
    }
    fake.changed("local");
    settle(cx, &view, "s1 exited", |v, _| {
        v.data()["session"]["status"] == "exited"
    });
    redraw(cx, &view);
    let d = data(cx, &view);
    assert_eq!(d["session"]["writable"], false);
    assert!(!can_abort(&d));
    assert!(!shown(cx, "input"));
    assert!(shown(cx, "session-ended") && !shown(cx, "pi-read-only"));
    let writes = fake.log(|l| l.writes.len());
    for key in ["cmd-.", "escape", "alt-up"] {
        cx.simulate_keystrokes(key);
        cx.run_until_parked();
    }
    assert_eq!(fake.log(|l| l.writes.len()), writes);
}

/// Opens `s1` and makes it live: its composer is enabled.
fn live_s1(cx: &mut VisualTestContext, view: &Entity<WindowView>, fake: &Fake) {
    action(
        cx,
        view,
        json!({"name": "open_session", "host": "local", "session": "s1"}),
        None,
    );
    settle(cx, view, "connecting", |_, _| {
        fake.log(|l| l.writes.iter().any(|w| w["type"] == "get_state"))
    });
    fake.sync();
    settle(cx, view, "live", |v, _| {
        v.data()["session"]["connected"] == true
    });
}

/// Whether textarea `id` has keyboard focus.
fn focused(cx: &mut VisualTestContext, view: &Entity<WindowView>, id: &str) -> bool {
    let state = view.read_with(cx, |v, _| v.inputs[id].clone());
    use gpui_kit::Focusable as _;
    cx.update(|window, cx| state.read(cx).focus_handle(cx).is_focused(window))
}

/// Draws a frame (the view keeps the composer's focus as it renders).
fn redraw(cx: &mut VisualTestContext, view: &Entity<WindowView>) {
    view.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
}

#[gpui_kit::test]
fn the_composer_keeps_focus(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    live_s1(cx, &view, &fake);
    redraw(cx, &view);
    assert!(focused(cx, &view, "input"), "after opening a session");

    // Focus on the window itself (a click outside text fields, a closed
    // sheet): the composer takes it back, and typed keys reach it.
    cx.update(|window, cx| view.update(cx, |v, cx| window.focus(&v.focus_handle, cx)));
    cx.simulate_keystrokes("h i");
    redraw(cx, &view);
    assert!(focused(cx, &view, "input"));
    assert_eq!(input_text(cx, &view, "input"), "hi");

    // The Filter keeps focus while the user is in it.
    cx.simulate_keystrokes("cmd-f");
    redraw(cx, &view);
    assert!(focused(cx, &view, "filter-query"));
    assert!(!focused(cx, &view, "input"));

    // A sheet's field has focus while the sheet is open; Esc closes it and
    // the composer has focus again.
    action(cx, &view, json!("begin_rename"), None);
    redraw(cx, &view);
    assert!(focused(cx, &view, "rename-title"));
    cx.simulate_keystrokes("escape");
    redraw(cx, &view);
    assert_eq!(ui_sheet(cx, &view, "rename"), Value::Null);
    assert!(focused(cx, &view, "input"));
    // Cancel (a button or a click outside the sheet) does the same.
    action(cx, &view, json!("begin_rename"), None);
    redraw(cx, &view);
    assert!(focused(cx, &view, "rename-title"));
    action(cx, &view, json!("cancel_rename"), None);
    redraw(cx, &view);
    assert!(focused(cx, &view, "input"));
}

#[gpui_kit::test]
fn readline_keys_in_the_composer(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    live_s1(cx, &view, &fake);
    redraw(cx, &view);
    cx.simulate_input("ls -la /tmp");
    // ⌃W cuts the word before the cursor; ⌃Y puts it back.
    cx.simulate_keystrokes("ctrl-w");
    assert_eq!(input_text(cx, &view, "input"), "ls -la ");
    cx.simulate_keystrokes("ctrl-y");
    assert_eq!(input_text(cx, &view, "input"), "ls -la /tmp");
    // ⌥F, ⌃K: cut to the end of the line from after the first word.
    cx.simulate_keystrokes("home alt-f ctrl-k");
    assert_eq!(input_text(cx, &view, "input"), "ls");
    // ⌃Y: the cut text at the end again.
    cx.simulate_keystrokes("end ctrl-y");
    assert_eq!(input_text(cx, &view, "input"), "ls -la /tmp");
    // ⌃D: delete forward.
    cx.simulate_keystrokes("left left ctrl-d backspace right");
    assert_eq!(input_text(cx, &view, "input"), "ls -la /p");
    // ⌃U: cut to the start of the line.
    cx.simulate_keystrokes("ctrl-u");
    assert_eq!(input_text(cx, &view, "input"), "");
    cx.simulate_keystrokes("ctrl-y");
    assert_eq!(input_text(cx, &view, "input"), "ls -la /p");
    // ⌥B moves back a word.
    cx.simulate_keystrokes("alt-b alt-b");
    cx.simulate_input("X");
    let t = input_text(cx, &view, "input");
    assert_ne!(t, "ls -la /pX");
    assert_eq!(t.replace('X', ""), "ls -la /p");
    // GPUI Kit's own readline keys (macOS only): ⌃E, ⌃B, ⌃H, ⌃A, ⌃F.
    #[cfg(target_os = "macos")]
    {
        set_input(cx, &view, "input", "one two");
        cx.simulate_keystrokes("ctrl-e ctrl-b ctrl-h");
        assert_eq!(input_text(cx, &view, "input"), "one to");
        cx.simulate_keystrokes("ctrl-a ctrl-f ctrl-k");
        assert_eq!(input_text(cx, &view, "input"), "o");
    }
    // ⇧Return and ⌥Return insert line breaks; Return sends.
    set_input(cx, &view, "input", "p");
    cx.simulate_keystrokes("end shift-enter");
    cx.simulate_input("two");
    cx.simulate_keystrokes("alt-enter");
    cx.simulate_input("three");
    assert_eq!(input_text(cx, &view, "input"), "p\ntwo\nthree");
    cx.simulate_keystrokes("enter");
    settle(cx, &view, "the cleared composer", |v, cx| {
        v.inputs["input"].read(cx).value().is_empty()
    });
    // Written by the outbox once it took it.
    settle(cx, &view, "the prompt", |_, _| {
        fake.log(|l| l.writes.iter().any(|w| w["type"] == "prompt"))
    });
    let prompts: Vec<Value> = fake.log(|l| {
        l.writes
            .iter()
            .filter(|w| w["type"] == "prompt")
            .cloned()
            .collect()
    });
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0]["message"], "p\ntwo\nthree");
    assert!(focused(cx, &view, "input"), "after sending");
}

#[test]
fn kill_ranges() {
    use super::editing::{Kill, kill_range};
    let t = "one two  \nthree";
    assert_eq!(kill_range(t, 4, Kill::ToLineEnd), 4..9);
    // At the end of a line: the line break.
    assert_eq!(kill_range(t, 9, Kill::ToLineEnd), 9..10);
    assert_eq!(kill_range(t, t.len(), Kill::ToLineEnd), t.len()..t.len());
    assert_eq!(kill_range(t, 13, Kill::ToLineStart), 10..13);
    assert_eq!(kill_range(t, 10, Kill::ToLineStart), 9..10);
    assert_eq!(kill_range(t, 0, Kill::ToLineStart), 0..0);
    // The word before the cursor and the spaces after it.
    assert_eq!(kill_range(t, 9, Kill::WordBackward), 4..9);
    assert_eq!(kill_range(t, 3, Kill::WordBackward), 0..3);
    assert_eq!(kill_range("日本 語", 10, Kill::WordBackward), 7..10);
}

#[test]
fn dropped_paths_are_shell_words() {
    use super::editing::paths_text;
    use std::path::PathBuf;
    let paths = [
        PathBuf::from("/tmp/a.png"),
        PathBuf::from("/Users/me/My Shots/b c.png"),
        PathBuf::from("/tmp/it's.txt"),
        PathBuf::from("/tmp/日本語.md"),
    ];
    assert_eq!(
        paths_text(&paths),
        r"/tmp/a.png '/Users/me/My Shots/b c.png' '/tmp/it'\''s.txt' /tmp/日本語.md"
    );
}

#[gpui_kit::test]
fn dropped_files_go_into_the_composer(cx: &mut TestAppContext) {
    use gpui_kit::{ExternalPaths, FileDropEvent, point, px};
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    redraw(cx, &view);
    set_input(cx, &view, "input", "look at");
    // Dropped onto the transcript (the `main` column), not the sidebar.
    let paths = ExternalPaths(
        [
            std::path::PathBuf::from("/tmp/shot 1.png"),
            std::path::PathBuf::from("/tmp/b.txt"),
        ]
        .into_iter()
        .collect(),
    );
    let at = point(px(700.), px(200.));
    cx.simulate_event(FileDropEvent::Entered {
        position: at,
        paths,
    });
    cx.simulate_event(FileDropEvent::Pending { position: at });
    cx.simulate_event(FileDropEvent::Submit { position: at });
    cx.run_until_parked();
    // At the cursor: `set_value` left it at the start.
    let text = input_text(cx, &view, "input");
    assert_eq!(text, "'/tmp/shot 1.png' /tmp/b.txt look at");
    assert!(focused(cx, &view, "input"));
    // Dropped onto the sidebar: nothing.
    let paths = ExternalPaths([std::path::PathBuf::from("/tmp/c")].into_iter().collect());
    let at = point(px(100.), px(200.));
    cx.simulate_event(FileDropEvent::Entered {
        position: at,
        paths,
    });
    cx.simulate_event(FileDropEvent::Submit { position: at });
    cx.run_until_parked();
    assert_eq!(input_text(cx, &view, "input"), text);
    // Local paths of a local session: nothing is uploaded.
    assert!(fake.log(|l| l.uploads.is_empty()));
}

/// Drops `paths` onto the transcript (the `main` column).
fn drop_files(cx: &mut VisualTestContext, paths: &[std::path::PathBuf]) {
    use gpui_kit::{ExternalPaths, FileDropEvent};
    let at = point(px(700.), px(200.));
    cx.simulate_event(FileDropEvent::Entered {
        position: at,
        paths: ExternalPaths(paths.iter().cloned().collect()),
    });
    cx.simulate_event(FileDropEvent::Pending { position: at });
    cx.simulate_event(FileDropEvent::Submit { position: at });
    cx.run_until_parked();
}

/// The newest window notice's toast in `d` (`$.view.toasts`), as
/// `{level, error, text}`; null without one.
fn view_notice(d: &Value) -> Value {
    d["view"]["toasts"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|t| t["key"].as_str().is_some_and(|k| k.starts_with("window-")))
        .map(|t| json!({"level": t["level"], "error": t["error"], "text": t["title"]}))
        .unwrap_or(Value::Null)
}

/// The element id of child `id` of the toast with `key` in `$.view.toasts`
/// (its element), if it shows.
fn toast_element(
    cx: &mut VisualTestContext,
    view: &Entity<WindowView>,
    key: &str,
    id: &str,
) -> Option<String> {
    let d = data(cx, view);
    let i = d["view"]["toasts"]
        .as_array()?
        .iter()
        .position(|t| t["key"] == key)?;
    Some(format!("toast-each-{i}-{id}"))
}

fn notice(cx: &mut VisualTestContext, view: &Entity<WindowView>) -> Option<(bool, String)> {
    view.read_with(cx, |v, _| {
        v.newest_local_toast().map(|n| (n.error, n.title))
    })
}

#[gpui_kit::test]
fn files_dropped_for_another_host_are_uploaded_there(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!(
        "babysit-app-drop-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
    ));
    std::fs::create_dir_all(dir.join("folder")).unwrap();
    std::fs::write(dir.join("shot 1.png"), [0u8, 1, 2, 255]).unwrap();
    std::fs::write(dir.join("b.txt"), b"bee").unwrap();
    std::fs::write(dir.join("old.txt"), b"old").unwrap();

    let fake = Fake::new();
    fake.rows.lock().unwrap().push(
        SessionInfo::from_value(json!({"id": "r1", "host": "ts://h1",
            "state": "running", "started_at": "2020-01-01T00:00:00Z",
            "cmd": ["pi", "--mode", "rpc"]}))
        .unwrap(),
    );
    let (view, cx) = open_window(cx, &fake, None);
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "ts://h1", "session": "r1"}),
        None,
    );
    settle(cx, &view, "connecting", |_, _| {
        fake.log(|l| l.writes.iter().any(|w| w["type"] == "get_state"))
    });
    fake.sync();
    settle(cx, &view, "live", |v, _| {
        v.data()["session"]["connected"] == true
    });
    redraw(cx, &view);
    set_input(cx, &view, "input", "look at");

    // The files go to the session's host and their paths there into the
    // composer, where they were dropped; the folder is not uploaded.
    drop_files(
        cx,
        &[
            dir.join("shot 1.png"),
            dir.join("folder"),
            dir.join("b.txt"),
        ],
    );
    settle(cx, &view, "the uploaded paths", |v, cx| {
        v.inputs["input"].read(cx).value().contains("b.txt")
    });
    assert_eq!(
        input_text(cx, &view, "input"),
        "'/home/u/.babysit/uploads/r1/shot 1.png' /home/u/.babysit/uploads/r1/b.txt look at"
    );
    let r1 = SessionRef::new("ts://h1", "r1");
    assert_eq!(
        fake.log(|l| l.uploads.clone()),
        [
            (r1.clone(), "shot 1.png".to_owned(), vec![0u8, 1, 2, 255]),
            (r1, "b.txt".to_owned(), b"bee".to_vec()),
        ]
    );
    assert_eq!(
        notice(cx, &view),
        Some((
            true,
            "Couldn't upload folder: it is a folder; only files can be uploaded".to_owned()
        ))
    );

    // A host whose babysit is too old: nothing is inserted.
    let before = input_text(cx, &view, "input");
    drop_files(cx, &[dir.join("old.txt")]);
    settle(cx, &view, "the failure", |v, _| {
        v.newest_local_toast()
            .is_some_and(|n| n.title.contains("old.txt") && n.error)
    });
    assert_eq!(
        notice(cx, &view),
        Some((
            true,
            "Couldn't upload old.txt: the babysit on ts://h1 cannot receive files: it needs \
             babysit 0.27.0 or later"
                .to_owned()
        ))
    );
    assert_eq!(input_text(cx, &view, "input"), before);
    assert_eq!(fake.log(|l| l.uploads.len()), 2);

    // attach_files: the files chosen in the prompt go in as dropped ones,
    // and the user's files stay.
    set_input(cx, &view, "input", "");
    action(
        cx,
        &view,
        json!({"name": "attach_files", "value": "input"}),
        None,
    );
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|o| {
        assert!(o.files && !o.directories && o.multiple);
        Some(vec![dir.join("b.txt")])
    });
    settle(cx, &view, "the attached path", |v, cx| {
        !v.inputs["input"].read(cx).value().is_empty()
    });
    assert_eq!(
        input_text(cx, &view, "input"),
        "/home/u/.babysit/uploads/r1/b.txt "
    );
    assert_eq!(fake.log(|l| l.uploads.len()), 3);
    assert!(dir.join("b.txt").exists());

    // Copies (the iOS document picker's) go once uploaded, whether it
    // worked or not; so does a folder, which is not uploaded.
    let copies = dir.join("copies");
    std::fs::create_dir_all(copies.join("folder")).unwrap();
    for name in ["c.txt", "old.txt"] {
        std::fs::write(copies.join(name), b"c").unwrap();
    }
    let paths = ["c.txt", "folder", "old.txt"].map(|n| copies.join(n));
    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.put_files("input", &paths, super::editing::Files::Copies, window, cx)
        })
    });
    settle(cx, &view, "the copies uploaded", |v, cx| {
        v.inputs["input"].read(cx).value().contains("c.txt")
    });
    assert_eq!(fake.log(|l| l.uploads.len()), 4);
    for p in &paths {
        assert!(!p.exists(), "{} is not removed", p.display());
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[gpui_kit::test]
fn image_preview_opens_and_closes(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    live_s1(cx, &view, &fake);
    redraw(cx, &view);
    open_preview(cx, &view, (40., 20.));
    view.read_with(cx, |v, _| assert!(v.layer_shown()));
    // Typing does not reach the composer behind the sheet.
    cx.simulate_keystrokes("x");
    assert_eq!(input_text(cx, &view, "input"), "");
    cx.simulate_keystrokes("escape");
    redraw(cx, &view);
    view.read_with(cx, |v, _| assert!(!v.layer_shown()));
    assert!(focused(cx, &view, "input"));
}

/// A click on an image in the transcript opens it; one beside a narrow image
/// does nothing. An image wider than the pane is scaled down to it.
#[gpui_kit::test]
fn only_the_picture_of_a_transcript_image_opens_it(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    // 40 x 20 and 3000 x 60 pixels.
    let narrow = "iVBORw0KGgoAAAANSUhEUgAAACgAAAAUAQAAAADXPUIWAAAADklEQVR42mMIBQEGupMAyREhNcTpnscAAAAASUVORK5CYII=";
    let wide = "iVBORw0KGgoAAAANSUhEUgAAC7gAAAA8AQAAAADeSMrgAAAAZUlEQVR42u3QMQEAAAwCIEvav4oxdgwikHIhCrx7x7t3vHvHu3e8e8e7d+94945373j3jnfvePfuHe/e8e4d797x7h3v3vHu3TvevePdO96949073r17x7t3vHvHu3e8e8e799cGj4swaA2NsDoAAAAASUVORK5CYII=";
    let image = |data: &str| json!({"type": "image", "mimeType": "image/png", "data": data});
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    live_s1(cx, &view, &fake);
    fake.output(&json!({"type": "tool_execution_start", "toolCallId": "c1",
        "toolName": "job", "args": {"description": "Draw", "command": "x"}}));
    fake.output(&json!({"type": "tool_execution_end", "toolCallId": "c1",
        "toolName": "job", "isError": false, "durationMs": 1200,
        "result": {"content": [image(narrow), image(wide)]}}));
    settle(cx, &view, "the tool", |v, _| {
        v.data()["current"]["items"].as_array().is_some_and(|i| {
            i.iter()
                .any(|i| i["kind"] == "tool" && i["status"] == "done")
        })
    });
    redraw(cx, &view);
    let key = data(cx, &view)["current"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "tool")
        .unwrap()["key"]
        .clone();
    let bounds = |cx: &mut VisualTestContext, id: &str| {
        let id = format!("transcript-{key}-{id}");
        cx.update(|window, _| find(window, &[], &id.into()).map(|e| e.bounds()))
    };
    if bounds(cx, "tool-images-list-0").is_none() {
        let name = bounds(cx, "tool-block-toggle-label").expect("the tool's name");
        cx.simulate_click(name.center(), Modifiers::default());
        redraw(cx, &view);
    }
    let head = bounds(cx, "tool-block-head").expect("the header");
    let small = bounds(cx, "tool-images-list-0").expect("the narrow image");
    let large = bounds(cx, "tool-images-list-1").expect("the wide image");
    assert_eq!((small.size.width, small.size.height), (px(40.), px(20.)));
    assert!(large.right() <= head.right(), "{large:?} in {head:?}");
    assert!(large.size.width > px(200.), "{large:?}");
    let ratio = large.size.width / large.size.height;
    assert!((ratio - 50.).abs() < 5., "keeps its shape: {large:?}");

    for x in [small.right() + px(4.), large.center().x] {
        cx.simulate_click(point(x, small.center().y), Modifiers::default());
        redraw(cx, &view);
        view.read_with(cx, |v, _| assert!(!v.layer_shown(), "opened at {x:?}"));
    }
    for at in [small.center(), large.center()] {
        cx.simulate_click(at, Modifiers::default());
        redraw(cx, &view);
        view.read_with(cx, |v, _| assert!(v.layer_shown()));
        cx.simulate_keystrokes("escape");
        redraw(cx, &view);
        view.read_with(cx, |v, _| assert!(!v.layer_shown()));
    }
}

#[gpui_kit::test]
fn image_preview_zooms_with_a_pinch_and_pans_with_a_scroll(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    live_s1(cx, &view, &fake);
    redraw(cx, &view);
    open_preview(cx, &view, (400., 300.));
    let center = cx.update(|window, _| {
        let v = window.viewport_size();
        point(v.width / 2., v.height / 2.)
    });
    let zoom = |cx: &mut VisualTestContext| view.read_with(cx, |v, _| v.viewer_state().unwrap().0);
    // A scroll at the fitted size moves nothing.
    cx.simulate_event(ScrollEvent {
        position: center,
        delta: ScrollDelta::Pixels(point(px(30.), px(30.))),
        ..Default::default()
    });
    assert_eq!(zoom(cx).offset, (0., 0.));
    cx.simulate_event(PinchEvent {
        position: center,
        delta: 2.,
        modifiers: Modifiers::default(),
        phase: TouchPhase::Moved,
    });
    redraw(cx, &view);
    assert_eq!(zoom(cx).scale, 3.);
    // Zoomed in, a scroll moves the image and a click beside it does not
    // close the preview.
    cx.simulate_event(ScrollEvent {
        position: center,
        delta: ScrollDelta::Pixels(point(px(-15.), px(10.))),
        ..Default::default()
    });
    assert_eq!(zoom(cx).offset, (-15., 10.));
    cx.simulate_click(point(px(2.), px(2.)), Modifiers::default());
    redraw(cx, &view);
    view.read_with(cx, |v, _| assert!(v.layer_shown()));
    cx.simulate_keystrokes("escape");
    redraw(cx, &view);
    view.read_with(cx, |v, _| assert!(!v.layer_shown()));
}

/// Opens the touch viewer (as on iOS) on a 400 x 300 image; returns the
/// window's center.
fn open_touch_preview(
    cx: &mut VisualTestContext,
    view: &Entity<WindowView>,
) -> gpui_kit::Point<gpui_kit::Pixels> {
    view.update(cx, |v, _| {
        v.touch = true;
        v.compose();
    });
    open_preview(cx, view, (400., 300.));
    cx.update(|window, _| {
        let v = window.viewport_size();
        point(v.width / 2., v.height / 2.)
    })
}

/// Opens an image of `size` as a click on one in the transcript does.
fn open_preview(cx: &mut VisualTestContext, view: &Entity<WindowView>, size: (f32, f32)) {
    let image = gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Png, Vec::new());
    let picture = Picture::new("image/png", Some(size), std::sync::Arc::new(image));
    cx.update(|window, cx| {
        view.update(cx, |v, cx| v.press_image(None, &picture, None, window, cx));
    });
    redraw(cx, view);
}

/// Where element `id` is drawn.
fn drawn(cx: &mut VisualTestContext, id: &str) -> Option<gpui_kit::Bounds<gpui_kit::Pixels>> {
    use gpui_kit::base::test_support::find;
    cx.update(|window, _| find(window, &[], &id.to_owned().into()).map(|e| e.bounds()))
}

/// One finger's touch through `points` (window coordinates).
fn finger(cx: &mut VisualTestContext, points: &[(f32, f32)]) {
    let last = points.len() - 1;
    for (i, &(x, y)) in points.iter().enumerate() {
        let phase = match i {
            0 => TouchPhase::Started,
            i if i == last => TouchPhase::Ended,
            _ => TouchPhase::Moved,
        };
        cx.simulate_event(TouchEvent {
            id: TouchId(1),
            phase,
            position: point(px(x), px(y)),
            predicted_position: None,
            force: None,
        });
    }
}

/// Lets the preview's animation run (frames of 16 ms) until it rests.
fn settle_preview(cx: &mut VisualTestContext, view: &Entity<WindowView>) {
    for _ in 0..120 {
        cx.executor().advance_clock(Duration::from_millis(16));
        redraw(cx, view);
    }
}

#[gpui_kit::test]
fn touch_preview_drags_away_to_close_and_springs_back_when_short(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    redraw(cx, &view);
    let c = open_touch_preview(cx, &view);
    let (x, y) = (f32::from(c.x), f32::from(c.y));
    // A short drag: the image follows, then goes back.
    finger(
        cx,
        &[
            (x, y),
            (x + 5., y + 20.),
            (x + 10., y + 40.),
            (x + 10., y + 40.),
        ],
    );
    let (_, dismiss) = view.read_with(cx, |v, _| v.viewer_state().unwrap());
    assert!(dismiss.1 > 0., "{dismiss:?}");
    settle_preview(cx, &view);
    let (_, dismiss) = view.read_with(cx, |v, _| v.viewer_state().unwrap());
    let chrome = drawn(cx, "image-preview-close").is_some();
    assert_eq!(dismiss, (0., 0.));
    assert!(chrome, "a drag is not a tap");
    // Far down: it closes.
    finger(cx, &[(x, y), (x, y + 100.), (x, y + 250.), (x, y + 250.)]);
    settle_preview(cx, &view);
    view.read_with(cx, |v, _| assert!(!v.layer_shown()));
}

#[gpui_kit::test]
fn touch_preview_taps_toggle_the_close_button_and_double_taps_zoom(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    redraw(cx, &view);
    let c = open_touch_preview(cx, &view);
    let (x, y) = (f32::from(c.x), f32::from(c.y));
    finger(cx, &[(x, y), (x, y)]);
    cx.executor().advance_clock(Duration::from_millis(400));
    redraw(cx, &view);
    let chrome = drawn(cx, "image-preview-close").is_some();
    assert!(!chrome);
    // A double tap zooms in at the point, and leaves the button as it was.
    finger(cx, &[(x, y), (x, y)]);
    cx.executor().advance_clock(Duration::from_millis(100));
    finger(cx, &[(x, y), (x, y)]);
    settle_preview(cx, &view);
    let zoom = view.read_with(cx, |v, _| v.viewer_state().unwrap().0);
    assert_eq!(zoom.scale, 2.5);
    let chrome = drawn(cx, "image-preview-close").is_some();
    assert!(!chrome);
    // Zoomed in, one finger moves it in both directions at once.
    finger(
        cx,
        &[
            (x, y),
            (x - 20., y - 20.),
            (x - 40., y - 30.),
            (x - 40., y - 30.),
        ],
    );
    let zoom = view.read_with(cx, |v, _| v.viewer_state().unwrap().0);
    assert!(zoom.offset.0 < 0. && zoom.offset.1 < 0., "{zoom:?}");
    view.read_with(cx, |v, _| assert!(v.layer_shown()));
}

#[gpui_kit::test]
fn touch_preview_pinched_small_closes(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    redraw(cx, &view);
    let c = open_touch_preview(cx, &view);
    let pinch = |cx: &mut VisualTestContext, delta: f32, phase: TouchPhase| {
        cx.simulate_event(PinchEvent {
            position: c,
            delta,
            modifiers: Modifiers::default(),
            phase,
        })
    };
    // A little below the fitted size: it settles back.
    pinch(cx, 0., TouchPhase::Started);
    pinch(cx, -0.3, TouchPhase::Moved);
    pinch(cx, 0., TouchPhase::Ended);
    settle_preview(cx, &view);
    let zoom = view.read_with(cx, |v, _| v.viewer_state().unwrap().0);
    assert_eq!(zoom.scale, 1.);
    // Well below: it closes.
    pinch(cx, 0., TouchPhase::Started);
    pinch(cx, -0.5, TouchPhase::Moved);
    pinch(cx, -0.5, TouchPhase::Moved);
    pinch(cx, 0., TouchPhase::Ended);
    settle_preview(cx, &view);
    view.read_with(cx, |v, _| assert!(!v.layer_shown()));
}

/// On a touch screen the close button is over the image: a touch on it is a
/// tap on the button, not on the viewer.
#[gpui_kit::test]
fn touch_preview_closes_with_its_button(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    let c = open_touch_preview(cx, &view);
    let b = drawn(cx, "image-preview-close").expect("the button");
    assert_eq!((b.size.width, b.size.height), (px(44.), px(44.)));
    assert_eq!((b.top(), c.x * 2. - b.right()), (px(1.), px(5.)));
    let at = b.center();
    finger(
        cx,
        &[(at.x.into(), at.y.into()), (at.x.into(), at.y.into())],
    );
    redraw(cx, &view);
    view.read_with(cx, |v, _| assert!(!v.layer_shown()));
    // The next one starts with its button, at the fitted size.
    open_preview(cx, &view, (400., 300.));
    assert!(drawn(cx, "image-preview-close").is_some());
}

#[gpui_kit::test]
fn image_preview_closes_with_its_button_and_beside_the_image(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    open_preview(cx, &view, (400., 300.));
    let window = cx.update(|window, _| window.viewport_size());
    let b = drawn(cx, "image-preview-close").expect("the button");
    assert_eq!((b.size.width, b.size.height), (px(28.), px(28.)));
    assert_eq!((b.top(), window.width - b.right()), (px(16.), px(16.)));
    // A click on the image leaves it open.
    let center = point(window.width / 2., window.height / 2.);
    cx.simulate_click(center, Modifiers::default());
    redraw(cx, &view);
    view.read_with(cx, |v, _| assert!(v.layer_shown()));
    cx.simulate_click(b.center(), Modifiers::default());
    redraw(cx, &view);
    view.read_with(cx, |v, _| assert!(!v.layer_shown()));
    open_preview(cx, &view, (400., 300.));
    cx.simulate_click(point(px(20.), px(300.)), Modifiers::default());
    redraw(cx, &view);
    view.read_with(cx, |v, _| assert!(!v.layer_shown()));
}

/// A plugin says what a click on an image does, and gets the image.
#[gpui_kit::test]
fn a_plugin_takes_the_click_on_an_image(cx: &mut TestAppContext) {
    let png = "iVBORw0KGgoAAAANSUhEUgAAACgAAAAUAQAAAADXPUIWAAAADklEQVR42mMIBQEGupMAyREhNcTpnscAAAAASUVORK5CYII=";
    ui_of(&format!(
        r#"
        local got = ui.state("got", nil)
        ui.replace("App", function()
          local image = got.get()
          return column {{ id = "root", grow = true, children = {{
            images {{
              id = "pics",
              value = {{ {{ type = "image", mimeType = "image/png", data = "{png}" }} }},
              on_press = function(app, image) got.set(image) end,
            }},
            image and text {{ id = "said", text = `{{image.width}}x{{image.height}} {{image.type}}` }},
            image and image_viewer {{ id = "inline", image = image }},
          }} }}
        end)
        "#
    ));
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    redraw(cx, &view);
    let at = drawn(cx, "pics-0").expect("the image").center();
    cx.simulate_click(at, Modifiers::default());
    redraw(cx, &view);
    redraw(cx, &view);
    let layout = view.read_with(cx, |v, _| format!("{:?}", v.layout));
    assert!(layout.contains("40x20 image/png"));
    view.read_with(cx, |v, _| assert!(!v.layer_shown()));
    // A viewer outside a layer takes the room its parent leaves.
    assert!(drawn(cx, "inline").is_some());
    assert!(view.read_with(cx, |v, _| v.viewer_state()).is_some());
}

/// `ImagePreview` is a component as any other: a plugin's takes its place,
/// with its own controls, which hear of the zoom once per change.
#[gpui_kit::test]
fn a_plugin_replaces_the_image_preview(cx: &mut TestAppContext) {
    ui_of(
        r#"
        local told = ui.state("told", "")
        ui.replace("ImagePreview", function()
          local image = ui.shown_image()
          return image and layer {
            id = "mine",
            dim = 1,
            dismiss_outside = false,
            on_dismiss = function(app) app.close_image() end,
            background = image_viewer {
              id = "mine-image",
              image = image,
              on_zoom = function(_, zoomed) told.set(`{told.get()} {zoomed}`) end,
            },
            children = {
              text { id = "told", text = `told{told.get()}.` },
              button { id = "mine-done", label = "Done", on_press = function(app) app.close_image() end },
            },
          }
        end)
        "#,
    );
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    open_preview(cx, &view, (400., 300.));
    assert!(drawn(cx, "image-preview-close").is_none());
    let window = cx.update(|window, _| window.viewport_size());
    let center = point(window.width / 2., window.height / 2.);
    for delta in [1., 0.1, 0.1, -0.5, -0.5] {
        cx.simulate_event(PinchEvent {
            position: center,
            delta,
            modifiers: Modifiers::default(),
            phase: TouchPhase::Moved,
        });
        redraw(cx, &view);
    }
    redraw(cx, &view);
    let layout = view.read_with(cx, |v, _| format!("{:?}", v.layout));
    assert!(layout.contains("told true false."));
    let done = drawn(cx, "mine-done").expect("its button").center();
    cx.simulate_click(done, Modifiers::default());
    redraw(cx, &view);
    view.read_with(cx, |v, _| assert!(!v.layer_shown()));
}

/// What is under a layer gets no keys, clicks or scrolls, and the focus
/// back once it goes.
#[gpui_kit::test]
fn a_layer_keeps_input_from_what_is_beneath(cx: &mut TestAppContext) {
    ui_of(
        r#"
        local open = ui.state("open", false)
        local presses = ui.state("presses", 0)
        ui.command { id = "cover", title = "Cover", shortcut = "cmd-shift-l",
          run = function() open.set(true) end }
        ui.replace("App", function(_, ctx)
          local lines = {}
          for i = 1, 100 do lines[i] = button { id = `line-{i}`, label = `line {i}`, on_press = function() end } end
          return column { id = "root", grow = true, children = {
            button { id = "under", label = `pressed {presses.get()}`,
              on_press = function() presses.set(presses.get() + 1) end },
            scroll { id = "long", grow = true, children = lines },
            textarea { id = "field" },
            open.get() and layer { id = "over", on_dismiss = function() open.set(false) end },
          } }
        end)
        "#,
    );
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    redraw(cx, &view);
    let field = view.read_with(cx, |v, _| v.inputs["field"].clone());
    cx.update(|window, cx| {
        use gpui_kit::Focusable as _;
        window.focus(&field.read(cx).focus_handle(cx), cx)
    });
    redraw(cx, &view);
    assert!(focused(cx, &view, "field"));
    cx.simulate_input("a");
    let under = drawn(cx, "under").expect("the button").center();
    let wheel = |cx: &mut VisualTestContext| {
        cx.simulate_event(ScrollEvent {
            position: point(px(100.), px(200.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(-80.))),
            ..Default::default()
        });
        redraw(cx, &view);
        drawn(cx, "line-5").expect("a line").top()
    };
    let line = drawn(cx, "line-5").expect("a line").top();
    let scrolled = wheel(cx);
    assert!(scrolled < line, "the list scrolls");
    cx.simulate_keystrokes("cmd-shift-l");
    redraw(cx, &view);
    view.read_with(cx, |v, _| assert!(v.layer_shown()));
    assert!(!focused(cx, &view, "field"));
    cx.simulate_keystrokes("x");
    assert_eq!(wheel(cx), scrolled);
    // The click beside what the layer shows dismisses it, and is not the
    // button's.
    cx.simulate_click(under, Modifiers::default());
    redraw(cx, &view);
    redraw(cx, &view);
    view.read_with(cx, |v, _| assert!(!v.layer_shown()));
    let layout = view.read_with(cx, |v, _| format!("{:?}", v.layout));
    assert!(layout.contains("pressed 0"));
    assert!(focused(cx, &view, "field"), "the focus is back");
    cx.simulate_input("b");
    assert_eq!(input_text(cx, &view, "field"), "ab");
}

/// Esc closes what is on top: a menu, then the layer, then a sheet.
#[gpui_kit::test]
fn escape_goes_to_the_menu_then_the_layer_then_the_sheet(cx: &mut TestAppContext) {
    ui_of(
        r#"
        local sheet_open = ui.state("sheet", true)
        ui.replace("App", function(_, ctx)
          return column { id = "root", grow = true, children = {
            sheet_open.get() and sheet { id = "low", on_dismiss = function() sheet_open.set(false) end,
              children = { button { id = "low-done", label = "Done" , on_press = function() end } } },
            component("Sheets"),
          } }
        end)
        "#,
    );
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    open_preview(cx, &view, (400., 300.));
    let center = cx.update(|window, _| {
        let v = window.viewport_size();
        point(v.width / 2., v.height / 2.)
    });
    if cfg!(target_os = "macos") {
        cx.simulate_mouse_down(center, gpui_kit::MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(center, gpui_kit::MouseButton::Right, Modifiers::default());
    } else {
        // Only the Mac has the image's own.
        let picture = Picture::new("image/png", None, std::sync::Arc::new(()));
        view.update(cx, |v, cx| {
            v.open_download_menu(center, super::Download::Image(picture), cx)
        });
    }
    redraw(cx, &view);
    let state = |cx: &mut VisualTestContext| {
        redraw(cx, &view);
        let low = drawn(cx, "low-done").is_some();
        view.read_with(cx, |v, _| (v.context_menu.is_some(), v.layer_shown(), low))
    };
    assert_eq!(state(cx), (true, true, true), "the menu is open");
    cx.simulate_keystrokes("escape");
    assert_eq!(state(cx), (false, true, true));
    cx.simulate_keystrokes("escape");
    assert_eq!(state(cx), (false, false, true));
    cx.simulate_keystrokes("escape");
    assert_eq!(state(cx), (false, false, false));
}

#[gpui_kit::test]
fn text_size_steps_and_is_saved(cx: &mut TestAppContext) {
    use crate::style::TextSize;
    let dir = std::env::temp_dir().join(format!("babysit-app-text-size-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let window_path = dir.join("window.json");
    let state = dir.join("state.json");
    // An older app kept the text size in `window.json`: the engine takes
    // it into `state.json`.
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        &window_path,
        r#"{"mode": "windowed", "x": 0, "y": 0, "width": 900, "height": 600, "text_size": 16}"#,
    )
    .unwrap();
    let legacy = crate::window_state::take_text_size(&window_path);
    let legacy = crate::settings::legacy(&dir.join("settings.json"), legacy);
    let fake = Fake::new();
    let (view, cx) = open_window_with(cx, &fake, Some(state.clone()), legacy, false);
    cx.update(|_, cx| super::bind_keys(cx));
    view.update(cx, |v, _| {
        v.keep_window_state(window_path.clone(), Default::default())
    });
    let read = |p: &std::path::Path| -> Value {
        serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
    };
    let size = |cx: &mut VisualTestContext| cx.update(|_, cx| TextSize::global(cx).0);
    assert_eq!(size(cx), 16.);
    assert_eq!(read(&state)["settings"]["text_size"], 16);
    assert!(read(&window_path).get("text_size").is_none());
    live_s1(cx, &view, &fake);
    redraw(cx, &view);
    let keys = |cx: &mut VisualTestContext, k: &str| {
        cx.simulate_keystrokes(k);
        answered(cx, &view);
    };
    keys(cx, "cmd-- cmd--");
    assert_eq!(size(cx), 14.);
    assert_eq!(read(&state)["settings"]["text_size"], 14);
    keys(cx, "cmd-=");
    assert_eq!(size(cx), 15.);
    keys(cx, "cmd-0");
    assert_eq!(size(cx), 13.);
    assert_eq!(read(&state)["settings"]["text_size"], 13);
    // The window's file never has it.
    view.update_in(cx, |v, window, _| v.save_window_state(window));
    assert!(read(&window_path).get("text_size").is_none());
    // A later start does not take the old settings again.
    let engine = Engine::spawn_with(
        SharedTransport::new(fake.clone()),
        babysit_app_core::engine::Options {
            state: Some(babysit_app_core::engine::StateFile::read_write(
                state.clone(),
            )),
            legacy_settings: Some(babysit_app_core::ui::data::AppSettings {
                text_size: 16,
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    let mut events = engine.subscribe();
    match futures::executor::block_on(futures::StreamExt::next(&mut events)) {
        Some(babysit_app_core::engine::Event::Snapshot { header, .. }) => {
            assert_eq!(header.app.settings.text_size, 13)
        }
        other => panic!("no snapshot: {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The Mac's Settings sheet: ⌘, opens it; its text size is the window's
/// (points, as ⌘+ / ⌘-); a font that is not installed is the system's,
/// and the choice is kept.
#[gpui_kit::test]
fn mac_settings_sheet_has_the_text_size_and_fonts(cx: &mut TestAppContext) {
    use crate::style::TextSize;
    let dir = std::env::temp_dir().join(format!("babysit-app-mac-settings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let state = dir.join("state.json");
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, Some(state.clone()));
    cx.update(|_, cx| super::bind_keys(cx));
    live_s1(cx, &view, &fake);
    redraw(cx, &view);
    assert_eq!(ui_sheet(cx, &view, "settings"), Value::Null);
    cx.simulate_keystrokes("cmd-,");
    answered(cx, &view);
    let s = ui_sheet(cx, &view, "settings").clone();
    assert_eq!(
        s["text_size"],
        json!({"text": "13 pt", "size": 13, "unit": "pt", "smaller": true, "larger": true, "normal": true})
    );
    assert_eq!(s["fonts"][0], json!({"family": "", "label": "System Font"}));
    assert_eq!(
        (s["ui_font"].clone(), s["mono_font"].clone()),
        (json!(""), json!(""))
    );

    // The built-in UI's buttons step the window's text size.
    action(cx, &view, json!("make_text_bigger"), None);
    assert_eq!(cx.update(|_, cx| TextSize::global(cx).0), 14.);
    let s = ui_sheet(cx, &view, "settings")["text_size"].clone();
    assert_eq!(
        (s["text"].clone(), s["normal"].clone()),
        (json!("14 pt"), json!(false))
    );
    action(cx, &view, json!("make_text_normal_size"), None);
    assert_eq!(cx.update(|_, cx| TextSize::global(cx)), TextSize::default());

    // A family that is not installed: the system's is used; the choice is
    // saved, for when it is installed again.
    action(
        cx,
        &view,
        json!({"name": "set_font", "role": "ui", "value": "No Such Font 4711"}),
        None,
    );
    assert_eq!(ui_sheet(cx, &view, "settings")["ui_font"], "");
    assert_eq!(crate::style::chosen_fonts().ui, None);
    let saved =
        || -> Value { serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap() };
    assert_eq!(saved()["settings"]["ui_font"], "No Such Font 4711");
    // Back to the system's.
    action(
        cx,
        &view,
        json!({"name": "set_font", "role": "ui", "value": ""}),
        None,
    );
    assert!(saved()["settings"]["ui_font"].is_null(), "{}", saved());

    // Done closes it.
    action(cx, &view, json!("hide_settings"), None);
    assert_eq!(ui_sheet(cx, &view, "settings"), Value::Null);
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn settings_sheet_steps_the_text_scale_and_saves_it(cx: &mut TestAppContext) {
    use crate::style::{TextScale, TextSize};
    let dir =
        std::env::temp_dir().join(format!("babysit-app-settings-sheet-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("settings.json");
    let state = dir.join("state.json");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&path, r#"{"text_scale": 120}"#).unwrap();
    let fake = Fake::new();
    // The saved scale (an earlier app's file) is applied at once.
    let legacy = crate::settings::legacy(&path, None);
    let (view, cx) = open_window_with(cx, &fake, Some(state.clone()), legacy, true);
    let scale = |cx: &mut VisualTestContext| cx.update(|_, cx| TextScale::global(cx).0);
    assert_eq!(scale(cx), 120);
    assert_eq!(ui_sheet(cx, &view, "settings"), Value::Null);

    action(cx, &view, json!("show_settings"), None);
    let s = ui_sheet(cx, &view, "settings").clone();
    assert_eq!(s["text_scale"], 120);
    assert_eq!(s["text_scale_text"], "120%");
    assert_eq!(
        (s["smaller"].clone(), s["larger"].clone()),
        (json!(110), json!(135))
    );
    assert_eq!(s["matches_system"], false);

    // The built-in UI's buttons: larger up to the end, where it
    // has no next step.
    for _ in 0..2 {
        let larger = ui_sheet(cx, &view, "settings")["larger"].to_string();
        let larger = json!({"name": "set_text_scale", "value": larger});
        action(cx, &view, larger, None);
    }
    assert_eq!(scale(cx), 150);
    assert_eq!(ui_sheet(cx, &view, "settings")["larger"], Value::Null);
    let saved =
        || -> Value { serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap() };
    assert_eq!(saved()["settings"]["text_scale"], 150);
    // Reset: 100 matches the system.
    action(
        cx,
        &view,
        json!({"name": "set_text_scale", "value": "100"}),
        None,
    );
    assert_eq!(scale(cx), 100);
    assert_eq!(ui_sheet(cx, &view, "settings")["matches_system"], true);
    assert_eq!(saved()["settings"]["text_scale"], 100);
    // The Mac's text size is its own.
    assert_eq!(cx.update(|_, cx| TextSize::global(cx)), TextSize::default());

    action(cx, &view, json!("hide_settings"), None);
    assert_eq!(ui_sheet(cx, &view, "settings"), Value::Null);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The window writes only `$.view`: its copy of `$` without `view` is the
/// engine's, whatever its sheets and notices show.
#[gpui_kit::test]
fn the_window_writes_only_view(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    // A sheet (the new-session one, on a touch screen), a notice of the
    // window's own, and the rename sheet.
    view.update(cx, |v, _| v.touch = true);
    if let Some(p) = view.read_with(cx, |v, _| v.test_platform.clone()) {
        p.set_touch(true);
    }
    action(
        cx,
        &view,
        json!({"name": "begin_new_session", "host": "local"}),
        None,
    );
    action(
        cx,
        &view,
        json!({"name": "set_view", "value": "nope"}),
        None,
    );
    let d = data(cx, &view);
    assert_eq!(d["app"]["sheets"]["new_session"]["host"], "local");
    assert_eq!(view_notice(&d)["error"], true);
    assert_eq!(d["view"]["ui"]["status"], "ok");
    let engine = view.read_with(cx, |v, _| v.engine.clone().unwrap());
    settle(cx, &view, "the engine's `$`", |v, _| {
        let mut mine = v.data().clone();
        mine.as_object_mut().unwrap().remove("view");
        // With the fields the window asks for.
        let uses = Some(v.uses);
        let theirs =
            futures::executor::block_on(engine.call(babysit_app_core::engine::Method::State {
                uses,
                min_rev: None,
                session: None,
            }))
            .unwrap();
        mine == theirs["value"]
    });
    for k in ["ui", "input"] {
        assert!(
            data(cx, &view).get(k).is_none(),
            "`$.{k}` in the window's copy"
        );
    }
    for k in ["new_session", "rename", "update"] {
        assert!(data(cx, &view)["deck"].get(k).is_none(), "`$.deck.{k}`");
    }
    // The header names the open session, as `$` does.
    view.read_with(cx, |v, _| {
        assert_eq!(v.header.session, Some(SessionRef::new("local", "s1")));
    });
}

/// Presses the window's button `id` (runs its action, with
/// the window's fields as they are).
fn press(cx: &mut VisualTestContext, view: &Entity<WindowView>, id: &str) {
    let prop = view.read_with(cx, |v, _| match &v.layout.find(id).expect(id).kind {
        babysit_app_core::ui::NodeKind::Button(p) => p.action.clone(),
        _ => panic!("`{id}` is not a button"),
    });
    cx.update(|window, cx| view.update(cx, |v, cx| v.run_action(&prop, None, None, window, cx)));
    answered(cx, view);
}

/// The value the select `id` has.
fn select_value(cx: &mut VisualTestContext, view: &Entity<WindowView>, id: &str) -> String {
    view.read_with(cx, |v, cx| {
        v.selects[id]
            .read(cx)
            .selected_value()
            .cloned()
            .unwrap_or_default()
    })
}

/// ⌘N and ⌘F are the built-in UI's keys: ⌘N opens the New Session
/// sheet with the open session's host chosen, else none (`shortcuts`),
/// ⌘F focuses the Filter (its textarea's `shortcut`), and File > New
/// Session runs ⌘N.
#[gpui_kit::test]
fn layout_keys(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    assert_eq!(
        super::keys::action_key(
            &super::empty_window(),
            &babysit_app_core::ui::ActionSpec::BeginNewSession { host: None }
        )
        .as_deref(),
        Some("cmd-n")
    );
    let mut keys = super::keys::layout_keys(&super::empty_window());
    keys.sort();
    assert_eq!(
        keys,
        [
            "alt-up",
            "cmd-.",
            "cmd-[",
            "cmd-]",
            "cmd-down",
            "cmd-f",
            "cmd-left",
            "cmd-n",
            "cmd-right",
            "cmd-up",
            "escape",
            "shift-cmd-."
        ]
    );
    redraw(cx, &view);
    cx.simulate_keystrokes("cmd-n");
    answered(cx, &view);
    redraw(cx, &view);
    // No session open: no host is chosen, and Create starts nothing.
    assert_eq!(data(cx, &view)["app"]["sheets"]["new_session"]["host"], "");
    assert_eq!(select_value(cx, &view, "new-host"), "");
    press(cx, &view, "new-create");
    assert!(fake.log(|l| l.runs.is_empty()));
    // The host chosen in the select: Create starts the session there and
    // closes the sheet.
    let select = view.read_with(cx, |v, _| v.selects["new-host"].clone());
    cx.update(|window, cx| {
        select.update(cx, |s, cx| {
            s.set_selected_value(&"ts://h1".to_owned(), window, cx)
        })
    });
    press(cx, &view, "new-create");
    assert_eq!(data(cx, &view)["app"]["sheets"]["new_session"], Value::Null);
    settle(cx, &view, "the new session", |v, _| {
        v.data()["session"]["id"] == "new1"
    });
    assert_eq!(fake.log(|l| l.runs[0].host.clone()), "ts://h1");
    live_s1(cx, &view, &fake);
    redraw(cx, &view);
    assert!(focused(cx, &view, "input"));
    cx.simulate_keystrokes("cmd-f");
    redraw(cx, &view);
    assert!(focused(cx, &view, "filter-query"));
    // The File menu's item without a key in the UI runs the
    // action: the sheet, the open session's host chosen in its select.
    cx.dispatch_action(super::NewSessionSheet);
    answered(cx, &view);
    redraw(cx, &view);
    assert_eq!(
        data(cx, &view)["app"]["sheets"]["new_session"]["host"],
        "local"
    );
    assert_eq!(select_value(cx, &view, "new-host"), "local");
    // Esc cancels it.
    cx.simulate_keystrokes("escape");
    answered(cx, &view);
    redraw(cx, &view);
    assert_eq!(data(cx, &view)["app"]["sheets"]["new_session"], Value::Null);
    assert_eq!(fake.log(|l| l.runs.len()), 1);
    // Again, and Create starts it on that host.
    cx.dispatch_action(super::NewSessionSheet);
    answered(cx, &view);
    redraw(cx, &view);
    press(cx, &view, "new-create");
    assert_eq!(data(cx, &view)["app"]["sheets"]["new_session"], Value::Null);
    settle(cx, &view, "the second new session", |v, _| {
        v.data()["session"]["id"] == "new2"
    });
    assert_eq!(fake.log(|l| l.runs[1].host.clone()), "local");
}

/// [`open_window`] in GPUI Kit's window root, as the app opens it
/// (`gpui_kit::open_window`): Tab and ⇧Tab move focus.
fn open_rooted_window<'a>(
    cx: &'a mut TestAppContext,
    fake: &Fake,
) -> (Entity<WindowView>, &'a mut VisualTestContext) {
    cx.executor().allow_parking();
    cx.update(gpui_kit::init);
    let (platform, requests) = crate::platform::AppPlatform::new(false);
    let engine = Engine::spawn_with(
        SharedTransport::new(fake.clone()),
        babysit_app_core::engine::Options {
            platform: Some(platform.clone()),
            ..Default::default()
        },
    );
    let built = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = built.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        use gpui_kit::AppContext as _;
        let view = cx.new(|cx| {
            let mut v = WindowView::new(Some(engine), window, cx);
            v.serve_platform(requests, cx);
            v.test_platform = Some(platform);
            v
        });
        *slot.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = built.borrow_mut().take().expect("the window view");
    settle(cx, &view, "the first list", |v, _| {
        v.data()["deck"]["list_loaded"] == true
    });
    (view, cx)
}

/// The New Session sheet from the keyboard alone, as on a Mac dialog:
/// ⌘N gives its host select focus, ↓ opens it and moves to the next
/// host, Return chooses it, and Return again presses Create, which starts
/// the session on the host chosen (not the open session's).
#[gpui_kit::test]
fn new_session_starts_on_the_host_chosen_with_the_keyboard(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_rooted_window(cx, &fake);
    cx.update(|_, cx| super::bind_keys(cx));
    live_s1(cx, &view, &fake);
    redraw(cx, &view);
    for key in ["cmd-n", "down", "down", "enter"] {
        cx.simulate_keystrokes(key);
        answered(cx, &view);
        redraw(cx, &view);
    }
    assert_eq!(select_value(cx, &view, "new-host"), "ts://h1");
    assert!(fake.log(|l| l.runs.is_empty()), "nothing started yet");
    cx.simulate_keystrokes("enter");
    redraw(cx, &view);
    settle(cx, &view, "the new session", |v, _| {
        v.data()["session"]["id"] == "new1"
    });
    assert_eq!(fake.log(|l| l.runs[0].host.clone()), "ts://h1");
}

/// File > New Session shows ⌘N from launch: the app sets the menus
/// before a window exists, and macOS takes an item's key from the keymap
/// at that moment (the first binding of the item's action).
#[gpui_kit::test]
fn new_session_menu_item_has_its_key_at_launch(cx: &mut TestAppContext) {
    cx.update(|cx| {
        super::set_menus(&super::empty_window(), cx);
        let menus = cx.get_menus().expect("menus");
        let action = menus
            .iter()
            .filter(|m| m.name == "File")
            .flat_map(|m| &m.items)
            .find_map(|i| match i {
                gpui_kit::OwnedMenuItem::Action { name, action, .. } if name == "New Session" => {
                    Some(action.boxed_clone())
                }
                _ => None,
            })
            .expect("File > New Session");
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        let binding = keymap
            .bindings_for_action(action.as_ref())
            .next()
            .expect("New Session has no key binding when the menus are set");
        let [k] = binding.keystrokes() else {
            panic!("one keystroke");
        };
        let k = k.inner();
        assert_eq!(k.key, "n");
        assert!(k.modifiers.platform && !k.modifiers.shift && !k.modifiers.alt);
    });
}

/// Every key the window binds itself (and GPUI Kit's text fields) is one a
/// plugin cannot bind (`babysit_app_core::ui::shortcut::RESERVED`), but for
/// GPUI Kit's code editor keys, which the window's textareas do not handle
/// (a key they do not handle goes on to the window's binding), and the
/// text field keys a plugin's binding goes before
/// (`shortcut::TEXT_FIELD_KEYS`: the caret keys only while the field is
/// empty, see `session_history_and_keys`). macOS only:
/// GPUI Kit binds other keys elsewhere (ctrl for cmd), and the app is a Mac
/// app.
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn window_keys_cannot_be_bound_by_a_plugin(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        super::bind_keys(cx);
    });
    let keys: Vec<String> = cx.update(|cx| {
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        keymap
            .bindings()
            .filter(|b| b.action().name() != "babysit_app::BoundKey")
            .flat_map(|b| {
                b.keystrokes()
                    .iter()
                    .map(|k| {
                        let k = k.inner();
                        let m = &k.modifiers;
                        let mut parts = Vec::new();
                        for (on, name) in [
                            (m.control, "ctrl"),
                            (m.alt, "alt"),
                            (m.shift, "shift"),
                            (m.platform, "cmd"),
                        ] {
                            if on {
                                parts.push(name.to_owned());
                            }
                        }
                        parts.push(k.key.clone());
                        parts.join("-")
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    });
    assert!(keys.contains(&"cmd-q".to_owned()), "{keys:?}");
    let text_field = |k: &str| babysit_app_core::ui::shortcut::TEXT_FIELD_KEYS.contains(&k);
    let bindable: Vec<&String> = keys
        .iter()
        .filter(|k| babysit_app_core::ui::shortcut::parse(k).is_ok())
        .filter(|k| !["cmd-.", "cmd-f", "shift-cmd-f"].contains(&k.as_str()) && !text_field(k))
        .collect();
    assert!(bindable.is_empty(), "a plugin could bind {bindable:?}");
    // A textarea's `keys` may also take Esc: the composer's goes before the
    // window's Dismiss (which it leaves to while anything is open) and GPUI
    // Kit's field Escape.
    let bindable: Vec<&String> = keys
        .iter()
        .filter(|k| babysit_app_core::ui::shortcut::parse_focused(k).is_ok())
        .filter(|k| {
            !["cmd-.", "cmd-f", "shift-cmd-f", "escape"].contains(&k.as_str()) && !text_field(k)
        })
        .collect();
    // GPUI Kit's text fields do bind them (else the window would not need
    // to go first).
    for k in babysit_app_core::ui::shortcut::TEXT_FIELD_KEYS {
        assert!(keys.iter().any(|b| b == k), "{k} is not a text field key");
    }
    assert!(
        bindable.is_empty(),
        "a textarea's keys could bind {bindable:?}"
    );
}

/// A sheet that opens focuses its `focus` textarea with the textarea's
/// `value` selected: the rename sheet starts from the title.
#[gpui_kit::test]
fn opening_a_sheet_sets_and_focuses_its_field(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    let row = json!({"kind": "session", "host": "local", "id": "s2", "title": "Fix the build"});
    action(cx, &view, json!("begin_rename"), Some(row));
    redraw(cx, &view);
    assert_eq!(ui_sheet(cx, &view, "rename")["label"], "Fix the build");
    assert!(focused(cx, &view, "rename-title"));
    assert_eq!(input_text(cx, &view, "rename-title"), "Fix the build");
    let selected = view.read_with(cx, |v, cx| {
        v.inputs["rename-title"].read(cx).selected_range()
    });
    assert_eq!(selected, 0.."Fix the build".len(), "typing replaces it");
    // Typing in the open sheet is not undone by later frames.
    set_input(cx, &view, "rename-title", "New");
    redraw(cx, &view);
    assert_eq!(input_text(cx, &view, "rename-title"), "New");
}

/// An action another client runs (the command line, over the control socket)
/// opens and closes the UI's sheets in the window, on the session and the
/// host it names.
#[gpui_kit::test]
fn another_client_opens_and_closes_the_sheets(cx: &mut TestAppContext) {
    use babysit_app_core::engine::Action;
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    let engine = view.read_with(cx, |v, _| v.engine.clone().unwrap());
    let run = |cx: &mut VisualTestContext, actions: Vec<Action>, shown: &[&str]| {
        for a in actions {
            drop(engine.action(a));
        }
        settle(cx, &view, &format!("{shown:?}"), |v, _| {
            let mut sheets = Vec::new();
            super::layout::shown_sheets(&v.layout, &mut sheets);
            sheets.iter().map(|n| &n.id).eq(shown)
        });
    };
    let rename = |id: &str, title: &str| Action::BeginRename {
        host: "ts://far".into(),
        id: id.into(),
        title: Some(title.into()),
    };
    run(cx, vec![rename("s9", "Nine")], &["rename-sheet"]);
    redraw(cx, &view);
    assert_eq!(ui_sheet(cx, &view, "rename")["host"], "ts://far");
    assert!(focused(cx, &view, "rename-title"));
    assert_eq!(input_text(cx, &view, "rename-title"), "Nine");
    run(cx, vec![Action::CancelRename], &[]);
    let host = Action::BeginRenameHost {
        host: "ts://far".into(),
        label: None,
    };
    run(cx, vec![host.clone()], &["rename-host-sheet"]);
    assert_eq!(ui_sheet(cx, &view, "rename_host")["host"], "ts://far");
    // Another sheet's close leaves it open.
    run(
        cx,
        vec![Action::HideSettings, Action::ShowSettings],
        &["settings-sheet"],
    );
    run(
        cx,
        vec![Action::CancelRename, Action::HideSettings, host.clone()],
        &["rename-host-sheet"],
    );
    // One sheet shows at a time, the app's or the UI's: the last asked for,
    // also when the window hears of several at once.
    let new = Action::BeginNewSession {
        host: None,
        given: false,
    };
    run(cx, vec![new.clone()], &["new-session-sheet"]);
    run(cx, vec![Action::ShowSettings], &["settings-sheet"]);
    run(
        cx,
        vec![new.clone(), host, new.clone()],
        &["new-session-sheet"],
    );
    run(cx, vec![Action::CancelNewSession], &[]);
    run(
        cx,
        vec![new, rename("s1", "One"), rename("s2", "Two")],
        &["rename-sheet"],
    );
    assert_eq!(ui_sheet(cx, &view, "rename")["id"], "s2");
    // A rename sent from anywhere closes it.
    let sent = Action::RenameSession {
        host: "local".into(),
        id: "s1".into(),
        title: Some("Done".into()),
    };
    run(cx, vec![sent], &[]);
}

/// ⌘, (the app menu's Settings…) opens the Settings sheet, Esc closes it;
/// over a Stop that waits for its answer, Esc closes Settings first. The key
/// does nothing over another sheet.
#[gpui_kit::test]
fn the_settings_key_opens_the_sheet_and_escape_closes_it(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    live_s1(cx, &view, &fake);
    redraw(cx, &view);
    for _ in 0..2 {
        // Again while it is open: it stays.
        cx.simulate_keystrokes("cmd-,");
        answered(cx, &view);
        redraw(cx, &view);
        assert_eq!(sheets(cx, &view), ["settings-sheet"]);
    }
    action(
        cx,
        &view,
        json!({"name": "stop_session", "host": "local", "session": "s1"}),
        None,
    );
    redraw(cx, &view);
    assert_eq!(sheets(cx, &view), ["stop-sheet", "settings-sheet"]);
    cx.simulate_keystrokes("escape");
    answered(cx, &view);
    redraw(cx, &view);
    assert_eq!(sheets(cx, &view), ["stop-sheet"]);
    cx.simulate_keystrokes("escape");
    answered(cx, &view);
    redraw(cx, &view);
    assert!(sheets(cx, &view).is_empty());
    assert!(focused(cx, &view, "input"), "the composer has focus again");
    action(
        cx,
        &view,
        json!({"name": "begin_rename", "host": "local", "session": "s1"}),
        None,
    );
    redraw(cx, &view);
    cx.simulate_keystrokes("cmd-,");
    answered(cx, &view);
    redraw(cx, &view);
    assert_eq!(sheets(cx, &view), ["rename-sheet"]);
    cx.simulate_keystrokes("escape");
    answered(cx, &view);
    redraw(cx, &view);
    assert!(sheets(cx, &view).is_empty());
}

/// On a touch screen a closed sheet's field gives up focus (the keyboard
/// goes), and the composer does not take it.
#[gpui_kit::test]
fn a_closed_sheet_gives_up_focus_on_a_touch_screen(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window_with(cx, &fake, None, None, true);
    live_s1(cx, &view, &fake);
    action(
        cx,
        &view,
        json!({"name": "begin_rename", "host": "local", "session": "s1"}),
        None,
    );
    redraw(cx, &view);
    assert!(focused(cx, &view, "rename-title"));
    action(cx, &view, json!("cancel_rename"), None);
    redraw(cx, &view);
    let window_focused = cx.update(|window, cx| view.read(cx).focus_handle.is_focused(window));
    assert!(window_focused);
}

/// Opening the sheet for another session fills its field again.
#[gpui_kit::test]
fn a_sheet_opened_again_starts_again(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    for title in ["One", "Two"] {
        let row = json!({"kind": "session", "host": "local", "id": title, "title": title});
        action(cx, &view, json!("begin_rename"), Some(row));
        redraw(cx, &view);
        assert_eq!(input_text(cx, &view, "rename-title"), title);
        set_input(cx, &view, "rename-title", "typed");
    }
}

/// A plugin replaces a sheet, and hears of the actions itself.
#[gpui_kit::test]
fn a_plugin_replaces_a_sheet(cx: &mut TestAppContext) {
    ui_of(
        r#"
        local heard = ui.state("heard", "")
        ui.on("action", function(_, event)
          heard.set(`{heard.get()} {event.name}:{event.action.kind}`)
        end)
        ui.replace("RenameSheet", function(p)
          return sheet { id = "mine", dismiss = "cancel_rename", children = {
            text { id = "about", text = `{p.host}/{p.id}{heard.get()}` },
          } }
        end)
        ui.replace("SettingsSheet", function(_, ctx)
          return sheet { id = "my-settings", dismiss = "hide_settings", children = {
            text { id = "size", text = ctx.data.app.settings_info.text_size.text },
          } }
        end)
        "#,
    );
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    live_s1(cx, &view, &fake);
    action(
        cx,
        &view,
        json!({"name": "begin_rename", "host": "ts://far", "session": "s9"}),
        None,
    );
    redraw(cx, &view);
    assert_eq!(sheets(cx, &view), ["mine"]);
    let layout = view.read_with(cx, |v, _| format!("{:?}", v.layout));
    assert!(layout.contains("ts://far/s9 action:begin_rename"));
    cx.simulate_keystrokes("escape");
    answered(cx, &view);
    redraw(cx, &view);
    assert!(sheets(cx, &view).is_empty());
    action(cx, &view, json!("show_settings"), None);
    redraw(cx, &view);
    assert_eq!(sheets(cx, &view), ["my-settings"]);
    let layout = view.read_with(cx, |v, _| format!("{:?}", v.layout));
    assert!(layout.contains("13 pt"));
}

/// An open sheet stays when the plugins load again, and the next action
/// still reaches the new script.
#[gpui_kit::test]
fn a_sheet_stays_when_the_plugins_load_again(cx: &mut TestAppContext) {
    use babysit_app_core::ui::script::{self, Script};
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    action(
        cx,
        &view,
        json!({"name": "begin_rename", "host": "local", "session": "s1"}),
        None,
    );
    redraw(cx, &view);
    let again = Script::load(&[], Some(&script::current()));
    script::install(std::rc::Rc::new(again));
    cx.update(|window, cx| view.update(cx, |v, cx| v.plugins_changed(Vec::new(), window, cx)));
    redraw(cx, &view);
    assert_eq!(sheets(cx, &view), ["rename-sheet"]);
    action(cx, &view, json!("cancel_rename"), None);
    redraw(cx, &view);
    assert!(sheets(cx, &view).is_empty());
}

/// A virtual list's `on_reach_start` runs when its first item is drawn
/// (the transcript's `load_earlier`): through the UI and the
/// header, not the engine's `earlier` row; not again before the engine
/// answers; nothing while the header says there is nothing to load.
#[gpui_kit::test]
fn reaching_the_start_runs_the_lists_action(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    fake.output(&json!({"type": "message_end", "message": {"role": "user",
        "content": [{"type": "text", "text": "hello"}]}}));
    settle(cx, &view, "an item", |v, _| {
        v.list_item_count("transcript") > 0
    });
    // Nothing earlier: nothing runs.
    redraw(cx, &view);
    view.read_with(cx, |v, _| {
        assert!(!v.lists["transcript"].reach_pending);
        assert_eq!(view_notice(v.data()), Value::Null);
    });
    // The header says there is (for a session this window does not show as
    // open, so `load_earlier` fails and says so): drawing the first item
    // runs it, once.
    view.update(cx, |v, cx| {
        v.header.can_load_earlier = true;
        v.header.session = None;
        cx.notify();
    });
    redraw(cx, &view);
    let notice = view_notice(&data(cx, &view))["text"].clone();
    assert_eq!(notice, "load_earlier: no session is open");
    // With the open session: sent to the engine, and not again until it
    // answered.
    view.update(cx, |v, cx| {
        v.header.session = Some(SessionRef::new("local", "s1"));
        cx.notify();
    });
    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.reach_start("transcript", window, cx);
            assert!(v.lists["transcript"].reach_pending);
            v.reach_start("transcript", window, cx);
        })
    });
    settle(cx, &view, "the answer", |v, _| {
        !v.lists["transcript"].reach_pending
    });
    // A list without the action runs nothing.
    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.reach_start("sessions", window, cx);
            assert!(!v.lists["sessions"].reach_pending);
        })
    });
}

/// Opens deck session `id` and makes it live: its composer is enabled.
fn live(cx: &mut VisualTestContext, view: &Entity<WindowView>, fake: &Fake, id: &str) {
    let syncs = || fake.log(|l| l.writes.iter().filter(|w| w["type"] == "get_state").count());
    let before = syncs();
    action(
        cx,
        view,
        json!({"name": "open_session", "host": "local", "session": id}),
        None,
    );
    settle(cx, view, "connecting", |_, _| syncs() > before);
    fake.sync();
    settle(cx, view, "live", |v, _| {
        v.data()["session"]["id"] == id && v.data()["session"]["connected"] == true
    });
    redraw(cx, view);
}

/// The open session's id.
fn shown(cx: &mut VisualTestContext, view: &Entity<WindowView>) -> String {
    data(cx, view)["session"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// `$.actions.go_back.enabled`, what the Back buttons' `disabled` read.
fn can_go_back(cx: &mut VisualTestContext, view: &Entity<WindowView>) -> bool {
    data(cx, view)["actions"]["go_back"]["enabled"] == true
}

/// Sets the `parent` of the fake's row `host`/`id` (before the window
/// opens, or followed by [`Fake::changed`]).
fn set_parent(fake: &Fake, host: &str, id: &str, parent: Option<&str>) {
    for r in fake
        .rows
        .lock()
        .unwrap()
        .iter_mut()
        .filter(|r| r.host == host && r.id == id)
    {
        let mut raw = r.raw.clone();
        raw["parent"] = json!(parent);
        *r = SessionInfo::from_value(raw).unwrap();
    }
}

/// A pi session row `host`/`id` started from `parent`.
fn pi_row(host: &str, id: &str, parent: Option<&str>) -> SessionInfo {
    SessionInfo::from_value(json!({"id": id, "host": host, "parent": parent,
        "state": "running", "started_at": "2020-01-01T00:00:00Z",
        "cmd": ["pi", "--mode", "rpc"]}))
    .unwrap()
}

/// Gives the engine time to act on a key that should do nothing to the
/// open session.
fn idle(cx: &mut VisualTestContext) {
    for _ in 0..10 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    cx.run_until_parked();
}

/// On the Mac Back and Forward go through the sessions shown, as in a
/// browser, whatever their parents: ⌘← / ⌘[ and ⌘→ / ⌘], and the header's
/// buttons. In a text field with text ⌘← and ⌘→ move the caret instead.
#[gpui_kit::test]
fn back_and_forward_through_the_sessions_shown(cx: &mut TestAppContext) {
    let fake = Fake::new();
    fake.rows
        .lock()
        .unwrap()
        .push(pi_row("local", "s3", Some("s2")));
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    let can = |cx: &mut VisualTestContext| {
        let d = data(cx, &view);
        (
            d["actions"]["go_back"]["enabled"] == true,
            d["actions"]["go_forward"]["enabled"] == true,
        )
    };
    let shows = |cx: &mut VisualTestContext, id: &str| {
        settle(cx, &view, id, |v, _| v.data()["session"]["id"] == id);
        redraw(cx, &view);
    };
    assert_eq!(can(cx), (false, false), "no session");
    live(cx, &view, &fake, "s2");
    assert_eq!(can(cx), (false, false), "the first session");
    live(cx, &view, &fake, "s3");
    live(cx, &view, &fake, "s1");
    assert_eq!(can(cx), (true, false));

    // To the session shown before, though s1 has no parent.
    cx.simulate_keystrokes("cmd-left");
    shows(cx, "s3");
    assert_eq!(can(cx), (true, true));
    cx.simulate_keystrokes("cmd-[");
    shows(cx, "s2");
    assert_eq!(can(cx), (false, true));
    cx.simulate_keystrokes("cmd-right");
    shows(cx, "s3");
    cx.simulate_keystrokes("cmd-]");
    shows(cx, "s1");
    assert_eq!(can(cx), (true, false));

    // With text the arrows are the caret's; ⌘[ goes even so.
    set_input(cx, &view, "input", "hello");
    cx.simulate_keystrokes("cmd-left");
    idle(cx);
    assert_eq!(shown(cx, &view), "s1");
    cx.simulate_keystrokes("cmd-[");
    shows(cx, "s3");

    // The buttons' actions; a session opened after Back drops what was
    // ahead.
    action(cx, &view, json!("go_back"), None);
    shows(cx, "s2");
    action(cx, &view, json!("go_forward"), None);
    shows(cx, "s3");
    action(cx, &view, json!("go_back"), None);
    shows(cx, "s2");
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "s1"}),
        None,
    );
    shows(cx, "s1");
    assert_eq!(can(cx), (true, false));

    // A session no longer listed is passed over.
    fake.rows
        .lock()
        .unwrap()
        .retain(|r| !(r.host == "local" && r.id == "s2"));
    fake.changed("local");
    settle(cx, &view, "nothing to go back to", |v, _| {
        v.data()["actions"]["go_back"]["enabled"] == false
    });
    action(cx, &view, json!("go_back"), None);
    idle(cx);
    assert_eq!(shown(cx, &view), "s1");
}

/// Back on a touch screen and its keys (a keyboard on an iPad) in a wide
/// window: ⌘← / ⌘[ show the open session's parent; ⌘↑ / ⌘↓ open the sidebar's row above
/// or below. In a text field with text the ⌘ arrows move the caret
/// instead; ⌘[ still goes. Without a listed parent Back does nothing (the
/// list is beside the session) and is disabled.
#[gpui_kit::test]
fn back_to_the_parent_and_keys(cx: &mut TestAppContext) {
    let fake = Fake::new();
    fake.rows
        .lock()
        .unwrap()
        .push(pi_row("local", "s3", Some("s2")));
    let (view, cx) = open_window_with(cx, &fake, None, None, true);
    cx.update(|_, cx| super::bind_keys(cx));
    assert!(!can_go_back(cx, &view), "no session");
    live(cx, &view, &fake, "s1");
    assert!(!can_go_back(cx, &view), "no parent");
    live(cx, &view, &fake, "s2");
    assert!(!can_go_back(cx, &view), "no parent");
    live(cx, &view, &fake, "s3");
    assert!(can_go_back(cx, &view), "s2 is s3's parent");

    // With text, the ⌘ arrows move the caret and the session stays.
    // (A touch screen focuses no field by itself.)
    cx.update(|window, cx| {
        let input = view.read(cx).inputs["input"].clone();
        input.update(cx, |i, cx| i.focus(window, cx));
    });
    assert!(focused(cx, &view, "input"));
    set_input(cx, &view, "input", "hello");
    let cursor = |cx: &mut VisualTestContext| {
        view.read_with(cx, |v, cx| v.inputs["input"].read(cx).cursor())
    };
    // (GPUI Kit binds the caret keys to ⌘ only on macOS.)
    let mac = cfg!(target_os = "macos");
    cx.simulate_keystrokes("cmd-left");
    idle(cx);
    if mac {
        assert_eq!(cursor(cx), 0);
    }
    cx.simulate_keystrokes("cmd-right");
    idle(cx);
    if mac {
        assert_eq!(cursor(cx), 5);
    }
    cx.simulate_keystrokes("cmd-up");
    cx.simulate_keystrokes("cmd-down");
    idle(cx);
    assert_eq!(shown(cx, &view), "s3");
    assert_eq!(input_text(cx, &view, "input"), "hello");

    // ⌘[ goes even so (and indents nothing): to the parent.
    cx.simulate_keystrokes("cmd-[");
    settle(cx, &view, "back to s2", |v, _| {
        v.data()["session"]["id"] == "s2"
    });
    assert!(!can_go_back(cx, &view));
    // The text stayed with s3 (see `composer_text_is_per_session`).
    assert_eq!(input_text(cx, &view, "input"), "");
    fake.sync();
    settle(cx, &view, "s2 live", |v, _| {
        v.data()["session"]["connected"] == true
    });
    redraw(cx, &view);

    // s2 has no parent: Back does nothing in a wide window.
    cx.simulate_keystrokes("cmd-[");
    action(cx, &view, json!("go_back"), None);
    idle(cx);
    assert_eq!(shown(cx, &view), "s2");

    // ⌘↑ and ⌘↓: the sidebar's rows above and below.
    let rows: Vec<String> = data(cx, &view)["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "session")
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .collect();
    let at = rows.iter().position(|r| r == "s2").unwrap();
    let (above, below) = (rows[at - 1].clone(), rows[at + 1].clone());
    cx.simulate_keystrokes("cmd-up");
    settle(cx, &view, "the row above", |v, _| {
        v.data()["session"]["id"] == above.as_str()
    });
    cx.simulate_keystrokes("cmd-down");
    settle(cx, &view, "s2 again", |v, _| {
        v.data()["session"]["id"] == "s2"
    });
    cx.simulate_keystrokes("cmd-down");
    settle(cx, &view, "the row below", |v, _| {
        v.data()["session"]["id"] == below.as_str()
    });
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "s3"}),
        None,
    );
    settle(cx, &view, "s3", |v, _| v.data()["session"]["id"] == "s3");
    assert_eq!(input_text(cx, &view, "input"), "hello");

    // The button's action does the same as the keys.
    action(cx, &view, json!("go_back"), None);
    settle(cx, &view, "back to s2", |v, _| {
        v.data()["session"]["id"] == "s2"
    });

    // A parent no longer listed is none: Back is disabled.
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "s3"}),
        None,
    );
    settle(cx, &view, "s3", |v, _| v.data()["session"]["id"] == "s3");
    assert!(can_go_back(cx, &view));
    fake.rows
        .lock()
        .unwrap()
        .retain(|r| !(r.host == "local" && r.id == "s2"));
    fake.changed("local");
    settle(cx, &view, "the shorter list", |v, _| {
        !v.header.listed.contains(&SessionRef::new("local", "s2"))
    });
    assert!(!can_go_back(cx, &view));
    action(cx, &view, json!("go_back"), None);
    idle(cx);
    assert_eq!(shown(cx, &view), "s3");

    // A read-only session has no composer: the hidden one gives up focus,
    // so the keys still reach the window.
    let row = data(cx, &view)["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["kind"] == "session" && r["read_only"] == true)
        .cloned()
        .expect("a read-only row");
    let (host, id) = (row["host"].as_str().unwrap(), row["id"].as_str().unwrap());
    set_parent(&fake, host, id, Some("s1"));
    fake.changed(host);
    action(cx, &view, json!("open_session"), Some(row.clone()));
    settle(cx, &view, "the read-only session", |v, _| {
        v.data()["session"]["id"] == row["id"]
    });
    settle(cx, &view, "its parent", |v, _| {
        v.data()["actions"]["go_back"]["enabled"] == true
    });
    redraw(cx, &view);
    assert!(!focused(cx, &view, "input"));
    cx.simulate_keystrokes("cmd-left");
    settle(cx, &view, "back to s1", |v, _| {
        v.data()["session"]["id"] == "s1"
    });
}

/// Back goes to the parent on another host when its own host lists no
/// row with the parent's id, and to the one on its own host when it does
/// (as the sidebar nests it).
#[gpui_kit::test]
fn back_to_a_parent_on_another_host(cx: &mut TestAppContext) {
    let fake = Fake::new();
    {
        let mut rows = fake.rows.lock().unwrap();
        rows.push(pi_row("ts://h2", "lead", None));
        rows.push(pi_row("local", "sub", Some("lead")));
    }
    let (view, cx) = open_window_with(cx, &fake, None, None, true);
    let open_sub = |cx: &mut VisualTestContext| {
        action(
            cx,
            &view,
            json!({"name": "open_session", "host": "local", "session": "sub"}),
            None,
        );
        settle(cx, &view, "sub", |v, _| v.data()["session"]["id"] == "sub");
    };
    open_sub(cx);
    assert!(can_go_back(cx, &view));
    action(cx, &view, json!("go_back"), None);
    settle(cx, &view, "the parent on ts://h2", |v, _| {
        v.data()["session"]["host"] == "ts://h2" && v.data()["session"]["id"] == "lead"
    });
    assert!(!can_go_back(cx, &view), "lead has no parent");

    // A `lead` on its own host comes first.
    fake.rows
        .lock()
        .unwrap()
        .push(pi_row("local", "lead", None));
    fake.changed("local");
    settle(cx, &view, "the local lead", |v, _| {
        v.header.listed.contains(&SessionRef::new("local", "lead"))
    });
    open_sub(cx);
    action(cx, &view, json!("go_back"), None);
    settle(cx, &view, "the parent on its own host", |v, _| {
        v.data()["session"]["host"] == "local" && v.data()["session"]["id"] == "lead"
    });
}

/// Back without a parent shows the session list: a compact window opens
/// its drawer over the session; a wide one shows the list beside the
/// session already, so Back is disabled there and does nothing.
#[gpui_kit::test]
fn back_without_a_parent_shows_the_list(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window_with(cx, &fake, None, None, true);
    view.update(cx, |v, _| v.touch = true);
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(390.), gpui_kit::px(844.)));
    redraw(cx, &view);
    assert!(!can_go_back(cx, &view), "no session: the list shows");
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "s1"}),
        None,
    );
    settle(cx, &view, "s1", |v, _| v.data()["session"]["id"] == "s1");
    redraw(cx, &view);
    // Compact: Back (the compact one, enabled with a session open) shows
    // the list.
    assert!(!can_go_back(cx, &view), "no parent");
    assert_eq!(data(cx, &view)["session"]["open"], true);
    assert!(!view.read_with(cx, |v, _| v.drawer_shown()));
    action(cx, &view, json!("go_back"), None);
    assert!(view.read_with(cx, |v, _| v.drawer_shown()), "the list");
    assert_eq!(shown(cx, &view), "s1", "the session stays open");

    view.update(cx, |v, cx| v.swipe_on_drawer(cx));
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(1024.), gpui_kit::px(768.)));
    redraw(cx, &view);
    assert!(!can_go_back(cx, &view), "wide: the list is beside it");
    action(cx, &view, json!("go_back"), None);
    idle(cx);
    assert_eq!(shown(cx, &view), "s1");
    assert!(!view.read_with(cx, |v, _| v.drawer_shown()));
}

/// The built-in dialog row: a text field per dialog item (prefilled
/// from the item), whose Return and Submit answer with that dialog's text,
/// and a button per select option; the fields go with their items.
#[gpui_kit::test]
fn dialogs_answer_with_their_own_fields(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "s1"}),
        None,
    );
    settle(cx, &view, "connecting", |_, _| {
        fake.log(|l| l.writes.iter().any(|w| w["type"] == "get_state"))
    });
    fake.sync();
    for request in [
        json!({"type": "extension_ui_request", "id": "i1", "method": "input", "title": "Name?"}),
        json!({"type": "extension_ui_request", "id": "e1", "method": "editor", "title": "Notes",
            "prefill": "draft"}),
        json!({"type": "extension_ui_request", "id": "p1", "method": "select", "title": "Env?",
            "options": ["staging", "production"]}),
    ] {
        fake.output(&request);
    }
    settle(cx, &view, "the dialogs", |v, _| {
        let items = v.data()["current"]["items"].as_array();
        items.is_some_and(|i| i.iter().filter(|i| i["kind"] == "request").count() == 3)
    });
    // One per dialog that takes text, once it is drawn.
    redraw(cx, &view);
    view.read_with(cx, |v, _| assert_eq!(v.item_inputs.len(), 2));
    let dialog = |cx: &mut VisualTestContext, id: &str| {
        data(cx, &view)["current"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["request_id"] == id)
            .cloned()
            .unwrap()
    };
    let field = |cx: &mut VisualTestContext, id: &str| {
        let key = crate::interpret::item_key(&dialog(cx, id));
        let element = format!("transcript-{key}-ext-text");
        let state = view.read_with(cx, |v, _| v.item_inputs[&element].state.clone());
        (element, state)
    };
    let (_, editor) = field(cx, "e1");
    assert_eq!(
        cx.update(|_, cx| editor.read(cx).value().to_string()),
        "draft"
    );
    // Return in the input dialog's field sends its text. A click puts
    // focus in it and the composer does not take it back: typing goes in.
    let (element, input) = field(cx, "i1");
    use gpui_kit::Focusable as _;
    cx.update(|window, cx| input.update(cx, |s, cx| s.focus(window, cx)));
    redraw(cx, &view);
    assert!(
        cx.update(|window, cx| input.read(cx).focus_handle(cx).is_focused(window)),
        "the dialog's field keeps focus"
    );
    assert!(!focused(cx, &view, "input"));
    cx.simulate_input("Ada");
    assert_eq!(cx.update(|_, cx| input.read(cx).value().to_string()), "Ada");
    cx.update(|window, cx| view.update(cx, |v, cx| v.submit_item(&element, window, cx)));
    // Submit in the editor dialog sends its own text, not the other's.
    cx.update(|window, cx| editor.update(cx, |s, cx| s.set_value("draft\nmore", window, cx)));
    let e1 = dialog(cx, "e1");
    action(
        cx,
        &view,
        json!({"name": "answer_dialog", "value": "draft\nmore"}),
        Some(e1),
    );
    // A select option's button runs with its choice.
    let choice = dialog(cx, "p1")["choices"][1].clone();
    action(
        cx,
        &view,
        json!({"name": "answer_dialog", "value": "production"}),
        Some(choice),
    );
    settle(cx, &view, "the answers", |_, _| {
        fake.log(|l| {
            l.writes
                .iter()
                .filter(|w| w["type"] == "extension_ui_response")
                .count()
                == 3
        })
    });
    let answers: Vec<Value> = fake.log(|l| {
        l.writes
            .iter()
            .filter(|w| w["type"] == "extension_ui_response")
            .cloned()
            .collect()
    });
    assert_eq!(
        answers,
        [
            json!({"type": "extension_ui_response", "id": "i1", "value": "Ada"}),
            json!({"type": "extension_ui_response", "id": "e1", "value": "draft\nmore"}),
            json!({"type": "extension_ui_response", "id": "p1", "value": "production"}),
        ]
    );
    settle(cx, &view, "answered", |v, _| {
        v.data()["session"]["needs_attention"] == false
    });
    // A hot reload changes what Return in a field there already does (its
    // text stays).
    fake.output(
        &json!({"type": "extension_ui_request", "id": "i2", "method": "input", "title": "Again?"}),
    );
    settle(cx, &view, "the new dialog", |v, _| {
        let items = v.data()["current"]["items"].as_array();
        items.is_some_and(|i| i.iter().any(|i| i["request_id"] == "i2"))
    });
    redraw(cx, &view);
    let (element, again) = field(cx, "i2");
    cx.update(|window, cx| again.update(cx, |s, cx| s.set_value("kept", window, cx)));
    use babysit_app_core::ui::script::{self, Plugin, Script};
    let plugin = Plugin::new(
        "mine.luau",
        r#"local ui = require("babysit/ui")
        ui.replace("DialogRow", function()
            return textarea { id = "ext-text", on_submit = function(app)
                app.answer_dialog { cancelled = true }
            end }
        end)"#,
    );
    script::install(std::rc::Rc::new(Script::load(&[plugin], None)));
    cx.update(|window, cx| view.update(cx, |v, cx| v.submit_item(&element, window, cx)));
    assert_eq!(
        cx.update(|_, cx| again.read(cx).value().to_string()),
        "kept"
    );
    settle(cx, &view, "the reloaded submit", |_, _| {
        fake.log(|l| {
            l.writes.iter().any(|w| {
                *w == json!({"type": "extension_ui_response", "id": "i2", "cancelled": true})
            })
        })
    });
    // Another session: its items, and their fields, go.
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "s2"}),
        None,
    );
    settle(cx, &view, "no fields", |v, _| {
        v.data()["session"]["id"] == "s2" && v.item_inputs.is_empty()
    });
}

/// A read-only pi session looks like a deck session with the same
/// transcript: the header, the transcript, the extension widgets and the
/// status line have the same data and are drawn in the same places. Only
/// the composer row is a note instead, drawn over the composer's room.
/// (A dialog's answer controls, which write, are not compared: a
/// read-only session shows what the dialog offers instead.)
#[gpui_kit::test]
fn a_read_only_session_looks_like_a_deck_session(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    let fake = Fake::new();
    {
        // A subagent with the deck session's title. It runs behind a
        // shell, so the app only reads it.
        let mut rows = fake.rows.lock().unwrap();
        rows.push(
            SessionInfo::from_value(json!({"id": "sub1", "host": "local",
                "parent": "lead", "title": "Same", "state": "running",
                "started_at": "2020-01-01T00:00:00Z",
                "cmd": ["sh", "-c", "exec pi --mode rpc"]}))
            .unwrap(),
        );
        let s1 = rows.iter_mut().find(|r| r.id == "s1").unwrap();
        let mut raw = s1.raw.clone();
        raw["title"] = json!("Same");
        *s1 = SessionInfo::from_value(raw).unwrap();
    }
    let (view, cx) = open_window(cx, &fake, None);
    action(
        cx,
        &view,
        json!({"name": "set_filter", "field": "kinds", "value": "deck,pi_rpc"}),
        None,
    );
    // The same output; the responses answer the deck driver's commands
    // (its ids) or the subagent's parent.
    let print = |fake: &Fake, ids: Option<(Value, Value)>| {
        let (state_id, stats_id) = ids.unwrap_or((json!("parent-1"), json!("parent-2")));
        for line in [
            json!({"type": "message_end", "message": {"role": "user",
                "content": [{"type": "text", "text": "hello"}]}}),
            json!({"type": "message_end", "message": {"role": "assistant",
                "content": [{"type": "text", "text": "hi there"}], "stopReason": "stop",
                "model": "claude-x", "provider": "anthropic",
                "usage": {"input": 10, "output": 20, "cacheRead": 50_000, "cacheWrite": 100}}}),
            json!({"type": "extension_ui_request", "id": "w1", "method": "setWidget",
                "widgetKey": "a", "widgetLines": ["widget above"]}),
            json!({"type": "extension_ui_request", "id": "w2", "method": "setWidget",
                "widgetKey": "b", "widgetLines": ["below 1", "below 2"],
                "widgetPlacement": "belowEditor"}),
            json!({"type": "extension_ui_request", "id": "w3", "method": "setStatus",
                "statusKey": "s", "statusText": "status text"}),
            json!({"type": "response", "command": "get_state", "id": state_id, "success": true,
                "data": {"model": {"id": "claude-x", "provider": "anthropic", "reasoning": true,
                    "contextWindow": 200_000}, "thinkingLevel": "high", "isStreaming": false}}),
            json!({"type": "response", "command": "get_session_stats", "id": stats_id,
                "success": true, "data": {"tokens": {"input": 10, "output": 20,
                    "cacheRead": 50_000, "cacheWrite": 100}, "cost": 0.25,
                    "contextUsage": {"contextWindow": 200_000, "percent": 25.07}}}),
        ] {
            fake.output(&line);
        }
    };
    let ready = |v: &WindowView, _: &App| {
        v.data()["current"]["footer"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("25.1%/200k"))
            && v.data()["current"]["items"]
                .as_array()
                .is_some_and(|i| i.iter().any(|i| i["kind"] == "assistant"))
    };
    // Where the window draws the parts of the view (containers are found by
    // node id), and the transcript items by kind, in order.
    type Drawn = Vec<(String, Option<gpui_kit::Bounds<gpui_kit::Pixels>>)>;
    let drawn = |cx: &mut VisualTestContext| -> Drawn {
        redraw(cx, &view);
        let d = data(cx, &view);
        let mut ids: Vec<(String, String)> = [
            "header",
            "header-titles",
            "transcript-area",
            "composer-area",
            "composer",
            "read-only-note",
            "status-line",
        ]
        .iter()
        .map(|id| (id.to_string(), id.to_string()))
        .collect();
        for item in d["current"]["items"].as_array().unwrap() {
            let (kind, key) = (item["kind"].as_str().unwrap(), &item["key"]);
            ids.push((kind.to_owned(), format!("transcript-{key}-{kind}")));
        }
        cx.update(|window, _| {
            ids.into_iter()
                .map(|(name, id)| {
                    let b = find(window, &[], &id.into()).map(|e| e.bounds());
                    (name, b)
                })
                .collect()
        })
    };

    live_s1(cx, &view, &fake);
    let id_of = |ty: &str| {
        fake.log(|l| {
            l.writes
                .iter()
                .rev()
                .find(|w| w["type"] == ty)
                .map(|w| w["id"].clone())
                .unwrap()
        })
    };
    print(
        &fake,
        Some((id_of("get_state"), id_of("get_session_stats"))),
    );
    settle(cx, &view, "the deck session's output", ready);
    let deck = drawn(cx);
    let deck_data = data(cx, &view);

    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "sub1"}),
        None,
    );
    settle(cx, &view, "the subagent", |v, _| {
        v.data()["session"]["id"] == "sub1" && v.data()["session"]["status"] == "live"
    });
    print(&fake, None);
    settle(cx, &view, "the subagent's output", ready);
    let sub = drawn(cx);
    let sub_data = data(cx, &view);

    // The same data for the header and the footer.
    for key in [
        "/session/kind_label",
        "/session/status_text",
        "/session/label",
        "/session/title",
        "/session/host_label",
        "/current/stats",
        "/current/footer",
        "/current/extension",
        "/current/streaming",
        "/current/queue",
    ] {
        assert_eq!(deck_data.pointer(key), sub_data.pointer(key), "{key}");
    }
    assert_eq!(
        sub_data["current"]["stats"]["line"],
        "$0.250 25.1%/200k (auto)  anthropic/claude-x • high"
    );
    assert_eq!(
        sub_data["current"]["pi"]["extension"]["widgets_above_text"],
        "widget above"
    );

    // Everything is in the same place; the note is where the composer row
    // was, and as high.
    let at = |all: &Drawn, name: &str| {
        all.iter()
            .find(|(n, _)| n == name)
            .and_then(|(_, b)| *b)
            .unwrap_or_else(|| panic!("{name} is not drawn: {all:#?}"))
    };
    assert_eq!(at(&deck, "composer"), at(&sub, "read-only-note"));
    let same = |all: &Drawn| {
        all.iter()
            .filter(|(n, _)| n != "composer" && n != "read-only-note")
            .cloned()
            .collect::<Vec<_>>()
    };
    assert!(same(&deck).iter().all(|(_, b)| b.is_some()), "{deck:#?}");
    assert_eq!(same(&deck), same(&sub));
    assert!(deck.iter().any(|(n, _)| n == "assistant"));
}

/// The built-in UI with `plugin` over it, installed on this thread.
fn ui_of(plugin: &str) {
    use babysit_app_core::ui::script::{Plugin, Script, install};
    let script = Script::load(
        &[Plugin::new(
            "test.luau",
            &format!("local ui = require('babysit/ui') {plugin}"),
        )],
        None,
    );
    assert_eq!(script.problems(), []);
    install(std::rc::Rc::new(script));
}

/// A window without an engine, with the plugins installed.
fn bare_window(cx: &mut TestAppContext) -> (Entity<WindowView>, &mut VisualTestContext) {
    cx.update(gpui_kit::init);
    cx.add_window_view(|window, cx| WindowView::new(None, window, cx))
}

/// Applies engine events as if they came from the engine.
fn events(
    cx: &mut VisualTestContext,
    view: &Entity<WindowView>,
    events: Vec<babysit_app_core::engine::Event>,
) {
    cx.update(|window, cx| view.update(cx, |v, cx| v.apply_events(events, window, cx)));
}

fn snapshot(mut data: Value, session: &str) -> babysit_app_core::engine::Event {
    // As the engine's: each list of a session's output has its count.
    for key in ["current", "log"] {
        if let Some(Value::Object(of)) = data.get_mut(key) {
            of.entry("prepended").or_insert(json!(0));
        }
    }
    let header = babysit_app_core::engine::SessionHeader {
        session: Some(SessionRef::new("local", session)),
        ..Default::default()
    };
    babysit_app_core::engine::Event::Snapshot {
        rev: 1,
        data,
        header,
        actors: Vec::new(),
    }
}

fn patch(
    ops: Vec<babysit_app_core::engine::Op>,
    session: &str,
    prepended: i64,
) -> babysit_app_core::engine::Event {
    let ops = prepended_too(ops, "/current", prepended);
    let header = babysit_app_core::engine::SessionHeader {
        session: Some(SessionRef::new("local", session)),
        prepended,
        ..Default::default()
    };
    babysit_app_core::engine::Event::Patch {
        rev: 2,
        ops,
        header,
        actors: Vec::new(),
    }
}

/// `ops`, with the count beside the list of `of` when they change it.
fn prepended_too(
    mut ops: Vec<babysit_app_core::engine::Op>,
    of: &str,
    prepended: i64,
) -> Vec<babysit_app_core::engine::Op> {
    use babysit_app_core::engine::Op;
    if ops
        .iter()
        .any(|o| matches!(o, Op::Splice { path, .. } if path.starts_with(of)))
    {
        ops.push(Op::Set {
            path: format!("{of}/prepended"),
            value: json!(prepended),
        });
    }
    ops
}

fn splice(
    path: &str,
    start: usize,
    delete: usize,
    insert: Vec<Value>,
) -> babysit_app_core::engine::Op {
    babysit_app_core::engine::Op::Splice {
        path: path.into(),
        start,
        delete,
        insert,
    }
}

fn rows(keys: std::ops::Range<u64>, text: &str) -> Vec<Value> {
    keys.map(|k| json!({"key": k, "kind": "raw", "text": format!("{text}{k}")}))
        .collect()
}

fn scroll(cx: &mut VisualTestContext, view: &Entity<WindowView>, list: &str, ix: usize, y: f32) {
    view.read_with(cx, |v, _| {
        v.lists[list].state.scroll_to(gpui_kit::ListOffset {
            item_ix: ix,
            offset_in_item: gpui_kit::px(y),
        })
    });
}

fn scroll_top(cx: &mut VisualTestContext, view: &Entity<WindowView>, list: &str) -> (usize, f32) {
    view.read_with(cx, |v, _| {
        let top = v.lists[list].state.logical_scroll_top();
        (top.item_ix, f32::from(top.offset_in_item))
    })
}

/// The transcript keeps showing what it showed while items come and go
/// around it; earlier output loaded above keeps the reading position
/// (`$.current.prepended`), also on the `earlier` row, which stays first.
#[gpui_kit::test]
fn the_transcript_keeps_its_position(cx: &mut TestAppContext) {
    let (view, cx) = bare_window(cx);
    let earlier = |loading: bool| json!({"key": "earlier", "kind": "earlier", "loading": loading});
    let mut items = vec![earlier(true)];
    items.extend(rows(0..300, "t"));
    events(
        cx,
        &view,
        vec![snapshot(
            json!({"sessions": [], "current": {"items": items}}),
            "s1",
        )],
    );
    // An item below goes (an info notice replaced): nothing moves.
    scroll(cx, &view, "transcript", 100, 3.);
    events(
        cx,
        &view,
        vec![patch(
            vec![splice("/current/items", 250, 1, vec![])],
            "s1",
            0,
        )],
    );
    assert_eq!(scroll_top(cx, &view, "transcript"), (100, 3.));
    assert_eq!(
        view.read_with(cx, |v, _| v.list_item_count("transcript")),
        300
    );

    // Earlier output: five items below the `earlier` row.
    let mut loaded = vec![earlier(false)];
    loaded.extend(rows(1000..1005, "e"));
    events(
        cx,
        &view,
        vec![patch(
            vec![splice("/current/items", 0, 1, loaded.clone())],
            "s1",
            5,
        )],
    );
    assert_eq!(scroll_top(cx, &view, "transcript"), (105, 3.));
    // Shown from the `earlier` row: at the item that was below it (moved
    // up by the part of the row shown once drawn, see
    // `earlier_output_loaded_from_the_earlier_row_keeps_the_item_below_in_place`).
    scroll(cx, &view, "transcript", 0, 7.);
    let mut more = vec![earlier(false)];
    more.extend(rows(2000..2003, "e"));
    events(
        cx,
        &view,
        vec![patch(vec![splice("/current/items", 0, 1, more)], "s1", 8)],
    );
    assert_eq!(scroll_top(cx, &view, "transcript"), (4, 0.));
    view.read_with(cx, |v, _| {
        assert_eq!(v.list_item_count("transcript"), 308);
        assert_eq!(
            *v.lists["transcript"].items,
            *v.data()["current"]["items"].as_array().unwrap()
        );
    });
}

/// Earlier output loaded while the transcript shows its `earlier` row (a
/// fast scroll up reaches it before the load ends) shows the item that was
/// below the row at the top: it moves up by the part of the row that was
/// shown, whatever the height of the items loaded above it. The last
/// loaded item put where the row was moved the text being read down by
/// that item's height (a tall image or reply moved it by a screen).
#[gpui_kit::test]
fn earlier_output_loaded_from_the_earlier_row_keeps_the_item_below_in_place(
    cx: &mut TestAppContext,
) {
    let (view, cx) = bare_window(cx);
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(1024.), gpui_kit::px(768.)));
    let earlier = json!({"key": "earlier", "kind": "earlier", "loading": false});
    let reply = |k: u64, words: usize| {
        json!({"key": k, "kind": "assistant", "has_content": true,
               "text": format!("reply {k}: {}", "lorem ipsum dolor sit amet ".repeat(words))})
    };
    let mut items = vec![earlier.clone()];
    items.extend((100..120).map(|k| reply(k, 20)));
    events(
        cx,
        &view,
        vec![snapshot(
            json!({"sessions": [], "session": {"id": "s1", "show_transcript": true},
                   "current": {"items": items}}),
            "s1",
        )],
    );
    scroll(cx, &view, "transcript", 0, 7.);
    redraw(cx, &view);
    let state = view.read_with(cx, |v, _| v.lists["transcript"].state.clone());
    let row = state.bounds_for_item(0).expect("the earlier row is drawn");
    let below = state.bounds_for_item(1).expect("the item below is drawn");
    // Three items, the last one far taller than the row.
    let mut loaded = vec![earlier];
    loaded.extend([reply(1, 5), reply(2, 5), reply(3, 300)]);
    events(
        cx,
        &view,
        vec![patch(vec![splice("/current/items", 0, 1, loaded)], "s1", 3)],
    );
    redraw(cx, &view);
    assert_eq!(state.logical_scroll_top().item_ix, 4, "at the item below");
    let tall = state.bounds_for_item(3);
    assert!(tall.is_none(), "the loaded items are above: {tall:?}");
    // It moved up by the part of the row that was shown, not down by the
    // tall item's height.
    let now = state.bounds_for_item(4).expect("drawn").origin.y;
    assert_eq!(below.origin.y - now, row.size.height - gpui_kit::px(7.));
}

/// A wheel event that comes after earlier output was loaded and before the
/// list is drawn again scrolls from the position kept on the old items, not
/// from where the list was last drawn, and not across the loaded items
/// before they are measured: from the very top it went back to the
/// `earlier` row, which loaded earlier output again, and again, while the
/// trackpad kept sending events (patches/gpui).
#[gpui_kit::test]
fn a_wheel_event_before_the_next_frame_scrolls_from_the_kept_position(cx: &mut TestAppContext) {
    let (view, cx) = bare_window(cx);
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(1024.), gpui_kit::px(768.)));
    let earlier = json!({"key": "earlier", "kind": "earlier", "loading": false});
    let reply = |k: u64| {
        json!({"key": k, "kind": "assistant", "has_content": true,
               "text": format!("reply {k}: {}", "lorem ipsum dolor sit amet ".repeat(20))})
    };
    let mut items = vec![earlier.clone()];
    items.extend((100..120).map(reply));
    events(
        cx,
        &view,
        vec![snapshot(
            json!({"sessions": [], "session": {"id": "s1", "show_transcript": true},
                   "current": {"items": items}}),
            "s1",
        )],
    );
    scroll(cx, &view, "transcript", 0, 0.);
    redraw(cx, &view);
    let state = view.read_with(cx, |v, _| v.lists["transcript"].state.clone());
    let b = state.bounds_for_item(1).expect("drawn");
    // Earlier output loaded at the very top, then the trackpad's next event
    // before a frame.
    let mut loaded = vec![earlier];
    loaded.extend((1..4).map(reply));
    let load = patch(vec![splice("/current/items", 0, 1, loaded)], "s1", 3);
    cx.update(|window, cx| {
        view.update(cx, |v, cx| v.apply_events(vec![load], window, cx));
        assert_eq!(state.logical_scroll_top().item_ix, 4);
        window.dispatch_event(
            gpui_kit::PlatformInput::Scroll(gpui_kit::ScrollEvent {
                position: b.center(),
                delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(
                    gpui_kit::px(0.),
                    gpui_kit::px(10.),
                )),
                ..Default::default()
            }),
            cx,
        );
    });
    redraw(cx, &view);
    // Not back on the `earlier` row: the loaded items above were not
    // measured yet, so it stayed at the kept position.
    assert_eq!(scroll_top(cx, &view, "transcript"), (4, 0.));
    // Drawn (they are measured now), the next event scrolls into them.
    cx.simulate_event(gpui_kit::ScrollEvent {
        position: b.center(),
        delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(10.))),
        ..Default::default()
    });
    redraw(cx, &view);
    assert_eq!(
        scroll_top(cx, &view, "transcript").0,
        3,
        "in the last loaded item"
    );
}

/// A process's Log view keeps its reading position when earlier output
/// loads above it (`$.log.prepended`, the header's list being the log's);
/// the transcript list does not move for it.
#[gpui_kit::test]
fn the_log_keeps_its_position(cx: &mut TestAppContext) {
    let (view, cx) = bare_window(cx);
    let earlier = json!({"key": "log_earlier", "kind": "log_earlier", "loading": false,
        "more": true, "kept_all": false});
    let mut lines = vec![earlier.clone()];
    lines.extend(rows(100..400, "l"));
    let data = json!({"sessions": [], "current": {"items": rows(0..300, "t")},
        "log": {"lines": lines}});
    events(cx, &view, vec![snapshot(data, "p1")]);
    let log_patch = |ops, prepended| {
        let header = babysit_app_core::engine::SessionHeader {
            session: Some(SessionRef::new("local", "p1")),
            log_view: true,
            prepended,
            ..Default::default()
        };
        babysit_app_core::engine::Event::Patch {
            rev: 2,
            ops: prepended_too(ops, "/log", prepended),
            header,
            actors: Vec::new(),
        }
    };
    // The header says the log is shown, before anything loads.
    events(cx, &view, vec![log_patch(vec![], 0)]);
    scroll(cx, &view, "log", 50, 2.);
    scroll(cx, &view, "transcript", 100, 3.);
    let mut loaded = vec![earlier];
    loaded.extend(rows(0..7, "e"));
    events(
        cx,
        &view,
        vec![log_patch(vec![splice("/log/lines", 0, 1, loaded)], 7)],
    );
    assert_eq!(scroll_top(cx, &view, "log"), (57, 2.));
    assert_eq!(scroll_top(cx, &view, "transcript"), (100, 3.));
}

/// Another session's lists start anew (the transcript at its end, a log
/// that lost its lines too); the sidebar keeps its place.
#[gpui_kit::test]
fn another_session_starts_its_lists_anew(cx: &mut TestAppContext) {
    let (view, cx) = bare_window(cx);
    let data = json!({"sessions": rows(0..300, "s"), "current": {"items": rows(0..300, "a")},
        "log": {"lines": rows(0..300, "l")}});
    events(cx, &view, vec![snapshot(data, "s1")]);
    scroll(cx, &view, "sessions", 50, 2.);
    scroll(cx, &view, "transcript", 100, 3.);
    scroll(cx, &view, "log", 20, 1.);
    let mut selected = rows(3..4, "s");
    selected[0]["selected"] = json!(true);
    events(
        cx,
        &view,
        vec![patch(
            vec![
                splice("/sessions", 3, 1, selected),
                // The other session's items have the same keys.
                splice("/current/items", 0, 300, rows(0..300, "b")),
                splice("/log/lines", 0, 300, rows(1000..1300, "m")),
            ],
            "s2",
            0,
        )],
    );
    assert_eq!(scroll_top(cx, &view, "sessions"), (50, 2.));
    assert_eq!(scroll_top(cx, &view, "transcript"), (300, 0.));
    assert_eq!(scroll_top(cx, &view, "log"), (300, 0.));
}

/// A batch with a patch that does not apply and later ones: the lists
/// follow the data (and the window subscribes again for a snapshot).
#[gpui_kit::test]
fn lists_follow_the_data_after_a_bad_patch_in_a_batch(cx: &mut TestAppContext) {
    let (view, cx) = bare_window(cx);
    events(
        cx,
        &view,
        vec![snapshot(json!({"sessions": rows(0..3, "s")}), "s1")],
    );
    events(
        cx,
        &view,
        vec![
            patch(vec![splice("/sessions", 7, 1, vec![])], "s1", 0),
            patch(vec![splice("/sessions", 3, 0, rows(3..5, "s"))], "s1", 0),
        ],
    );
    view.read_with(cx, |v, _| {
        let data = v.data()["sessions"].as_array().unwrap().clone();
        assert_eq!(data.len(), 5);
        assert_eq!(*v.lists["sessions"].items, data);
        assert_eq!(v.list_item_count("sessions"), 5);
    });
}

/// A virtual list's `padding` is above its first item and below its last;
/// `gap` is between items.
#[gpui_kit::test]
fn a_virtual_list_is_padded_at_both_ends(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    ui_of(
        r#"ui.replace("App", function(_, ctx)
            return column { id = "root", grow = true, children = {
                virtual_list { id = "list", items = ctx.data.sessions, follow_tail = true, padding = 16, gap = 12 },
            } }
        end)
        ui.replace("RawRow", function(item)
            return column { id = "row", children = { text { id = "t", text = item.text } } }
        end)"#,
    );
    let (view, cx) = bare_window(cx);
    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.show_data(
                json!({"sessions": rows(0..200, "r")}),
                Default::default(),
                window,
                cx,
            )
        })
    });
    redraw(cx, &view);
    let row = |cx: &mut VisualTestContext, key: u64| {
        cx.update(|window, _| {
            find(window, &[], &format!("list-{key}-row").into())
                .unwrap_or_else(|| panic!("row {key} is drawn"))
                .bounds()
        })
    };
    let viewport = |cx: &mut VisualTestContext| {
        view.read_with(cx, |v, _| v.lists["list"].state.viewport_bounds())
    };
    // Following its tail: at the end.
    let (last, before) = (row(cx, 199), row(cx, 198));
    assert!(viewport(cx).size.height > gpui_kit::px(100.));
    assert_eq!(viewport(cx).bottom() - last.bottom(), gpui_kit::px(16.));
    assert_eq!(last.top() - before.bottom(), gpui_kit::px(12.));
    // At the start.
    scroll(cx, &view, "list", 0, 0.);
    redraw(cx, &view);
    assert_eq!(row(cx, 0).top() - viewport(cx).top(), gpui_kit::px(16.));
    assert_eq!(row(cx, 1).top() - row(cx, 0).bottom(), gpui_kit::px(12.));
}

/// A list that follows its tail shows a button to its end while it is
/// scrolled away from it; the button scrolls it there, following again.
#[gpui_kit::test]
fn a_scrolled_back_list_jumps_to_its_end(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    ui_of(
        r#"ui.replace("App", function(_, ctx)
            return column { id = "root", grow = true, children = {
                virtual_list { id = "list", items = ctx.data.sessions, follow_tail = true },
            } }
        end)
        ui.replace("RawRow", function(item)
            return column { id = "row", children = { text { id = "t", text = item.text } } }
        end)"#,
    );
    let (view, cx) = bare_window(cx);
    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.show_data(
                json!({"sessions": rows(0..200, "r")}),
                Default::default(),
                window,
                cx,
            )
        })
    });
    redraw(cx, &view);
    let button = |cx: &mut VisualTestContext| {
        cx.update(|window, _| find(window, &[], &"list-jump-to-end".into()).map(|b| b.bounds()))
    };
    let following = |cx: &mut VisualTestContext| {
        view.read_with(cx, |v, _| v.lists["list"].state.is_following_tail())
    };
    // At the end: no button.
    assert!(button(cx).is_none());
    scroll(cx, &view, "list", 0, 0.);
    redraw(cx, &view);
    assert!(!following(cx));
    let b = button(cx).expect("the button shows away from the end");
    cx.simulate_click(b.center(), gpui_kit::Modifiers::none());
    redraw(cx, &view);
    assert!(following(cx));
    assert!(button(cx).is_none());
}

/// A plugin's `JumpToEnd` takes the place of the built-in one: another
/// control, also at the end, whose handler scrolls the list named.
#[gpui_kit::test]
fn a_plugin_replaces_the_button_to_a_lists_end(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    ui_of(
        r#"ui.replace("App", function(_, ctx)
            return column { id = "root", grow = true, children = {
                virtual_list { id = "list", items = ctx.data.sessions, follow_tail = true },
                virtual_list { id = "top", items = ctx.data.sessions, follow_tail = false },
            } }
        end)
        ui.replace("RawRow", function(item)
            return column { id = "row", children = { text { id = "t", text = item.text } } }
        end)
        ui.replace("JumpToEnd", function(p)
            return row { id = "over", overlay = true, children = {
                button {
                    id = if p.at_end then "there" else "latest",
                    label = "Latest",
                    on_press = function(app)
                        app.scroll_to_end { list = p.list }
                        app.scroll_to_end { list = "top" }
                    end,
                },
            } }
        end)"#,
    );
    let (view, cx) = bare_window(cx);
    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.show_data(
                json!({"sessions": rows(0..200, "r")}),
                Default::default(),
                window,
                cx,
            )
        })
    });
    redraw(cx, &view);
    let drawn = |cx: &mut VisualTestContext, id: &'static str| {
        cx.update(|window, _| find(window, &[], &id.into()).map(|b| b.bounds()))
    };
    assert!(drawn(cx, "list-there").is_some());
    assert!(drawn(cx, "top-there").is_none() && drawn(cx, "top-latest").is_none());
    scroll(cx, &view, "list", 0, 0.);
    redraw(cx, &view);
    assert!(drawn(cx, "list-jump-to-end").is_none());
    let b = drawn(cx, "list-latest").expect("the plugin's button");
    cx.simulate_click(b.center(), gpui_kit::Modifiers::none());
    redraw(cx, &view);
    view.read_with(cx, |v, _| {
        assert!(v.lists["list"].state.is_following_tail());
        let top = &v.lists["top"].state;
        assert!(!top.is_following_tail(), "it does not follow its end");
        assert!(top.logical_scroll_top().item_ix > 0, "it went there");
    });
    assert!(drawn(cx, "list-there").is_some());
}

/// The button to a list's end is where it was, and as large: 16 pt from
/// the corner, 32 pt, and 40 on a touch screen.
#[gpui_kit::test]
fn the_button_to_a_lists_end_is_in_its_corner(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    ui_of(
        r#"ui.replace("App", function(_, ctx)
            return column { id = "root", grow = true, children = {
                virtual_list { id = "list", items = ctx.data.sessions, follow_tail = true },
            } }
        end)"#,
    );
    let (view, cx) = bare_window(cx);
    for (touch, size) in [(false, 32.), (true, 40.)] {
        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.touch = touch;
                v.show_data(
                    json!({"sessions": rows(0..200, "r")}),
                    Default::default(),
                    window,
                    cx,
                )
            })
        });
        redraw(cx, &view);
        scroll(cx, &view, "list", 0, 0.);
        redraw(cx, &view);
        let b = cx.update(|window, _| {
            find(window, &[], &"list-jump-to-end".into())
                .expect("it shows")
                .bounds()
        });
        let list = view.read_with(cx, |v, _| v.lists["list"].state.viewport_bounds());
        assert_eq!(b.size, gpui_kit::size(px(size), px(size)));
        assert_eq!(list.right() - b.right(), px(16.));
        assert_eq!(list.bottom() - b.bottom(), px(16.));
    }
}

/// The menu of an image is `DownloadMenu`'s: the built-in entry saves that
/// image, a plugin changes the entries or leaves the menu out.
#[gpui_kit::test]
fn a_plugin_replaces_the_download_menu(cx: &mut TestAppContext) {
    use super::Download;
    let image = |byte: u8| {
        let image = gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Png, vec![byte]);
        Picture::new("image/png", Some((40., 20.)), std::sync::Arc::new(image))
    };
    let (first, second) = (image(1), image(2));
    let labels = |v: &WindowView| -> Vec<String> {
        v.context_menu
            .iter()
            .flat_map(|m| &m.entries)
            .filter_map(|e| e.label.clone())
            .collect()
    };
    let (view, cx) = bare_window(cx);
    let open = |cx: &mut VisualTestContext, picture: &Picture| {
        view.update(cx, |v, cx| {
            v.context_menu = None;
            v.open_download_menu(Default::default(), Download::Image(picture.clone()), cx);
        });
    };
    open(cx, &first);
    view.read_with(cx, |v, _| {
        assert_eq!(
            labels(v),
            ["Download"],
            "{:?}",
            babysit_app_core::ui::script::current().problems()
        );
        let action = v.context_menu.as_ref().unwrap().entries[0].action.as_ref();
        let action = serde_json::to_value(action).unwrap();
        assert_eq!(action, json!({"name": "download", "image": first}));
    });
    ui_of(
        r#"ui.replace("DownloadMenu", function(p, ctx, original)
            if p.image then
                return p.image.width == 40 and { {
                    label = `Open {p.image.type}`,
                    on_press = function(app) app.open_image(p.image) end,
                } }
            end
            local all = original()
            all[1].label = "Save"
            table.insert(all, { label = "Copy Path", on_press = function(app)
                app.copy_text { text = p.file }
            end })
            return all
        end)"#,
    );
    open(cx, &second);
    view.read_with(cx, |v, _| assert_eq!(labels(v), ["Open image/png"]));
    let wide = Picture::new("image/png", Some((80., 20.)), second.data().clone());
    open(cx, &wide);
    view.read_with(cx, |v, _| assert!(v.context_menu.is_none(), "no menu"));
    view.update(cx, |v, cx| {
        let file = Download::File {
            session: SessionRef::new("local", "s1"),
            path: "a.txt".into(),
            cwd: None,
        };
        v.open_download_menu(Default::default(), file, cx);
        assert_eq!(labels(v), ["Save", "Copy Path"]);
        // Its path is one of the session shown.
        v.sync_lists(&[], true, true);
        assert!(v.context_menu.is_none());
    });
}

/// On a touch screen `attach_files` asks where from with the entries of
/// `AttachMenu`, which a plugin replaces; elsewhere the picker opens.
#[gpui_kit::test]
fn a_plugin_replaces_the_attach_menu(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    let attach = json!({"name": "attach_files", "value": "input"});
    let entries = |cx: &mut VisualTestContext| {
        view.read_with(cx, |v, _| {
            let menu = v.context_menu.as_ref().expect("the menu");
            menu.entries
                .iter()
                .map(|e| serde_json::to_value(e).unwrap())
                .map(|e| (e["label"].clone(), e["action"].clone()))
                .collect::<Vec<_>>()
        })
    };
    view.update(cx, |v, cx| {
        v.touch = true;
        v.compose();
        cx.notify();
    });
    redraw(cx, &view);
    action(cx, &view, attach.clone(), None);
    let from = |from: &str| json!({"name": "attach_files", "value": "input", "from": from});
    assert_eq!(
        entries(cx),
        [
            (json!("Photo Library"), from("photos")),
            (json!("Files"), from("files"))
        ]
    );
    assert!(!cx.did_prompt_for_paths());
    view.update(cx, |v, cx| v.close_context_menu(cx));
    // A source named opens its picker at once.
    action(cx, &view, from("files"), None);
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|_| None);

    ui_of(
        r#"ui.replace("AttachMenu", function(p)
            return { { label = "Notes", on_press = function(app) end } }
        end)"#,
    );
    redraw(cx, &view);
    action(cx, &view, attach, None);
    let entries = entries(cx);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, "Notes");
}

/// A second Return before the engine answered sends nothing more, and
/// text typed after Return stays once the prompt is written.
#[gpui_kit::test]
fn a_prompt_is_sent_once_and_text_typed_after_it_stays(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    let prompts = || {
        fake.log(|l| {
            l.writes
                .iter()
                .filter(|w| w["type"] == "prompt")
                .map(|w| w["message"].as_str().unwrap_or_default().to_owned())
                .collect::<Vec<_>>()
        })
    };
    let answered = |v: &WindowView, _: &App| v.prompts_in_flight.is_empty();
    // Return twice (or Return and Send) before the answer.
    set_input(cx, &view, "input", "hello");
    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.submit("input", window, cx);
            v.submit("input", window, cx);
        })
    });
    action(
        cx,
        &view,
        json!({"name": "send_prompt", "input": "input"}),
        None,
    );
    settle(cx, &view, "the answer", answered);
    assert_eq!(input_text(cx, &view, "input"), "");
    settle(cx, &view, "the prompt", |_, _| !prompts().is_empty());
    assert_eq!(prompts(), ["hello"]);

    // The next message typed while the prompt is written stays.
    set_input(cx, &view, "input", "steer left");
    cx.update(|window, cx| view.update(cx, |v, cx| v.submit("input", window, cx)));
    set_input(cx, &view, "input", "steer left\nand then right");
    settle(cx, &view, "the answer", answered);
    assert_eq!(input_text(cx, &view, "input"), "and then right");
    // Text replaced meanwhile is left alone.
    cx.update(|window, cx| view.update(cx, |v, cx| v.submit("input", window, cx)));
    set_input(cx, &view, "input", "something else");
    settle(cx, &view, "the answer", answered);
    assert_eq!(input_text(cx, &view, "input"), "something else");
    settle(cx, &view, "the prompts", |_, _| prompts().len() == 3);
    assert_eq!(prompts(), ["hello", "steer left", "and then right"]);
}

/// A sheet is modal: with the Rename sheet open, the keys of the window
/// behind it (a button's `shortcut`, `shortcuts`) do nothing.
#[gpui_kit::test]
fn keys_do_not_reach_behind_a_sheet(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    live_s1(cx, &view, &fake);
    fake.output(&json!({"type": "agent_start"}));
    settle(cx, &view, "the run", |v, _| can_abort(v.data()));
    action(
        cx,
        &view,
        json!({"name": "begin_rename", "host": "local", "session": "s1"}),
        None,
    );
    redraw(cx, &view);
    assert_eq!(ui_sheet(cx, &view, "rename")["id"], "s1");
    // ⌘., ⌘N and ⌘[ (`shortcuts`).
    cx.simulate_keystrokes("cmd-. cmd-n cmd-[");
    idle(cx);
    let d = data(cx, &view);
    assert_eq!(ui_sheet(cx, &view, "rename")["id"], "s1");
    assert_eq!(d["app"]["sheets"]["new_session"], Value::Null);
    assert_eq!(d["session"]["id"], "s1");
    assert!(fake.log(|l| !l.writes.iter().any(|w| w["type"] == "abort")));
    // Closed, ⌘. interrupts again.
    action(cx, &view, json!("cancel_rename"), None);
    redraw(cx, &view);
    cx.simulate_keystrokes("cmd-.");
    settle(cx, &view, "the abort", |_, _| {
        fake.log(|l| l.writes.iter().any(|w| w["type"] == "abort"))
    });
}

/// Return in a sheet without a focused text field presses its default
/// button, as a macOS dialog does: the New Session sheet (⌘N) starts the
/// session on the chosen host. Without a sheet, Return does nothing.
#[gpui_kit::test]
fn return_presses_a_sheets_default_button(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    // A session open, so the sheet chooses its host.
    live_s1(cx, &view, &fake);
    view.update_in(cx, |v, window, cx| window.focus(&v.focus_handle, cx));
    redraw(cx, &view);
    cx.simulate_keystrokes("enter");
    idle(cx);
    assert!(fake.log(|l| l.runs.is_empty()));

    cx.simulate_keystrokes("cmd-n");
    answered(cx, &view);
    redraw(cx, &view);
    assert_eq!(
        data(cx, &view)["app"]["sheets"]["new_session"]["host"],
        "local"
    );
    view.read_with(cx, |v, cx| {
        assert!(v.sheet_default_action(cx).is_some(), "Create is enabled")
    });
    cx.simulate_keystrokes("enter");
    settle(cx, &view, "the new session", |v, _| {
        v.data()["session"]["id"] == "new1"
    });
    assert_eq!(data(cx, &view)["app"]["sheets"]["new_session"], Value::Null);
    let runs = fake.log(|l| l.runs.clone());
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].host, "local");
}

/// ⇧⌘. shows the gray rows and hides them again, and View > Show Gray
/// Rows runs that key (so the menu shows it).
#[gpui_kit::test]
fn shift_cmd_period_toggles_the_gray_rows(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    redraw(cx, &view);
    assert_eq!(data(cx, &view)["current"]["quiet_shown"], false);
    cx.simulate_keystrokes("cmd-shift-.");
    settle(cx, &view, "the rows shown", |v, _| {
        v.data()["current"]["quiet_shown"] == true
    });
    cx.simulate_keystrokes("cmd-shift-.");
    settle(cx, &view, "the rows hidden", |v, _| {
        v.data()["current"]["quiet_shown"] == false
    });
    cx.update(|_, cx| {
        super::set_menus(&super::empty_window(), cx);
        let menus = cx.get_menus().expect("menus");
        let found = menus
            .iter()
            .filter(|m| m.name == "View")
            .flat_map(|m| &m.items)
            .any(|i| {
                matches!(i, gpui_kit::OwnedMenuItem::Action { name, action, .. }
                    if name == "Show Gray Rows"
                        && action.partial_eq(&super::keys::BoundKey::new("shift-cmd-.")))
            });
        assert!(found, "View > Show Gray Rows runs ⇧⌘.");
    });
}

/// A hot reload drops the textareas, selects and lists the new layout no
/// longer has: a removed textarea's text is no longer `$.input`.
#[gpui_kit::test]
fn a_reload_drops_the_widgets_of_removed_nodes(cx: &mut TestAppContext) {
    let shown = |children: &str| {
        ui_of(&format!(
            r#"ui.replace("App", function(_, ctx)
                return column {{ id = "root", children = {{ {children} }} }}
            end)"#
        ))
    };
    let all = r#"textarea { id = "x" }, textarea { id = "y" }, select { id = "s", options = {} },
        virtual_list { id = "l", items = ctx.data.sessions }"#;
    shown(all);
    let (view, cx) = bare_window(cx);
    set_input(cx, &view, "x", "draft");
    let inputs = |cx: &mut VisualTestContext| view.read_with(cx, |v, cx| v.input_values(cx));
    assert_eq!(inputs(cx)["x"], "draft");
    shown(r#"textarea { id = "y" }"#);
    cx.update(|window, cx| view.update(cx, |v, cx| v.plugins_changed(Vec::new(), window, cx)));
    assert_eq!(inputs(cx), json!({"y": ""}));
    view.read_with(cx, |v, _| {
        assert!(v.selects.is_empty());
        assert!(!v.lists.contains_key("l"));
        let mut subscribed: Vec<&String> = v.widget_subscriptions.keys().collect();
        subscribed.sort();
        assert_eq!(subscribed, ["y"]);
    });
    // Back again: a new, empty field.
    shown(all);
    cx.update(|window, cx| view.update(cx, |v, cx| v.plugins_changed(Vec::new(), window, cx)));
    assert_eq!(inputs(cx)["x"], "");
}

/// The bounds are saved once a move or resize has stopped, not at every
/// step of it.
#[gpui_kit::test]
fn window_bounds_are_saved_once_they_settle(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("babysit-app-bounds-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("window.json");
    let (view, cx) = bare_window(cx);
    view.update(cx, |v, _| {
        v.keep_window_state(path.clone(), Default::default())
    });
    for _ in 0..3 {
        cx.update(|window, cx| view.update(cx, |v, cx| v.window_bounds_changed(window, cx)));
        cx.run_until_parked();
    }
    assert!(!path.exists());
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(path.exists());
    view.read_with(cx, |v, _| assert!(v.unsaved_bounds.is_none()));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The accent color is read again when the window becomes active, so a
/// change in System Settings shows without a restart.
#[gpui_kit::test]
fn the_accent_color_follows_the_system(cx: &mut TestAppContext) {
    use crate::style::{Accent, Palette};
    let (view, cx) = bare_window(cx);
    let before = cx.update(|_, cx| Palette::global(cx).accent);
    view.update(cx, |v, _| v.read_accent = || Accent::Red);
    cx.deactivate_window();
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    view.read_with(cx, |v, _| assert_eq!(v.accent, Accent::Red));
    assert_ne!(cx.update(|_, cx| Palette::global(cx).accent), before);
}

/// `$.view` flags of a compact window (`compact`, `hide_list`,
/// `hide_session`), and whether the list drawer is shown.
fn pages(cx: &mut VisualTestContext, view: &Entity<WindowView>) -> (bool, bool, bool, bool) {
    let v = &data(cx, view)["view"];
    let flags = (
        v["compact"] == true,
        v["hide_list"] == true,
        v["hide_session"] == true,
    );
    let drawer = view.read_with(cx, |v, _| v.drawer_shown());
    (flags.0, flags.1, flags.2, drawer)
}

/// A narrow window shows the session, with the list in a drawer: shown while
/// no session is, closed by opening one, opened by `show_list`. A wide one
/// shows both. The same on a touch screen and on the Mac.
#[gpui_kit::test]
fn a_narrow_window_shows_the_list_in_a_drawer(cx: &mut TestAppContext) {
    for touch in [false, true] {
        narrow_window(&mut cx.clone(), touch);
    }
}

fn narrow_window(cx: &mut TestAppContext, touch: bool) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    let redraw = |cx: &mut VisualTestContext| {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    };
    view.update(cx, |v, _| v.touch = touch);
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(390.), gpui_kit::px(844.)));
    redraw(cx);
    assert_eq!(data(cx, &view)["view"]["touch"], touch);
    assert_eq!(
        pages(cx, &view),
        (true, true, false, true),
        "no session: the drawer"
    );
    let open = json!({"name": "open_session", "host": "local", "session": "s1"});
    action(cx, &view, open.clone(), None);
    settle(cx, &view, "the session", |v, _| {
        v.current_session().is_some() && !v.drawer_shown()
    });
    action(cx, &view, json!("show_list"), None);
    assert_eq!(pages(cx, &view), (true, true, false, true), "opened");
    view.update(cx, |v, cx| v.close_drawer(cx));
    assert_eq!(pages(cx, &view), (true, true, false, false), "closed");
    action(cx, &view, json!("show_list"), None);
    action(cx, &view, open, None);
    assert_eq!(
        pages(cx, &view),
        (true, true, false, false),
        "opening closes it"
    );

    cx.simulate_resize(gpui_kit::size(gpui_kit::px(1024.), gpui_kit::px(768.)));
    redraw(cx);
    assert_eq!(pages(cx, &view), (false, false, false, false), "wide: both");
}

/// The Mac's narrow window: a button in the header, clear of the window's
/// buttons, shows the list, which has the keys (not the composer under it);
/// Esc or the click on a session goes back, and ⌘F shows it at the Filter.
#[gpui_kit::test]
fn a_narrow_window_on_the_mac_has_its_list_at_hand(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(420.), gpui_kit::px(700.)));
    live_s1(cx, &view, &fake);
    let wait = |cx: &mut VisualTestContext| {
        redraw(cx, &view);
        cx.executor().advance_clock(Duration::from_secs(1));
        redraw(cx, &view);
        redraw(cx, &view);
    };
    let list = |cx: &mut VisualTestContext| view.read_with(cx, |v, _| v.drawer_shown());
    wait(cx);
    assert!(!list(cx));
    assert!(focused(cx, &view, "input"));
    let button = drawn(cx, "show-list").expect("the button");
    assert!(
        button.left() >= px(76.),
        "clear of the window's: {button:?}"
    );

    cx.simulate_click(button.center(), Default::default());
    wait(cx);
    assert!(list(cx), "the button");
    assert!(!focused(cx, &view, "input"), "the composer is covered");
    cx.simulate_keystrokes("a");
    wait(cx);
    assert_eq!(
        view.read_with(cx, |v, cx| v.input_values(cx)["input"].clone()),
        ""
    );
    cx.simulate_keystrokes("escape");
    wait(cx);
    assert!(!list(cx), "Esc");
    assert!(focused(cx, &view, "input"), "the composer again");

    cx.simulate_keystrokes("cmd-f");
    wait(cx);
    assert!(list(cx), "⌘F");
    assert!(focused(cx, &view, "filter-query"));
    cx.simulate_keystrokes("escape");
    wait(cx);
    assert!(!list(cx), "Esc in the Filter");
    assert!(focused(cx, &view, "input"));
}

/// A sheet taller than an iPhone's window keeps its top (the Settings
/// bar's Done) on the screen; its content scrolls instead of running off
/// the top.
#[gpui_kit::test]
fn a_sheet_taller_than_a_phone_scrolls_and_keeps_its_done(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    view.update(cx, |v, _| v.touch = true);
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(390.), gpui_kit::px(240.)));
    redraw(cx, &view);
    // It rises from the bottom (300 ms).
    let open = |cx: &mut VisualTestContext| {
        action(cx, &view, json!("show_settings"), None);
        redraw(cx, &view);
        cx.executor().advance_clock(Duration::from_millis(400));
        redraw(cx, &view);
    };
    open(cx);
    assert!(pages(cx, &view).0, "compact");
    let bounds = |cx: &mut VisualTestContext, id: &str| {
        cx.update(|window, _| {
            find(window, &[], &id.to_owned().into())
                .unwrap_or_else(|| panic!("{id} is drawn"))
                .bounds()
        })
    };
    let done = bounds(cx, "settings-done");
    assert!(
        done.top() >= gpui_kit::px(0.),
        "Done on the screen: {done:?}"
    );
    let content = bounds(cx, "settings-sheet-content");
    assert!(
        content.bottom() <= gpui_kit::px(240.),
        "the content fits the window: {content:?}"
    );
    let scroll = crate::interpret::sheet_scroll();
    assert!(
        scroll.max_offset().y > gpui_kit::px(0.),
        "the rest scrolls into view"
    );
    // Scrolled down, it opens again at its top.
    scroll.set_offset(gpui_kit::point(gpui_kit::px(0.), -scroll.max_offset().y));
    action(cx, &view, json!("hide_settings"), None);
    redraw(cx, &view);
    open(cx);
    assert_eq!(scroll.offset().y, gpui_kit::px(0.), "opens at its top");
    assert!(bounds(cx, "settings-done").top() >= gpui_kit::px(0.));
}

/// The push or pop sliding, if any.
fn sliding(cx: &mut VisualTestContext, view: &Entity<WindowView>) -> Option<super::stack::Move> {
    view.read_with(cx, |v, _| v.stack.slide.as_ref().map(|s| s.kind))
}

/// Stack navigation in a compact window: a session opened from within the
/// one shown (a child's row, a `babysit://open` link) slides in as a push,
/// Back to its parent slides it out as a pop, each for
/// [`super::stack::SLIDE`]; opening from the list in the drawer and a wide
/// window switch at once.
/// The pages draw while they slide.
#[gpui_kit::test]
fn a_compact_window_pushes_and_pops_sessions(cx: &mut TestAppContext) {
    use super::stack::Move;
    let fake = Fake::new();
    set_parent(&fake, "local", "s2", Some("s1"));
    let (view, cx) = open_window(cx, &fake, None);
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(390.), gpui_kit::px(844.)));
    view.update(cx, |v, _| v.touch = true);
    redraw(cx, &view);
    let open = |id: &str| json!({"name": "open_session", "host": "local", "session": id});
    // The x of each Back button drawn (one per page), left to right.
    let back_buttons = |cx: &mut VisualTestContext| {
        cx.update(|window, _| {
            let mut xs: Vec<f32> =
                gpui_kit::base::test_support::find_all(window, &[], &"nav-go-back-compact".into())
                    .iter()
                    .map(|e| f32::from(e.bounds().origin.x))
                    .collect();
            xs.sort_by(f32::total_cmp);
            xs
        })
    };
    let slid = |cx: &mut VisualTestContext| {
        cx.executor().advance_clock(super::stack::SLIDE);
        cx.run_until_parked();
        redraw(cx, &view);
    };

    // From the list (the drawer shows while no session does): at once.
    action(cx, &view, open("s1"), None);
    settle(cx, &view, "s1", |v, _| v.data()["session"]["id"] == "s1");
    assert_eq!(sliding(cx, &view), None, "from the drawer");

    // A child's row in the session: a push, drawn while it slides.
    action(cx, &view, open("s2"), None);
    settle(cx, &view, "s2", |v, _| v.data()["session"]["id"] == "s2");
    assert_eq!(sliding(cx, &view), Some(Move::Push));
    redraw(cx, &view);
    // Both pages draw: the one left where it was, the new one at the
    // right edge (the clock has not moved).
    let backs = back_buttons(cx);
    assert_eq!(backs.len(), 2, "two pages: {backs:?}");
    assert!(
        backs[1] - backs[0] >= 380.,
        "the new page at the right: {backs:?}"
    );
    slid(cx);
    assert_eq!(sliding(cx, &view), None, "the push ended");
    assert_eq!(back_buttons(cx).len(), 1, "one page");

    // Back to the parent: a pop.
    action(cx, &view, json!("go_back"), None);
    settle(cx, &view, "back to s1", |v, _| {
        v.data()["session"]["id"] == "s1"
    });
    assert_eq!(sliding(cx, &view), Some(Move::Pop));
    redraw(cx, &view);
    // The page left on top where it was, the one gone back to under it,
    // shifted to the left.
    let backs = back_buttons(cx);
    assert_eq!(backs.len(), 2, "two pages: {backs:?}");
    assert!(backs[0] < 0., "the page under it to the left: {backs:?}");
    slid(cx);
    assert_eq!(sliding(cx, &view), None, "the pop ended");

    // A link in the transcript: a push.
    view.update(cx, |v, cx| {
        v.open_link(SessionRef::new("local", "s2"), true, cx)
    });
    settle(cx, &view, "s2 by its link", |v, _| {
        v.data()["session"]["id"] == "s2"
    });
    assert_eq!(sliding(cx, &view), Some(Move::Push));
    slid(cx);

    // From the drawer, opened over the session: at once.
    action(cx, &view, json!("show_list"), None);
    action(cx, &view, open("s1"), None);
    settle(cx, &view, "s1 from the drawer", |v, _| {
        v.data()["session"]["id"] == "s1"
    });
    assert_eq!(sliding(cx, &view), None, "from the drawer over a session");

    // An open that shows no session (a link to one not found) leaves no
    // move behind for the next open from the list.
    view.update(cx, |v, cx| {
        v.open_link(SessionRef::new("local", "gone"), true, cx)
    });
    idle(cx);
    action(cx, &view, json!("show_list"), None);
    action(cx, &view, open("s2"), None);
    settle(cx, &view, "s2 from the drawer", |v, _| {
        v.data()["session"]["id"] == "s2"
    });
    assert_eq!(sliding(cx, &view), None, "no stale push");
    action(cx, &view, json!("go_back"), None);
    settle(cx, &view, "s1", |v, _| v.data()["session"]["id"] == "s1");
    slid(cx);

    // A wide window: at once.
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(1024.), gpui_kit::px(768.)));
    redraw(cx, &view);
    action(cx, &view, open("s2"), None);
    settle(cx, &view, "s2 wide", |v, _| {
        v.data()["session"]["id"] == "s2"
    });
    assert_eq!(sliding(cx, &view), None, "wide");
    action(cx, &view, json!("go_back"), None);
    settle(cx, &view, "back wide", |v, _| {
        v.data()["session"]["id"] == "s1"
    });
    assert_eq!(sliding(cx, &view), None, "wide back");
}

/// `add_host`: an empty host is refused with a notice, and so is one that
/// does not answer (the fake's `list` fails), which is not followed.
#[gpui_kit::test]
fn add_host(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    action(cx, &view, json!({"name": "add_host", "value": " "}), None);
    settle(cx, &view, "the refusal", |v, _| {
        v.data()["deck"]["notices"][0]["error"] == true
    });
    action(
        cx,
        &view,
        json!({"name": "add_host", "value": "devbox"}),
        None,
    );
    settle(cx, &view, "the unreachable host refused", |v, _| {
        let d = v.data();
        d["deck"]["busy"].is_null()
            && d["deck"]["notices"][0]["text"]
                .as_str()
                .is_some_and(|t| t.contains("cannot reach devbox"))
    });
    assert!(
        !data(cx, &view)["hosts"]
            .as_array()
            .is_some_and(|h| h.contains(&json!("devbox"))),
        "not followed"
    );
    // Both errors are toasts, newest on top; they stay until closed.
    let d = data(cx, &view);
    let toasts = d["view"]["toasts"].as_array().unwrap().clone();
    assert_eq!(toasts.len(), 2, "{toasts:?}");
    assert!(
        toasts[0]["title"]
            .as_str()
            .unwrap()
            .contains("cannot reach devbox")
    );
    assert_eq!(
        toasts[0]["key"],
        format!("notice-{}", d["deck"]["notices"][0]["id"])
    );
    assert!(toasts.iter().all(|t| t["error"] == true));
    redraw(cx, &view);
    assert!(toast_element(cx, &view, toasts[1]["key"].as_str().unwrap(), "toast").is_some());
    // The ✕ (`dismiss_toast`) removes the engine's notice by id.
    let key = toasts[0]["key"].clone();
    action(cx, &view, json!("dismiss_toast"), Some(toasts[0].clone()));
    settle(cx, &view, "the dismissal", |v, _| {
        let d = v.data();
        d["deck"]["notices"]
            .as_array()
            .is_some_and(|n| n.len() == 1)
            && d["view"]["toasts"]
                .as_array()
                .is_some_and(|t| t.len() == 1 && t[0]["key"] != key)
    });
}

/// Window notices are toasts too: they stack with the engine's, three at
/// most (the oldest dropped), and an info toast goes on its own.
#[gpui_kit::test]
fn window_notices_stack_and_info_ones_go(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    for name in ["one", "two", "three", "four"] {
        action(
            cx,
            &view,
            json!({"name": "open_session", "session": ""}),
            None,
        );
        view.update(cx, |v, cx| {
            v.show_local_notice(babysit_app_core::ui::data::ViewNotice::error(name), cx);
        });
    }
    let d = data(cx, &view);
    let titles: Vec<&str> = d["view"]["toasts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["title"].as_str().unwrap())
        .collect();
    assert_eq!(
        titles,
        ["four", "open_session: `session` is empty", "three"]
    );
    // An info toast goes after its time; the errors stay.
    view.update(cx, |v, cx| {
        use babysit_app_core::ui::data::{Notice, ToastLevel};
        v.show_local_notice(Notice::message(ToastLevel::Success, "done").into(), cx);
    });
    redraw(cx, &view);
    assert_eq!(data(cx, &view)["view"]["toasts"][0]["title"], "done");
    cx.executor()
        .advance_clock(super::toasts::TOAST_TIME + Duration::from_millis(100));
    settle(cx, &view, "the info toast gone", |v, _| {
        v.data()["view"]["toasts"][0]["title"] == "four"
    });
    assert_eq!(
        data(cx, &view)["view"]["toasts"].as_array().unwrap().len(),
        2
    );
}

/// The menus the app shows: each item's name and whether it is disabled,
/// `-` for a line.
fn menus(cx: &mut VisualTestContext) -> Vec<(String, Vec<String>)> {
    use gpui_kit::OwnedMenuItem as Item;
    cx.update(|_, cx| {
        let menus = cx.get_menus().expect("menus");
        let item = |i: &Item| match i {
            Item::Action { name, disabled, .. } => {
                format!("{name}{}", if *disabled { " (off)" } else { "" })
            }
            Item::Submenu(m) => m.name.to_string(),
            Item::SystemMenu(m) => m.name.to_string(),
            Item::Separator => "-".into(),
        };
        menus
            .iter()
            .map(|m| (m.name.to_string(), m.items.iter().map(item).collect()))
            .collect()
    })
}

/// The menu bar as it is without plugins, from the commands of the UI.
#[gpui_kit::test]
fn the_menu_bar_without_plugins(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    view.update(cx, |v, cx| v.update_changed(cx));
    cx.update(|_, cx| super::set_menus(&super::empty_window(), cx));
    let all: Vec<(&str, &[&str])> = vec![
        (
            "Babysit",
            &[
                "Check for Updates… (off)",
                "-",
                "Settings…",
                "-",
                "Services",
                "-",
                "Hide Babysit",
                "Hide Others",
                "Show All",
                "-",
                "Quit Babysit",
            ],
        ),
        ("File", &["New Session"]),
        ("Session", &["Interrupt"]),
        (
            "Go",
            &["Back", "Forward", "-", "Previous Session", "Next Session"],
        ),
        (
            "Edit",
            &["Undo", "Redo", "-", "Cut", "Copy", "Paste", "Select All"],
        ),
        (
            "View",
            &[
                "Make Text Bigger",
                "Make Text Smaller",
                "Make Text Normal Size",
                "-",
                "Show Gray Rows",
            ],
        ),
        ("Window", &["Minimize", "Zoom"]),
    ];
    let want: Vec<(String, Vec<String>)> = all
        .into_iter()
        .map(|(m, items)| (m.into(), items.iter().map(|i| (*i).into()).collect()))
        .collect();
    assert_eq!(menus(cx), want);
    // The keys the window keeps show in the menu: the items run its own
    // actions, as the keys do.
    cx.update(|_, cx| {
        let all = cx.get_menus().unwrap();
        let runs = |name: &str, action: &dyn gpui_kit::Action| {
            all.iter().flat_map(|m| &m.items).any(|i| {
                matches!(i, gpui_kit::OwnedMenuItem::Action { name: n, action: a, .. }
                    if n == name && a.partial_eq(action))
            })
        };
        assert!(runs("Settings…", &super::keys::OpenSettings));
        assert!(runs("Make Text Bigger", &super::keys::MakeTextBigger));
        assert!(runs("Check for Updates…", &super::keys::CheckForUpdates));
    });
}

/// A plugin changes the words of a toast and the app's own menu items; one
/// that fails leaves the built-in ones.
#[gpui_kit::test]
fn a_plugin_says_the_toasts_and_the_menu_items(cx: &mut TestAppContext) {
    use babysit_app_core::ui::data::{NoticeKind, ToastLevel, ViewNotice};
    use babysit_app_core::ui::script::{Plugin, Script, install};
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    view.update(cx, |v, cx| {
        let n = ViewNotice::file_failed(NoticeKind::OpenFailed, "a.png", "no app");
        assert_eq!(n.notice.level, ToastLevel::Error);
        v.show_local_notice(n, cx);
    });
    let mut with = |plugin: &str| {
        let text = format!("local ui = require('babysit/ui') {plugin}");
        let script = std::rc::Rc::new(Script::load(&[Plugin::new("t.luau", &text)], None));
        cx.update(|window, cx| {
            install(script.clone());
            view.update(cx, |v, cx| v.plugins_changed(Vec::new(), window, cx));
        });
        let toast = data(cx, &view)["view"]["toasts"][0].clone();
        let said = format!("{}: {}", toast["title"], toast["error_detail"]);
        let menus = menus(cx);
        let titles: Vec<String> = menus.iter().map(|(m, _)| m.clone()).collect();
        (
            said,
            titles,
            menus[0].1[..3].to_vec(),
            script.problems().len(),
        )
    };
    let names = ["Babysit", "File", "Session", "Go", "Edit", "View", "Window"];
    let (said, menus, app, problems) = with(
        r#"ui.replace("ToastText", function(n) return `{n.kind} {n.name}`, n.error:upper() end)
        ui.command { id = "settings", title = function(ctx) return `Prefs ({#ctx.data.hosts})` end, line_above = false }
        ui.command { id = "new-session", menu = "Mine" }
        ui.command { id = "hide", title = "Mine", menu = "File", run = "hide_settings" }"#,
    );
    assert_eq!(said, r#""open_failed a.png": "NO APP""#);
    assert_eq!(app[0], "Check for Updates… (off)");
    assert!(app[1].starts_with("Prefs ("), "{app:?}");
    assert_eq!(
        menus,
        [
            "Babysit", "File", "Session", "Go", "Edit", "View", "Mine", "Window"
        ]
    );
    assert_eq!(problems, 0);

    let (said, menus, app, problems) = with(
        r#"ui.replace("ToastText", function(n) error("broken") end)
        ui.command { id = "settings", title = function(ctx) error("broken") end }"#,
    );
    assert_eq!(said, r#""Couldn't open a.png": "no app""#);
    assert_eq!(app, ["Check for Updates… (off)", "-", "Settings…"]);
    assert_eq!(menus, names);
    assert_eq!(problems, 2);
    install(std::rc::Rc::new(Script::builtin()));
}

/// A double click on a session row opens the session once and does not
/// start Rename (the row's context menu has Rename…).
#[gpui_kit::test]
fn a_double_click_on_a_session_row_does_not_rename(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    use gpui_kit::{Modifiers, MouseButton, MouseDownEvent, MouseUpEvent};
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    settle(cx, &view, "the rows", |v, _| {
        v.data()["sessions"]
            .as_array()
            .is_some_and(|r| r.iter().any(|r| r["id"] == "s1"))
    });
    redraw(cx, &view);
    let key = data(cx, &view)["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "s1")
        .unwrap()["key"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = format!("sessions-{key}-session-row");
    let at = cx.update(|window, _| {
        find(window, &[], &id.clone().into())
            .unwrap_or_else(|| panic!("{id} is drawn"))
            .bounds()
            .center()
    });
    for click_count in [1, 2] {
        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: at,
            modifiers: Modifiers::none(),
            click_count,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position: at,
            modifiers: Modifiers::none(),
            click_count,
        });
    }
    settle(cx, &view, "s1", |v, _| v.data()["session"]["id"] == "s1");
    idle(cx);
    redraw(cx, &view);
    assert_eq!(ui_sheet(cx, &view, "rename"), Value::Null);
}

/// On a touch screen a long press on a row opens its context menu (a
/// right click on the Mac) and does not run the row's action.
#[gpui_kit::test]
fn a_long_press_on_a_row_opens_its_context_menu_on_touch(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    view.update(cx, |v, _| v.touch = true);
    settle(cx, &view, "the rows", |v, _| {
        v.data()["sessions"]
            .as_array()
            .is_some_and(|r| r.iter().any(|r| r["id"] == "s1"))
    });
    redraw(cx, &view);
    let key = data(cx, &view)["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "s1")
        .unwrap()["key"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = format!("sessions-{key}-session-row");
    let at = cx.update(|window, _| {
        find(window, &[], &id.clone().into())
            .unwrap_or_else(|| panic!("{id} is drawn"))
            .bounds()
            .center()
    });
    let touch = |cx: &mut VisualTestContext, phase| {
        cx.simulate_event(TouchEvent {
            id: TouchId(1),
            phase,
            position: at,
            predicted_position: None,
            force: None,
        })
    };
    touch(cx, TouchPhase::Started);
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    redraw(cx, &view);
    view.read_with(cx, |v, _| {
        let menu = v.context_menu.as_ref().expect("a context menu");
        assert!(
            menu.entries
                .iter()
                .any(|e| e.label.as_deref().is_some_and(|l| l.ends_with("Rename…"))),
            "the row's menu"
        );
    });
    touch(cx, TouchPhase::Ended);
    idle(cx);
    redraw(cx, &view);
    view.read_with(cx, |v, _| assert!(v.context_menu.is_some(), "stays open"));
    assert_ne!(
        data(cx, &view)["session"]["id"],
        "s1",
        "the row is not opened"
    );
}

/// On a phone the list's Filter field takes a tap: it focuses (which
/// opens the keyboard) and what is typed filters the list.
#[gpui_kit::test]
fn a_tap_focuses_the_filter_on_a_phone(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(390.), gpui_kit::px(844.)));
    view.update(cx, |v, _| v.touch = true);
    redraw(cx, &view);
    // The Filter row is the list's bottom edge (40 pt high).
    let tap = gpui_kit::point(gpui_kit::px(120.), gpui_kit::px(844. - 20.));
    cx.simulate_click(tap, gpui_kit::Modifiers::none());
    redraw(cx, &view);
    let focused = cx.update(|window, cx| {
        let v = view.read(cx);
        gpui_kit::Focusable::focus_handle(v.inputs["filter-query"].read(cx), cx).is_focused(window)
    });
    assert!(focused, "the tap focuses the Filter field");
}

/// On a phone-wide window a long toast stays inside the window: its text
/// wraps instead of running off both edges.
#[gpui_kit::test]
fn a_long_toast_wraps_inside_a_narrow_window(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(390.), gpui_kit::px(844.)));
    view.update(cx, |v, _| v.touch = true);
    let long = "reading earlier output failed: reading earlier output: babysit on \
                ts://example-host: timed out connecting to 100.112.2.21:7443";
    view.update(cx, |v, cx| {
        v.show_local_notice(babysit_app_core::ui::data::ViewNotice::error(long), cx);
    });
    redraw(cx, &view);
    let key = data(cx, &view)["view"]["toasts"][0]["key"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = toast_element(cx, &view, &key, "toast").unwrap();
    let (bounds, width) = cx.update(|window, _| {
        let b = gpui_kit::base::test_support::find(window, &[], &id.clone().into())
            .unwrap_or_else(|| panic!("{id} is drawn"))
            .bounds();
        (b, window.viewport_size().width)
    });
    assert!(bounds.origin.x >= px(0.), "{bounds:?}");
    assert!(bounds.origin.x + bounds.size.width <= width, "{bounds:?}");
    assert!(bounds.size.height > px(40.), "wrapped: {bounds:?}");
}

/// The iPhone navigation bar: Back on the leading side (no Forward, no
/// list button: the leading edge swipe brings the list), and the titles
/// centered, a long one cut there.
#[gpui_kit::test]
fn the_nav_title_is_centered_and_takes_the_room_it_needs(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    view.update(cx, |v, _| v.touch = true);
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(390.), gpui_kit::px(844.)));
    live_s1(cx, &view, &fake);
    redraw(cx, &view);
    // Its page slides in over the list.
    cx.executor().advance_clock(Duration::from_secs(1));
    redraw(cx, &view);
    let titles = |cx: &mut VisualTestContext| {
        cx.update(|window, _| {
            find(window, &[], &"nav-titles".into())
                .expect("the titles are drawn")
                .bounds()
        })
    };
    let b = titles(cx);
    let center = f32::from(b.origin.x) + f32::from(b.size.width) / 2.;
    assert!((center - 195.).abs() < 1., "centered: {b:?}");
    for r in fake
        .rows
        .lock()
        .unwrap()
        .iter_mut()
        .filter(|r| r.id == "s1")
    {
        let mut raw = r.raw.clone();
        raw["title"] = json!("A long session title that cannot fit in the bar at all");
        *r = SessionInfo::from_value(raw).unwrap();
    }
    fake.changed("local");
    settle(cx, &view, "the long title", |v, _| {
        v.data()["session"]["label"]
            .as_str()
            .is_some_and(|l| l.starts_with("A long"))
    });
    redraw(cx, &view);
    let b = titles(cx);
    let center = f32::from(b.origin.x) + f32::from(b.size.width) / 2.;
    assert!((center - 195.).abs() < 1., "still centered: {b:?}");
    assert!(f32::from(b.size.width) > 280., "wide: {b:?}");
    let drawn = |cx: &mut VisualTestContext, id: &'static str| {
        cx.update(|window, _| find(window, &[], &id.into()).map(|e| e.bounds()))
    };
    let back = drawn(cx, "nav-go-back-compact").expect("Back");
    assert!(back.origin.x < b.origin.x, "Back on the leading side");
}

/// The leading edge swipe (iOS) is Back in every window: it shows the
/// parent session; without one a compact window opens the list drawer and
/// a wide one (the list beside the session) does nothing.
#[gpui_kit::test]
fn the_leading_edge_swipe_goes_back(cx: &mut TestAppContext) {
    let fake = Fake::new();
    set_parent(&fake, "local", "s2", Some("s1"));
    let (view, cx) = open_window(cx, &fake, None);
    let redraw = |cx: &mut VisualTestContext| {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    };
    view.update(cx, |v, _| v.touch = true);
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(390.), gpui_kit::px(844.)));
    redraw(cx);
    let open = |cx: &mut VisualTestContext, id: &str| {
        action(
            cx,
            &view,
            json!({"name": "open_session", "host": "local", "session": id}),
            None,
        );
        settle(cx, &view, id, |v, _| v.data()["session"]["id"] == id);
    };
    let shown =
        |cx: &mut VisualTestContext| view.read_with(cx, |v, _| v.current_session().map(|s| s.id));
    open(cx, "s1");
    open(cx, "s2");
    // Compact, with a parent: to the parent.
    view.update(cx, |v, cx| v.swipe_from_leading_edge(cx));
    settle(cx, &view, "back to s1", |v, _| {
        v.data()["session"]["id"] == "s1"
    });
    assert!(!view.read_with(cx, |v, _| v.drawer_shown()));
    // Compact, without one: the list.
    view.update(cx, |v, cx| v.swipe_from_leading_edge(cx));
    cx.run_until_parked();
    assert!(view.read_with(cx, |v, _| v.drawer_shown()), "the list");
    assert_eq!(shown(cx).as_deref(), Some("s1"), "the session stays");
    // Over the drawer it does nothing (a swipe the other way closes it).
    view.update(cx, |v, cx| v.swipe_from_leading_edge(cx));
    cx.run_until_parked();
    assert!(view.read_with(cx, |v, _| v.drawer_shown()));

    view.update(cx, |v, cx| v.swipe_on_drawer(cx));
    open(cx, "s2");
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(1024.), gpui_kit::px(768.)));
    redraw(cx);
    view.update(cx, |v, cx| v.swipe_from_leading_edge(cx));
    settle(cx, &view, "wide: back to s1", |v, _| {
        v.data()["session"]["id"] == "s1"
    });
    // Wide, without a parent: nothing.
    view.update(cx, |v, cx| v.swipe_from_leading_edge(cx));
    idle(cx);
    assert_eq!(shown(cx).as_deref(), Some("s1"));
    assert!(!view.read_with(cx, |v, _| v.drawer_shown()));
}

/// In a compact window the leading edge swipe moves the page under the
/// finger: off the list under it, or off the kept page of the parent it
/// was pushed from; released short it slides back, released far it goes
/// on to the list or the parent.
#[gpui_kit::test]
fn the_leading_edge_swipe_moves_the_page_under_the_finger(cx: &mut TestAppContext) {
    let fake = Fake::new();
    set_parent(&fake, "local", "s2", Some("s1"));
    let (view, cx) = open_window(cx, &fake, None);
    view.update(cx, |v, _| v.touch = true);
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(390.), gpui_kit::px(844.)));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let open = |cx: &mut VisualTestContext, id: &str| {
        action(
            cx,
            &view,
            json!({"name": "open_session", "host": "local", "session": id}),
            None,
        );
        settle(cx, &view, id, |v, _| v.data()["session"]["id"] == id);
    };
    let swipe = |cx: &mut VisualTestContext, phase: gpui_kit::BackGesturePhase, progress: f32| {
        view.update(cx, |v, cx| v.back_gesture(phase, progress, cx));
    };
    let slid = |cx: &mut VisualTestContext| {
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        cx.run_until_parked();
    };
    let moving = |cx: &mut VisualTestContext| view.read_with(cx, |v, cx| v.drawer_position(cx));
    open(cx, "s1");
    // Opened from the list: its page slid in over it.
    assert_eq!(moving(cx), Some(1.), "the page starts off to the right");
    slid(cx);
    assert_eq!(moving(cx), None);
    // Without a parent: off the list.
    swipe(cx, gpui_kit::BackGesturePhase::Started, 0.);
    swipe(cx, gpui_kit::BackGesturePhase::Progressed, 0.3);
    assert_eq!(moving(cx), Some(0.3));
    assert!(!view.read_with(cx, |v, _| v.drawer_shown()));
    swipe(cx, gpui_kit::BackGesturePhase::Cancelled, 0.3);
    slid(cx);
    assert_eq!(moving(cx), None);
    assert!(!view.read_with(cx, |v, _| v.drawer_shown()), "back over it");
    swipe(cx, gpui_kit::BackGesturePhase::Progressed, 0.6);
    swipe(cx, gpui_kit::BackGesturePhase::Committed, 0.6);
    assert!(
        view.read_with(cx, |v, _| v.drawer_shown()),
        "on to the list"
    );
    slid(cx);
    assert_eq!(moving(cx), None);
    assert!(view.read_with(cx, |v, _| v.drawer_shown()));
    assert_eq!(
        view.read_with(cx, |v, _| v.current_session().map(|s| s.id))
            .as_deref(),
        Some("s1")
    );
    // A swipe the other way on the list brings the page back under the
    // finger.
    let list_swipe = |cx: &mut VisualTestContext, swipe: ListSwipe| {
        view.update(cx, |v, cx| v.list_swipe(swipe, cx));
    };
    list_swipe(cx, ListSwipe::Moved(0.25));
    assert_eq!(moving(cx), Some(0.75));
    list_swipe(cx, ListSwipe::Ended(false));
    slid(cx);
    assert!(
        view.read_with(cx, |v, _| v.drawer_shown()),
        "released short"
    );
    list_swipe(cx, ListSwipe::Moved(0.6));
    list_swipe(cx, ListSwipe::Ended(true));
    slid(cx);
    assert_eq!(moving(cx), None);
    assert!(!view.read_with(cx, |v, _| v.drawer_shown()), "covered");
    // With a parent pushed from: off its page.
    open(cx, "s2");
    slid(cx);
    swipe(cx, gpui_kit::BackGesturePhase::Progressed, 0.4);
    assert!(view.read_with(cx, |v, _| v.stack_dragging()));
    assert_eq!(moving(cx), None, "the list stays covered");
    swipe(cx, gpui_kit::BackGesturePhase::Cancelled, 0.4);
    slid(cx);
    assert!(!view.read_with(cx, |v, _| v.stack_dragging()));
    swipe(cx, gpui_kit::BackGesturePhase::Progressed, 0.7);
    swipe(cx, gpui_kit::BackGesturePhase::Committed, 0.7);
    settle(cx, &view, "back to s1", |v, _| {
        v.data()["session"]["id"] == "s1"
    });
    assert!(!view.read_with(cx, |v, _| v.stack_dragging()));
    assert!(!view.read_with(cx, |v, _| v.drawer_shown()));
}

/// Sets session `id`'s `activity` on the local host (`None`: no field)
/// and sends the change.
fn set_activity(fake: &Fake, id: &str, activity: Option<&str>) {
    for r in fake
        .rows
        .lock()
        .unwrap()
        .iter_mut()
        .filter(|r| r.host == "local" && r.id == id)
    {
        let mut raw = r.raw.clone();
        match activity {
            Some(a) => raw["activity"] = json!(a),
            None => {
                raw.as_object_mut().unwrap().remove("activity");
            }
        }
        *r = SessionInfo::from_value(raw).unwrap();
    }
    fake.changed("local");
}

/// A plugin's symbols step as the busy dots do, without running any Luau,
/// and the window has the title it says.
#[gpui_kit::test]
fn a_plugin_animates_an_icon_and_titles_the_window(cx: &mut TestAppContext) {
    use babysit_app_core::ui::script::{Plugin, Script, install};
    use gpui_kit::base::test_support::find;
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    redraw(cx, &view);
    assert_eq!(view.read_with(cx, |v, _| v.title_shown.clone()), "Babysit");
    let script = std::rc::Rc::new(Script::load(
        &[Plugin::new(
            "t.luau",
            r#"local ui = require("babysit/ui")
            ui.add("sidebar.bottom", { id = "mine", view = function(ctx)
                return icon { id = "mine-turn", symbol = "dot", frames = { "plus", "minus" } }
            end })
            ui.replace("WindowTitle", function(_, ctx) return `{#(ctx.data.sessions or {})} sessions` end)"#,
        )],
        None,
    ));
    cx.update(|window, cx| {
        install(script.clone());
        view.update(cx, |v, cx| v.plugins_changed(Vec::new(), window, cx));
    });
    redraw(cx, &view);
    let frames = |cx: &mut VisualTestContext| -> Vec<usize> {
        cx.update(|window, _| {
            (1..=3)
                .filter(|n| find(window, &[], &format!("mine-turn-{n}").into()).is_some())
                .collect()
        })
    };
    let first = frames(cx);
    assert_eq!(first.len(), 1, "{first:?}");
    let runs = script.stats().runs;
    cx.executor().advance_clock(crate::busy::STEP);
    cx.run_until_parked();
    assert_eq!(frames(cx), [3 - first[0]]);
    cx.executor().advance_clock(crate::busy::STEP);
    cx.run_until_parked();
    assert_eq!(frames(cx), first);
    assert_eq!(script.stats().runs, runs, "no Luau for a step");
    let title = view.read_with(cx, |v, _| v.title_shown.clone());
    assert!(title.ends_with(" sessions"), "{title}");
    assert_eq!(script.problems(), []);
    install(std::rc::Rc::new(Script::builtin()));
}

/// A busy session's row draws the busy dots at its trailing edge and keeps
/// its kind icon (the session's kind shows while it works), one
/// more dot at each step ([`crate::busy::STEP`]) by a redraw the window asks
/// for itself; a row that is not busy keeps its kind icon, and with no
/// busy row drawn no redraw is asked for.
#[gpui_kit::test]
fn a_busy_row_steps_its_dots_by_a_timer(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    let row_busy = |v: &WindowView, id: &str| {
        v.data()["sessions"]
            .as_array()
            .and_then(|r| r.iter().find(|r| r["id"] == id).map(|r| r["busy"] == true))
    };
    settle(cx, &view, "the rows", |v, _| row_busy(v, "s1").is_some());
    redraw(cx, &view);
    let drawn = |cx: &mut VisualTestContext, id: &str| {
        cx.update(|window, _| find(window, &[], &id.to_owned().into()).is_some())
    };
    // The dots drawn in s1's row (none: its kind icon).
    let dots = |cx: &mut VisualTestContext| -> Vec<usize> {
        (1..=3)
            .filter(|n| drawn(cx, &format!("sessions-local/s1-session-busy-{n}")))
            .collect()
    };
    let waiting = |cx: &mut VisualTestContext| view.read_with(cx, |v, _| v.busy_redraw_waiting());
    assert_eq!(dots(cx), Vec::<usize>::new());
    assert!(drawn(cx, "sessions-local/s1-session-icon"));
    assert!(!waiting(cx), "no busy row: no timer");

    set_activity(&fake, "s1", Some("busy"));
    settle(cx, &view, "s1 busy", |v, _| row_busy(v, "s1") == Some(true));
    redraw(cx, &view);
    let first = dots(cx);
    assert_eq!(first.len(), 1, "one step drawn: {first:?}");
    assert!(
        drawn(cx, "sessions-local/s1-session-icon"),
        "the kind icon stays"
    );
    // The dots are not in the icon's place: they follow it, at the row's
    // trailing edge.
    let x = |cx: &mut VisualTestContext, id: &str| {
        cx.update(|window, _| {
            find(window, &[], &id.to_owned().into())
                .unwrap_or_else(|| panic!("{id} is drawn"))
                .bounds()
                .left()
        })
    };
    assert!(
        x(cx, &format!("sessions-local/s1-session-busy-{}", first[0]))
            > x(cx, "sessions-local/s1-session-icon") + gpui_kit::px(40.),
        "dots at the trailing edge"
    );
    assert!(
        drawn(cx, "sessions-local/s2-session-icon"),
        "s2 is not busy"
    );
    assert!(waiting(cx), "the next step's redraw");
    // Each step's timer redraws the window with one more dot (three, then
    // one again), without anything else asking for a frame.
    let mut at = first[0];
    for _ in 0..4 {
        cx.executor().advance_clock(crate::busy::STEP);
        cx.run_until_parked();
        at = at % 3 + 1;
        assert_eq!(dots(cx), [at]);
        assert!(waiting(cx));
    }

    // Idle: the kind icon again, and the timer stops after its last step.
    set_activity(&fake, "s1", Some("idle"));
    settle(cx, &view, "s1 idle", |v, _| {
        row_busy(v, "s1") == Some(false)
    });
    redraw(cx, &view);
    assert_eq!(dots(cx), Vec::<usize>::new());
    assert!(drawn(cx, "sessions-local/s1-session-icon"));
    cx.executor().advance_clock(crate::busy::STEP);
    cx.run_until_parked();
    assert!(!waiting(cx), "no busy row: no timer");
    // Cleared (or from a babysit without `activity`): not busy either.
    set_activity(&fake, "s1", None);
    settle(cx, &view, "s1 without activity", |v, _| {
        v.data()["sessions"]
            .as_array()
            .and_then(|r| r.iter().find(|r| r["id"] == "s1"))
            .is_some_and(|r| r["activity"].is_null())
    });
    redraw(cx, &view);
    assert_eq!(dots(cx), Vec::<usize>::new());
    assert!(!waiting(cx));
}

/// The control socket's `view` of the window now.
fn view_of(
    cx: &mut VisualTestContext,
    view: &Entity<WindowView>,
    node: Option<&str>,
    all: bool,
) -> Result<Value, String> {
    use babysit_app_core::control::protocol::WindowQuery;
    let query = WindowQuery::View {
        node: node.map(str::to_owned),
        all,
    };
    cx.update(|window, cx| crate::inspect::answer(view, query, window, cx))
}

/// Every node of `tree`, depth first.
fn nodes_of(tree: &Value) -> Vec<&Value> {
    let mut out = vec![tree];
    for c in tree["children"].as_array().into_iter().flatten() {
        out.extend(nodes_of(c));
    }
    out
}

#[gpui_kit::test]
fn view_shows_an_open_sheet_with_its_actions(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    let before = view_of(cx, &view, None, false).unwrap();
    assert!(
        !nodes_of(&before["root"])
            .iter()
            .any(|n| n["id"] == "settings-sheet"),
        "no sheet yet"
    );
    // Hidden nodes only with `all`, marked so.
    let all = view_of(cx, &view, None, true).unwrap();
    let hidden = nodes_of(&all["root"])
        .into_iter()
        .find(|n| n["id"] == "composer-area")
        .expect("the hidden composer with --all");
    assert_eq!(hidden["visible"], false);

    action(cx, &view, json!("show_settings"), None);
    let after = view_of(cx, &view, None, false).unwrap();
    assert_eq!(after["rev"], json!(view.read_with(cx, |v, _| v.rev)));
    let sheet = nodes_of(&after["root"])
        .into_iter()
        .find(|n| n["id"] == "settings-sheet")
        .expect("the settings sheet is drawn");
    assert_eq!(sheet["visible"], true);
    assert!(sheet["bounds"].is_array(), "{sheet}");
    // Its dismiss action, resolved for the engine.
    let actions: Vec<&Value> = nodes_of(sheet)
        .into_iter()
        .flat_map(|n| n["actions"].as_array().into_iter().flatten())
        .collect();
    assert!(
        actions
            .iter()
            .any(|a| a["kind"] == "engine" && a["action"]["name"].is_string()),
        "{actions:?}"
    );

    // Each engine action says what `$.actions` says of it, and a disabled
    // node is so in the view as it is drawn.
    let d = data(cx, &view);
    let mut checked = 0;
    for n in nodes_of(&after["root"]) {
        for a in n["actions"].as_array().into_iter().flatten() {
            if a["kind"] != "engine" {
                continue;
            }
            let name = a["action"]["name"].as_str().unwrap();
            let guard = &d["actions"][name];
            if guard.is_null() {
                continue;
            }
            assert_eq!(a["enabled"], guard["enabled"], "{name}: {a}");
            assert_eq!(a["reason"], guard["reason"], "{name}: {a}");
            checked += 1;
        }
    }
    assert!(checked > 0, "some engine actions have guards");

    // `node`: that subtree only.
    let sub = view_of(cx, &view, Some("settings-sheet"), false).unwrap();
    assert_eq!(sub["root"]["id"], "settings-sheet");
    assert_eq!(sub["root"], *sheet);
    let missing = view_of(cx, &view, Some("no-such-node"), false);
    assert!(missing.unwrap_err().contains("no-such-node"));
}

#[gpui_kit::test]
fn view_disabled_follows_the_component(cx: &mut TestAppContext) {
    // A button disabled by `$.actions` in a plugin of its own.
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    ui_of(
        r#"ui.replace("App", function(_, ctx)
            return column { id = "root", children = {
                button { id = "back", label = "Back", action = "go_back",
                    disabled = not ctx.actions.go_back.enabled },
            } }
        end)"#,
    );
    cx.update(|window, cx| view.update(cx, |v, cx| v.plugins_changed(Vec::new(), window, cx)));
    let r = view_of(cx, &view, Some("back"), false).unwrap();
    let enabled = data(cx, &view)["actions"]["go_back"]["enabled"].clone();
    assert_eq!(r["root"]["disabled"], json!(enabled != true), "{r}");
    assert_eq!(r["root"]["label"], "Back");
}

/// The engine decides whether an action can run: a button, a textarea's
/// `submit`, a menu item and a key bound to an action `$.actions` refuses
/// are disabled although the UI's `disabled` and `when` say
/// otherwise, and `view` says so with the reason.
#[gpui_kit::test]
fn the_engine_refusal_disables_what_runs_the_action(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    ui_of(
        r#"ui.replace("App", function(_, ctx)
            return column { id = "root", children = {
                button { id = "stop", label = "Stop", action = "abort", disabled = ctx.data.session.open == true },
                textarea { id = "field", submit = "send_prompt", keys = { { key = "alt-up", action = "dequeue" } } },
                menu_button { id = "menu", icon = "list", items = {
                    { label = "Back", action = "go_back" },
                    { label = "Filter", action = "reset_filter" },
                } },
            } }
        end)
        ui.command { id = "stop", shortcut = "cmd-k", run = "abort",
            enabled = function(ctx) return ctx.data.session.writable end }"#,
    );
    cx.update(|window, cx| view.update(cx, |v, cx| v.plugins_changed(Vec::new(), window, cx)));
    redraw(cx, &view);
    // No session is open: abort, send_prompt, dequeue and go_back are
    // refused; reset_filter is not.
    let d = data(cx, &view);
    for name in ["abort", "send_prompt", "dequeue", "go_back"] {
        assert_eq!(d["actions"][name]["enabled"], false, "{name}");
    }
    let r = view_of(cx, &view, None, false).unwrap();
    let node = |id: &str| {
        nodes_of(&r["root"])
            .into_iter()
            .find(|n| n["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("{id} in {r:#}"))
    };
    for id in ["stop", "field"] {
        let n = node(id);
        assert_eq!(n["disabled"], true, "{id}: {n}");
        let a = &n["actions"][0];
        assert_eq!(a["enabled"], false, "{id}: {a}");
        assert_eq!(a["reason"], "no session is open", "{id}: {a}");
    }
    // The textarea's key too, and the menu's Back but not its Filter.
    let field = node("field");
    let key = field["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["on"] == "key alt-up")
        .cloned()
        .unwrap();
    assert_eq!(key["enabled"], false, "{key}");
    let menu = node("menu");
    let items = menu["actions"].as_array().unwrap();
    assert_eq!(items[0]["enabled"], false, "{menu}");
    assert_eq!(items[1]["enabled"], true, "{menu}");
    let rows = cx.update(|_, cx| {
        view.update(cx, |v, cx| {
            let env = v.env(cx);
            let babysit_app_core::ui::NodeKind::MenuButton(p) = &v.layout.children[2].kind else {
                panic!()
            };
            crate::menu::entry_rows(&p.items, None, &env)
        })
    });
    let disabled: Vec<bool> = rows
        .iter()
        .filter_map(|r| match r {
            crate::menu::Row::Item { disabled, .. } => Some(*disabled),
            _ => None,
        })
        .collect();
    assert_eq!(disabled, [true, false]);
    assert!(!crate::menu::selectable(&rows[0]));
    // The key bound in `shortcuts` runs nothing: no "no session is open"
    // toast from resolving the abort (its `when` is about the session).
    view.update(cx, |v, cx| {
        std::rc::Rc::make_mut(&mut v.data)["session"]["writable"] = json!(true);
        cx.notify();
    });
    redraw(cx, &view);
    cx.simulate_keystrokes("cmd-k");
    cx.run_until_parked();
    let toasts = data(cx, &view)["view"]["toasts"].clone();
    assert_eq!(toasts, json!([]), "{toasts:#}");
}

/// `screenshot` renders the window's frame offscreen: the same pixels the
/// same hash, a change another; a node is its part of the window. Needs
/// a GPU renderer (Metal on the Mac); skipped where there is none.
#[test]
fn screenshot_hash_follows_what_is_shown() {
    use babysit_app_core::control::protocol::WindowQuery;
    use gpui_kit::{AppContext as _, HeadlessAppContext, size};
    if !matches!(gpui_kit::platform::current_headless_renderer(), Ok(Some(_))) {
        eprintln!("skipped: no headless renderer here");
        return;
    }
    let mut cx = HeadlessAppContext::with_platform(
        // Text is not drawn (the Mac's text system needs the main
        // thread): the box below changes what is shown.
        std::sync::Arc::new(gpui_kit::NoopTextSystem),
        std::sync::Arc::new(gpui_kit::assets::Assets),
        gpui_kit::platform::current_headless_renderer,
    );
    cx.update(gpui_kit::init);
    ui_of(
        r#"ui.replace("App", function(_, ctx)
            return column { id = "root", padding = 20, children = {
                column { id = "box", surface = "accent_band", width = 100, height = 50,
                    hidden = ctx.data.deck.list_loaded },
                column { id = "fill", grow = true },
            } }
        end)"#,
    );
    let mut entity = None;
    let handle = cx
        .open_window(size(px(400.), px(300.)), |window, cx| {
            let v = cx.new(|cx| {
                let mut v = WindowView::new(None, window, cx);
                v.show_data(
                    json!({"deck": {"list_loaded": false}}),
                    Default::default(),
                    window,
                    cx,
                );
                v
            });
            entity = Some(v.clone());
            v
        })
        .unwrap();
    let view = entity.unwrap();
    cx.run_until_parked();
    let shot = |cx: &mut HeadlessAppContext, node: Option<&str>| -> Value {
        let query = WindowQuery::Screenshot {
            node: node.map(str::to_owned),
            scale: None,
        };
        cx.update_window(handle.into(), |_, window, cx| {
            crate::inspect::answer(&view, query, window, cx)
        })
        .unwrap()
        .unwrap()
    };
    let a = shot(&mut cx, None);
    let b = shot(&mut cx, None);
    assert!(a["png_base64"].as_str().is_some_and(|p| !p.is_empty()));
    assert_eq!(a["screen_hash"], b["screen_hash"], "nothing changed");
    let scale = a["scale"].as_f64().unwrap();
    assert_eq!(a["width"].as_f64().unwrap(), (400. * scale).round());
    // A node: its bounds only.
    let part = shot(&mut cx, Some("box"));
    assert!(part["width"].as_u64() < a["width"].as_u64(), "{part}");
    assert!(part["height"].as_u64() < a["height"].as_u64(), "{part}");
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.show_data(
                json!({"deck": {"list_loaded": true}}),
                Default::default(),
                window,
                cx,
            )
        })
    })
    .unwrap();
    cx.run_until_parked();
    let c = shot(&mut cx, None);
    assert_ne!(a["screen_hash"], c["screen_hash"], "the box is gone");
}

/// What `$.session.can_abort` said: abort can run (`$.actions.abort`) and
/// a run streams, as the built-in UI's Stop and keys read it.
fn can_abort(d: &Value) -> bool {
    d["actions"]["abort"]["enabled"] == true && d["current"]["streaming"] == true
}

/// While text is selected (iOS) the list holds still (`hold_lists`): what
/// comes in at its end moves nothing, also in a list that was at its end.
#[gpui_kit::test]
fn a_held_list_stays_while_output_comes_in(cx: &mut TestAppContext) {
    ui_of(
        r#"ui.replace("App", function(_, ctx)
            return column { id = "root", grow = true, children = {
                virtual_list { id = "list", items = ctx.data.sessions, follow_tail = true },
            } }
        end)
        ui.replace("RawRow", function(item)
            return column { id = "row", children = { text { id = "t", text = item.text } } }
        end)"#,
    );
    let (view, cx) = bare_window(cx);
    let show = |cx: &mut VisualTestContext, count: u64| {
        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                let data = json!({"sessions": rows(0..count, "r")});
                v.show_data(data, Default::default(), window, cx)
            })
        });
        redraw(cx, &view);
    };
    let hold = |cx: &mut VisualTestContext| {
        view.read_with(cx, |v, _| v.lists["list"].state.pause_following_tail())
    };
    show(cx, 200);
    let end = scroll_top(cx, &view, "list");
    assert_eq!(end.0, 200, "at its end");
    hold(cx);
    let held = scroll_top(cx, &view, "list");
    assert!(held.0 < 200, "the first item shown: {held:?}");
    for count in [203, 206] {
        show(cx, count);
        hold(cx);
        assert_eq!(scroll_top(cx, &view, "list"), held);
    }
}

/// [`bare_window`] inside GPUI Kit's root, which keeps the texts that can
/// be selected (the app's own window has it).
fn rooted_window(cx: &mut TestAppContext) -> (Entity<WindowView>, &mut VisualTestContext) {
    use gpui_kit::AppContext as _;
    cx.update(gpui_kit::init);
    let mut shown = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| WindowView::new(None, window, cx));
        shown = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    (shown.unwrap(), cx)
}

/// The texts UIKit may select in the window's last frame.
fn painted_texts() -> Vec<crate::text_document::Doc> {
    crate::text_document::PAINTED.with_borrow(|texts| {
        texts
            .iter()
            .map(|t| crate::text_document::Doc::new(t.bounds.origin, t.runs.clone()))
            .collect()
    })
}

/// UIKit's selection lies over the whole window: on a touch screen only the
/// texts nothing covers can be selected.
#[gpui_kit::test]
fn a_sheet_leaves_only_its_own_text_selectable(cx: &mut TestAppContext) {
    ui_of(
        r#"ui.replace("App", function(_, ctx)
            local app = ctx.data.app
            return column { id = "root", grow = true, children = {
                text { id = "page", text = "page" },
                app and app.sheets.rename and sheet { id = "sheet", children = {
                    text { id = "in-sheet", text = "sheet" },
                } },
            } }
        end)"#,
    );
    let (view, cx) = rooted_window(cx);
    let mut texts = |touch: bool, sheet: bool| {
        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.touch = touch;
                v.show_data(
                    json!({"app": {"sheets": {"rename": sheet}}}),
                    Default::default(),
                    window,
                    cx,
                );
            })
        });
        redraw(cx, &view);
        painted_texts()
            .into_iter()
            .map(|d| d.text)
            .collect::<Vec<_>>()
    };
    assert_eq!(texts(true, false), ["page"]);
    assert_eq!(texts(true, true), ["sheet"]);
    // The text of a closed sheet is gone with it.
    assert_eq!(texts(true, false), ["page"]);
    let mut both = texts(false, true);
    both.sort();
    assert_eq!(both, ["page", "sheet"], "the Mac selects as before");
}

/// A Markdown reply as UIKit reads it: a paragraph's pieces join, a table's
/// cells are apart, and each character is found where it is painted, also
/// the first one of a wrapped row.
#[gpui_kit::test]
fn a_painted_text_reads_as_one_document(cx: &mut TestAppContext) {
    let paragraph = "one two `three` four 日本語 five six seven eight nine ten eleven twelve";
    let plain = "A plain paragraph is one run of text that wraps at the width of the page.";
    let markdown = format!("{paragraph}\n\n{plain}\n\n| a | b |\n|---|---|\n| c | d |\n");
    ui_of(&format!(
        r#"ui.replace("App", function()
            return column {{ id = "root", width = 220, children = {{
                markdown {{ id = "md", text = {} }},
            }} }}
        end)"#,
        json!(markdown)
    ));
    let (view, cx) = rooted_window(cx);
    redraw(cx, &view);
    // The Markdown is parsed aside.
    redraw(cx, &view);
    let docs = painted_texts();
    let doc = docs.first().expect("the reply is selectable");
    let read = paragraph.replace('`', "");
    assert_eq!(doc.text, format!("{read}\n{plain}\na\tb\nc\td"));
    let units = read.encode_utf16().count();
    assert_eq!(doc.paragraph(3), 0..units);
    assert_eq!(doc.slice(doc.paragraph(units + 1)), plain);
    let table = units + 1 + plain.len() + 1;
    assert_eq!(doc.slice(doc.paragraph(table)), "a\tb");

    let left = doc.rects(0..1)[0].left();
    let mut row_starts = 0;
    for ix in (0..units).chain(units + 1..table - 1) {
        let rects = doc.rects(ix..ix + 1);
        let [rect] = rects[..] else {
            panic!("one rect for the character {ix}: {rects:?}");
        };
        assert_eq!(doc.character_at(rect.center()), ix);
        assert_eq!(doc.caret(ix).unwrap().origin, rect.origin);
        if rect.left() == left && ix > units + 1 {
            row_starts += 1;
        }
    }
    assert!(row_starts > 0, "the plain paragraph wraps");
}

/// A font is chosen with one click in the Mac's Settings sheet, also after
/// the list was scrolled or searched, with a frame drawn between the press
/// and the release. The window is active, as GPUI reports a blur only then:
/// a press that moved focus to the sheet's selectable text behind the list
/// closed it before the release, and the click was lost.
#[gpui_kit::test]
fn a_font_is_chosen_with_one_click(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::snapshots;
    use gpui_kit::{Modifiers, MouseButton, ScrollDelta, ScrollEvent, point, px};
    let fake = Fake::new();
    let (view, cx) = open_rooted_window(cx, &fake);
    cx.update(|window, cx| {
        super::bind_keys(cx);
        window.activate_window();
    });
    cx.run_until_parked();
    assert!(cx.update(|window, _| window.is_window_active()));
    live_s1(cx, &view, &fake);
    redraw(cx, &view);
    cx.simulate_keystrokes("cmd-,");
    answered(cx, &view);
    let fonts: Vec<String> = (0..200).map(|i| format!("Font {i:03}")).collect();
    view.update(cx, |v, _| {
        v.report(babysit_app_core::engine::Report::Fonts(fonts))
    });
    settle(cx, &view, "the fonts", |v, _| {
        v.data()["app"]["settings_info"]["fonts"]
            .as_array()
            .is_some_and(|f| f.len() == 201)
    });
    redraw(cx, &view);
    // The visible rows of the open list, from the top.
    let rows = |cx: &mut VisualTestContext| {
        let mut rows: Vec<_> = cx.update(|window, _| {
            snapshots(window)
                .into_iter()
                .filter(|e| e.visible() && format!("{:?}", e.path().last()).contains("list-item"))
                .map(|e| (e.label().unwrap_or_default().to_owned(), e.bounds()))
                .collect()
        });
        rows.sort_by(|a, b| a.1.top().partial_cmp(&b.1.top()).unwrap());
        rows
    };
    for (search, wheel) in [
        (None, 0.),
        (None, -400.),
        (None, -40.),
        (Some("Font 15"), 0.),
        (Some("Font 1"), -200.),
    ] {
        let case = format!("searched {search:?}, scrolled {wheel}");
        let trigger = cx.update(|window, _| {
            snapshots(window)
                .iter()
                .find(|e| {
                    format!("{:?}", e.path()).contains("settings-ui-font")
                        && e.path().last() == Some(&"input".into())
                })
                .expect("the font select")
                .bounds()
                .center()
        });
        cx.simulate_click(trigger, Modifiers::default());
        redraw(cx, &view);
        if let Some(text) = search {
            cx.simulate_input(text);
            redraw(cx, &view);
        }
        if wheel != 0. {
            let over = rows(cx)[3].1.center();
            cx.simulate_mouse_move(over, None, Modifiers::default());
            cx.simulate_event(ScrollEvent {
                position: over,
                delta: ScrollDelta::Pixels(point(px(0.), px(wheel))),
                ..Default::default()
            });
            redraw(cx, &view);
        }
        let (font, row) = rows(cx).swap_remove(4);
        assert!(font.starts_with("Font "), "{case}: {font:?}");
        assert_ne!(select_value(cx, &view, "settings-ui-font"), font, "{case}");
        cx.simulate_mouse_move(row.center(), None, Modifiers::default());
        cx.simulate_mouse_down(row.center(), MouseButton::Left, Modifiers::default());
        redraw(cx, &view);
        assert!(!rows(cx).is_empty(), "{case}: the press closed the list");
        cx.simulate_mouse_up(row.center(), MouseButton::Left, Modifiers::default());
        answered(cx, &view);
        redraw(cx, &view);
        assert!(rows(cx).is_empty(), "{case}: the list closes");
        assert_eq!(ui_sheet(cx, &view, "settings")["ui_font"], font, "{case}");
    }
}

/// A plugin alone puts the session list on the right; its left edge is
/// dragged then, and dragging it left makes it wider.
#[gpui_kit::test]
fn a_plugin_moves_the_list_to_the_right(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    ui_of(
        r#"
        ui.replace("Sidebar", function(props, ctx, original)
          local list = original()
          list.separator = { "left" }
          list.resizable = { min = 200, leave = 400, edge = "left" }
          return list
        end)
        ui.replace("App", function()
          return row { id = "root", grow = true, children = {
            component("Main"), component("Sidebar"), component("Toasts"), component("Sheets"),
          } }
        end)
        "#,
    );
    let (view, cx) = bare_window(cx);
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(1200.), gpui_kit::px(800.)));
    redraw(cx, &view);
    let bounds = |cx: &mut VisualTestContext, id: &str| {
        cx.update(|window, _| find(window, &[], &id.to_owned().into()).expect(id).bounds())
    };
    let main = bounds(cx, "main");
    let list = bounds(cx, "sidebar");
    assert_eq!(main.right(), list.left());
    assert_eq!(f32::from(list.right()), 1200.);
    let edge = gpui_kit::point(list.left() + gpui_kit::px(1.), list.center().y);
    let to = gpui_kit::point(edge.x - gpui_kit::px(60.), edge.y);
    cx.simulate_mouse_down(edge, gpui_kit::MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(to, Some(gpui_kit::MouseButton::Left), Modifiers::default());
    cx.simulate_mouse_move(to, Some(gpui_kit::MouseButton::Left), Modifiers::default());
    cx.simulate_mouse_up(to, gpui_kit::MouseButton::Left, Modifiers::default());
    redraw(cx, &view);
    let wider = bounds(cx, "sidebar");
    assert_eq!(
        f32::from(wider.size.width),
        f32::from(list.size.width) + 60.
    );
}

/// A plugin alone hides the list and opens it with a key.
#[gpui_kit::test]
fn a_plugin_opens_the_list_with_a_key(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    ui_of(
        r#"
        local open = ui.state("open", false)
        ui.replace("Sidebar", function(props, ctx, original)
          return if open.get() then original() else nil
        end)
        ui.command { id = "list", title = "Show List", shortcut = "cmd-shift-l", run = function()
          open.set(not open.get())
        end }
        "#,
    );
    let (view, cx) = bare_window(cx);
    cx.update(|_, cx| super::bind_keys(cx));
    redraw(cx, &view);
    let shown = |cx: &mut VisualTestContext| {
        cx.update(|window, _| find(window, &[], &"sidebar".to_owned().into()).is_some())
    };
    assert!(!shown(cx));
    cx.simulate_keystrokes("cmd-shift-l");
    redraw(cx, &view);
    assert!(shown(cx));
    cx.simulate_keystrokes("cmd-shift-l");
    redraw(cx, &view);
    assert!(!shown(cx));
}

/// Plugins choose the sessions of the list, their order and their groups,
/// and a state of theirs changes it.
#[gpui_kit::test]
fn plugins_say_what_the_list_shows(cx: &mut TestAppContext) {
    ui_of(
        r#"
        local only = ui.state("only", nil)
        ui.replace("SessionFilter", function(s, ctx, original)
          return if only.get() then s.id == only.get() else original()
        end)
        ui.replace("SessionOrder", function(s) return s.id end)
        ui.replace("SessionGroup", function(s)
          return if s.id == "s1" then "First" else nil
        end)
        ui.command { id = "only-s2", title = "Only s2", shortcut = "cmd-shift-l", run = function()
          only.set("s2")
        end }
        "#,
    );
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    redraw(cx, &view);
    let keys = |v: &WindowView| -> Vec<String> {
        let rows = v.data()["sessions"].as_array().unwrap().clone();
        rows.iter()
            .map(|r| r["key"].as_str().unwrap().to_owned())
            .collect()
    };
    settle(cx, &view, "the groups", |v, _| {
        keys(v)[..2] == ["group:First", "local/s1"]
    });
    view.read_with(cx, |v, _| {
        let all = keys(v);
        assert!(!all[2..].contains(&"local/s1".to_owned()), "{all:?}");
    });
    // A group of a plugin closes as the others do.
    let group = json!({"group": "First"});
    action(cx, &view, json!("toggle_group"), Some(group));
    settle(cx, &view, "the closed group", |v, _| {
        !keys(v).contains(&"local/s1".to_owned())
    });
    cx.simulate_keystrokes("cmd-shift-l");
    redraw(cx, &view);
    settle(cx, &view, "s2 alone", |v, _| {
        keys(v).iter().filter(|k| k.starts_with("local/")).count() == 1
            && keys(v).contains(&"local/s2".to_owned())
    });
}

/// `ui.view`, timers, and what handlers wait for, in a window.
#[gpui_kit::test]
fn plugins_open_views_and_wait_for_work(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    // One answer over HTTP.
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let at = server.local_addr().unwrap();
    std::thread::spawn(move || {
        use std::io::{Read as _, Write as _};
        let (mut c, _) = server.accept().unwrap();
        let mut asked = [0; 4096];
        let n = c.read(&mut asked).unwrap();
        let asked = String::from_utf8_lossy(&asked[..n]).to_lowercase();
        let ok = asked.starts_with("post /x") && asked.contains("x-mine: yes");
        let body = if ok { r#"{"n": 7}"# } else { r#"{"n": 0}"# };
        let _ = write!(
            c,
            "HTTP/1.1 201 Created\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    });
    ui_of(&format!(
        r#"
        local said = ui.state("said", "")
        local ticks = ui.state("ticks", 0)
        ui.every(0.1, function() ticks.set(ticks.get() + 1) end)
        ui.view {{ id = "mine", title = "Mine", view = function()
          return column {{ id = "body", children = {{
            text {{ id = "said-text", text = said.get() }},
            if ticks.get() > 1 then text {{ id = "ticked", text = "ticked" }} else nil,
          }} }}
        end }}
        ui.command {{ id = "go", title = "Go", shortcut = "cmd-shift-l", run = function(app)
          app.open_view("mine")
          local out = app.exec({{ "echo", "hello" }})
          local res = app.fetch("http://{at}/x", {{
            method = "POST", headers = {{ ["X-Mine"] = "yes" }}, body = "b",
          }})
          said.set(`{{(out.stdout:gsub("\n", ""))}} {{res.status}} {{app.json.decode(res.body).n}}`)
        end }}
        "#
    ));
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    redraw(cx, &view);
    cx.simulate_keystrokes("cmd-shift-l");
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        redraw(cx, &view);
        cx.executor().advance_clock(Duration::from_millis(100));
        let shown = view.read_with(cx, |v, _| format!("{:?}", v.layout));
        if shown.contains("hello 201 7") && shown.contains("ticked") {
            break;
        }
        let problems = babysit_app_core::ui::script::current().problems();
        assert!(Instant::now() < end, "{problems:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    redraw(cx, &view);
    let has = |cx: &mut VisualTestContext, id: &str| {
        cx.update(|window, _| find(window, &[], &id.to_owned().into()).is_some())
    };
    assert!(has(cx, "view-close") && !has(cx, "main"));
    let close = cx.update(|window, _| {
        let id = "view-close".to_owned().into();
        find(window, &[], &id).unwrap().bounds().center()
    });
    cx.simulate_click(close, Modifiers::default());
    redraw(cx, &view);
    assert!(!has(cx, "view-close") && has(cx, "main"));
}

/// Two conversations side by side, by a plugin alone: each view has its
/// session's transcript, its own text field and its own commands.
#[gpui_kit::test]
fn a_plugin_shows_two_conversations_side_by_side(cx: &mut TestAppContext) {
    ui_of(
        r#"
        local beside = ui.state("beside", "local/s2")
        ui.command { id = "swap", title = "Swap", shortcut = "cmd-shift-l", run = function()
          beside.set(nil)
        end }
        ui.replace("App", function(_, ctx)
          return row { id = "root", grow = true, children = {
            component("Main"),
            beside.get() and session_view { id = "second", session = beside.get() },
            component("Sheets"),
          } }
        end)
        "#,
    );
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.update(|_, cx| super::bind_keys(cx));
    cx.simulate_resize(gpui_kit::size(px(1400.), px(800.)));
    redraw(cx, &view);
    settle(cx, &view, "s2 to connect", |_, _| {
        !fake.written("s2", "get_state").is_empty()
    });
    fake.sync_of("s2");
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "s1"}),
        None,
    );
    settle(cx, &view, "s1 to connect", |_, _| {
        !fake.written("s1", "get_state").is_empty()
    });
    fake.sync_of("s1");
    let second = view.read_with(cx, |v, _| v.panes["second"].clone());
    for (v, id) in [(&view, "s1"), (&second, "s2")] {
        settle(cx, v, id, |v, _| {
            v.data()["session"]["id"] == id && v.data()["session"]["connected"] == true
        });
    }
    for id in ["s1", "s2"] {
        fake.output_of(
            id,
            &json!({"type": "message_end", "message":
            {"role": "user", "content": format!("said in {id}")}}),
        );
    }
    for (v, id, other) in [(&view, "s1", "s2"), (&second, "s2", "s1")] {
        settle(cx, v, "its message", |v, _| {
            let items = v.data()["current"]["items"].to_string();
            assert!(!items.contains(&format!("said in {other}")));
            items.contains(&format!("said in {id}")) && v.list_item_count("transcript") > 0
        });
    }
    redraw(cx, &view);
    // The window's own composer has focus; a click gives it to the other.
    assert!(focused(cx, &view, "input") && !focused(cx, &second, "input"));
    let at = point(px(1200.), px(300.));
    cx.simulate_click(at, Modifiers::default());
    redraw(cx, &view);
    redraw(cx, &view);
    assert!(focused(cx, &second, "input") && !focused(cx, &view, "input"));
    cx.simulate_input("to two");
    cx.simulate_keystrokes("enter");
    settle(cx, &second, "the prompt in s2", |_, _| {
        !fake.written("s2", "prompt").is_empty()
    });
    assert_eq!(fake.written("s2", "prompt")[0]["message"], "to two");
    assert!(fake.written("s1", "prompt").is_empty());

    // An image opened in the second one shows once, over the whole window,
    // and gives the focus back to the second one.
    open_preview(cx, &second, (400., 300.));
    view.read_with(cx, |v, _| assert!(v.layer_shown()));
    second.read_with(cx, |v, _| assert!(!v.layer_shown()));
    let image = drawn(cx, "image-preview-image").expect("the image");
    assert!((image.center().x - px(700.)).abs() < px(1.));
    cx.simulate_input("x");
    cx.simulate_keystrokes("escape");
    redraw(cx, &view);
    redraw(cx, &view);
    view.read_with(cx, |v, _| assert!(!v.layer_shown()));
    assert!(focused(cx, &second, "input") && !focused(cx, &view, "input"));
    assert_eq!(input_text(cx, &second, "input"), "");
    set_input(cx, &view, "input", "to one");
    cx.update(|window, cx| view.update(cx, |v, cx| v.submit("input", window, cx)));
    settle(cx, &view, "the prompt in s1", |_, _| {
        !fake.written("s1", "prompt").is_empty()
    });
    assert_eq!(fake.written("s1", "prompt")[0]["message"], "to one");
    assert_eq!(fake.written("s2", "prompt").len(), 1);
    // What is typed there and not sent stays when the view goes.
    set_input(cx, &second, "input", "a draft");
    cx.simulate_keystrokes("cmd-shift-l");
    redraw(cx, &view);
    view.read_with(cx, |v, _| {
        assert!(v.panes.is_empty());
        let s2 = SessionRef::new("local", "s2");
        assert_eq!(v.drafts.get(&s2).map(String::as_str), Some("a draft"));
    });
}

/// A process's log always beside the conversation, by a plugin alone.
#[gpui_kit::test]
fn a_plugin_keeps_a_log_beside(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    ui_of(
        r#"
        ui.replace("App", function(_, ctx)
          return row { id = "root", grow = true, children = {
            component("Main"),
            session_view {
              id = "log-beside", session = { host = "local", id = "job" },
              view = "LogView", props = { always = true },
            },
          } }
        end)
        "#,
    );
    let fake = Fake::new();
    fake.rows.lock().unwrap().push(
        SessionInfo::from_value(json!({"id": "job", "host": "local", "state": "running",
            "started_at": "2020-01-01T00:00:00Z", "cmd": ["make", "all"]}))
        .unwrap(),
    );
    let (view, cx) = open_window(cx, &fake, None);
    cx.simulate_resize(gpui_kit::size(px(1400.), px(800.)));
    redraw(cx, &view);
    let log = view.read_with(cx, |v, _| v.panes["log-beside"].clone());
    settle(cx, &log, "the log to be read", |_, _| {
        fake.outputs.lock().unwrap().contains_key("job")
    });
    fake.outputs.lock().unwrap()["job"]
        .unbounded_send(b"compiling\nlinking\n".to_vec())
        .unwrap();
    settle(cx, &log, "the lines", |v, _| {
        v.data()["log"]["lines"].to_string().contains("linking") && v.list_item_count("log") >= 2
    });
    redraw(cx, &view);
    let id = "log-area".to_owned().into();
    assert!(cx.update(|window, _| find(window, &[], &id).is_some()));
    // The window's own session is another.
    view.read_with(cx, |v, _| assert_ne!(v.data()["session"]["id"], "job"));
}

/// A `scroll` has a scrollbar: dragging its thumb scrolls the children,
/// as the wheel does.
#[gpui_kit::test]
fn a_scroll_has_a_scrollbar(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;
    use gpui_kit::{Modifiers, MouseButton, point, px, size};
    ui_of(
        r#"ui.replace("App", function()
            local rows = {}
            for i = 1, 50 do
                table.insert(rows, row { id = `r{i}`, height = 40 })
            end
            return column { id = "root", grow = true, children = {
                row { id = "above", height = 50 },
                scroll { id = "rows", grow = true, children = rows },
            } }
        end)"#,
    );
    let (view, cx) = bare_window(cx);
    cx.simulate_resize(size(px(400.), px(450.)));
    redraw(cx, &view);
    let top = |cx: &mut VisualTestContext| {
        cx.update(|window, _| {
            find(window, &[], &"r1".into())
                .expect("the first row")
                .bounds()
                .top()
        })
    };
    assert_eq!(top(cx), px(50.));

    // The wheel.
    cx.simulate_event(ScrollEvent {
        position: point(px(100.), px(200.)),
        delta: ScrollDelta::Pixels(point(px(0.), px(-120.))),
        ..Default::default()
    });
    redraw(cx, &view);
    assert_eq!(top(cx), px(-70.));
    cx.simulate_event(ScrollEvent {
        position: point(px(100.), px(200.)),
        delta: ScrollDelta::Pixels(point(px(0.), px(120.))),
        ..Default::default()
    });
    redraw(cx, &view);
    assert_eq!(top(cx), px(50.));

    // The thumb, at the right edge.
    let none = Modifiers::default();
    let at = |y: f32| point(px(395.), px(y));
    cx.simulate_mouse_move(at(70.), None, none);
    redraw(cx, &view);
    cx.simulate_mouse_down(at(70.), MouseButton::Left, none);
    cx.simulate_mouse_move(at(170.), Some(MouseButton::Left), none);
    redraw(cx, &view);
    cx.simulate_mouse_up(at(170.), MouseButton::Left, none);
    assert!(top(cx) < px(-200.), "dragged to {:?}", top(cx));
}

/// The engine makes `$.all_sessions` only while a plugin needs it: loaded
/// later, it gets every session and its rules hold; gone, they go.
#[gpui_kit::test]
fn all_sessions_are_there_for_a_plugin_that_reads_them(cx: &mut TestAppContext) {
    use babysit_app_core::ui::script::{Plugin, Script, install};
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    assert!(data(cx, &view)["all_sessions"].is_null());
    let shown = items_len(&data(cx, &view), "/sessions");
    let load = |text: &str, cx: &mut VisualTestContext| {
        let plugins: Vec<Plugin> = (!text.is_empty())
            .then(|| Plugin::new("p.luau", text))
            .into_iter()
            .collect();
        let script = Script::load(&plugins, None);
        assert_eq!(script.problems(), []);
        install(std::rc::Rc::new(script));
        cx.update(|window, cx| view.update(cx, |v, cx| v.plugins_changed(Vec::new(), window, cx)));
    };
    load(
        r#"
        local ui = require("babysit/ui")
        ui.replace("SessionFilter", function() return false end)
        "#,
        cx,
    );
    settle(cx, &view, "no session shows", |v, _| {
        v.data()["all_sessions"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
            && items_len(v.data(), "/sessions") < shown
    });
    load("", cx);
    settle(cx, &view, "the filter's sessions", |v, _| {
        v.data()["all_sessions"].is_null() && items_len(v.data(), "/sessions") == shown
    });
}

/// What a plugin adds to the header, and its commands, are on a touch
/// screen too, in both widths.
#[gpui_kit::test]
fn a_plugin_reaches_the_touch_header(cx: &mut TestAppContext) {
    use babysit_app_core::ui::script::{self, Plugin, Script};
    let fake = Fake::new();
    let (view, cx) = open_window_with(cx, &fake, None, None, true);
    let open = json!({"name": "open_session", "host": "local", "session": "s1"});
    action(cx, &view, open, None);
    settle(cx, &view, "the session", |v, _| {
        v.current_session().is_some()
    });
    let code = r#"
        local ui = require("babysit/ui")
        local n = ui.state("n", 0)
        ui.add("session.header", { id = "mine", view = function()
          return button { id = "mine", label = `n{n.get()}`, on_press = function() n.set(n.get() + 1) end }
        end })
        ui.command { id = "mine", title = "Mine", run = function() n.set(n.get() + 1) end }
    "#;
    script::install(std::rc::Rc::new(Script::load(
        &[Plugin::new("mine.luau", code)],
        None,
    )));
    cx.update(|window, cx| view.update(cx, |v, cx| v.plugins_changed(Vec::new(), window, cx)));
    for width in [390., 1024.] {
        cx.simulate_resize(gpui_kit::size(gpui_kit::px(width), gpui_kit::px(844.)));
        redraw(cx, &view);
        let layout = view.read_with(cx, |v, _| format!("{:?}", v.layout));
        for id in ["\"mine\"", "\"commands\"", "\"Mine\""] {
            assert!(layout.contains(id), "{id} at {width}");
        }
    }
    let label = |cx: &mut VisualTestContext, label: &str| {
        let layout = view.read_with(cx, |v, _| format!("{:?}", v.layout));
        assert!(layout.contains(&format!("\"{label}\"")), "{label}");
    };
    label(cx, "n0");
    click_on(cx, &view, "mine");
    label(cx, "n1");
    // The command, from its menu.
    let y = center_of(cx, &view, "mine").y;
    let at = gpui_kit::point(gpui_kit::px(1024. - 26.), y);
    cx.simulate_click(at, Modifiers::default());
    redraw(cx, &view);
    view.read_with(cx, |v, _| {
        let menu = v.context_menu.as_ref().expect("the menu");
        assert_eq!(menu.entries[0].label.as_deref(), Some("Mine"));
    });
    settle_preview(cx, &view);
    let item = gpui_kit::point(at.x - gpui_kit::px(60.), at.y + gpui_kit::px(50.));
    cx.simulate_click(item, Modifiers::default());
    redraw(cx, &view);
    label(cx, "n2");
    script::install(std::rc::Rc::new(Script::builtin()));
}

/// On an iPhone or iPad, Settings turns plugins on and off, and does not
/// make, edit or delete them; one that broke the window is turned off there.
#[gpui_kit::test]
fn on_touch_plugins_are_only_turned_on_and_off(cx: &mut TestAppContext) {
    use crate::plugins::PluginStore;
    use babysit_app_core::ui::script::{self, Script};
    let name = format!("babysit-app-touch-plugins-{}", std::process::id());
    let root = std::env::temp_dir().join(name);
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("plugins");
    std::fs::create_dir_all(&dir).unwrap();
    let mut store = PluginStore::load_in(root.clone(), dir.clone(), false);
    let fake = Fake::new();
    let (view, cx) = open_window_with(cx, &fake, None, None, true);
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(1024.), gpui_kit::px(1000.)));
    view.update(cx, |v, _| v.set_ui_plugins(store.data()));
    let mut follow = |cx: &mut VisualTestContext| {
        cx.update(|window, cx| view.update(cx, |v, cx| store.follow(v, window, cx)));
        redraw(cx, &view);
    };
    let shows = |cx: &mut VisualTestContext, what: &str| {
        redraw(cx, &view);
        view.read_with(cx, |v, _| format!("{:?}", v.layout).contains(what))
    };
    follow(cx);
    action(cx, &view, json!("show_settings"), None);
    settle(cx, &view, "Settings", |v, _| {
        format!("{:?}", v.layout).contains("settings-sheet")
    });
    // Without any there is nothing to do.
    assert!(!shows(cx, "settings-plugins"));
    action(cx, &view, json!("hide_settings"), None);

    let bad = "require(\"babysit/ui\").replace(\"App\", function() return nil end)";
    std::fs::write(dir.join("mine.luau"), bad).unwrap();
    follow(cx);
    view.update(cx, |v, cx| {
        v.follow_link(babysit_app_core::link::Link::Plugins, cx)
    });
    follow(cx);
    settle(cx, &view, "Settings without it", |v, _| {
        format!("{:?}", v.layout).contains("settings-plugins-paused")
    });
    assert!(shows(cx, "settings-plugin-0-switch"));
    assert!(!shows(cx, "settings-plugins-new"));
    assert!(!shows(cx, "settings-plugin-0-edit"));
    script::install(std::rc::Rc::new(Script::builtin()));
    let _ = std::fs::remove_dir_all(&root);
}

/// A plugin is made, edited, turned off and deleted in Settings on the Mac;
/// nothing is lost or replaced without a question.
#[gpui_kit::test]
fn plugins_are_made_and_edited_in_settings(cx: &mut TestAppContext) {
    use crate::plugins::PluginStore;
    use babysit_app_core::ui::script::{self, Script};
    let name = format!("babysit-app-edit-{}", std::process::id());
    let root = std::env::temp_dir().join(name);
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("plugins");
    let file = |name: &str| std::fs::read_to_string(dir.join(name)).ok();
    let mut store = PluginStore::load_in(root.clone(), dir.clone(), false);
    let fake = Fake::new();
    let (view, cx) = open_window_with(cx, &fake, None, None, false);
    cx.simulate_resize(gpui_kit::size(gpui_kit::px(1024.), gpui_kit::px(1000.)));
    view.update(cx, |v, _| v.set_ui_plugins(store.data()));
    let mut follow = |cx: &mut VisualTestContext| {
        cx.update(|window, cx| view.update(cx, |v, cx| store.follow(v, window, cx)));
        redraw(cx, &view);
    };
    let shows = |cx: &mut VisualTestContext, what: &str| {
        redraw(cx, &view);
        view.read_with(cx, |v, _| format!("{:?}", v.layout).contains(what))
    };
    let field = |cx: &mut VisualTestContext, start: &str| {
        redraw(cx, &view);
        view.read_with(cx, |v, _| {
            let mut ids = v.inputs.iter().filter(|(id, _)| id.starts_with(start));
            ids.next().expect("the field").1.clone()
        })
    };
    let write = |cx: &mut VisualTestContext, start: &str, text: &str| {
        let state = field(cx, start);
        cx.update(|window, cx| state.update(cx, |s, cx| s.set_value(text.to_owned(), window, cx)));
        redraw(cx, &view);
    };
    follow(cx);
    action(cx, &view, json!("show_settings"), None);
    settle(cx, &view, "Settings", |v, _| {
        format!("{:?}", v.layout).contains("settings-plugins-new")
    });

    // A new one needs a name; then it runs at once.
    click_on(cx, &view, "settings-plugins-new");
    click_on(cx, &view, "plugin-save");
    assert!(shows(cx, "Give it a name"));
    let code = "local ui = require(\"babysit/ui\")\nui.add(\"session.header\", { id = \"mine\", view = function() return text { id = \"mine\", text = \"it runs\" } end })";
    write(cx, "plugin-name-", "../out");
    click_on(cx, &view, "plugin-save");
    assert!(shows(cx, "Give it a name"));
    write(cx, "plugin-name-", " mine.luau ");
    write(cx, "plugin-text-", code);
    click_on(cx, &view, "plugin-save");
    settle(cx, &view, "the file", |_, _| file("mine.luau").is_some());
    assert_eq!(file("mine.luau").as_deref(), Some(code));
    follow(cx);
    assert_eq!(script::current().running(), ["mine.luau"]);

    // Saved again with a mistake: the sheet says so, and keeps the text.
    write(cx, "plugin-text-", "local = 1");
    click_on(cx, &view, "plugin-save");
    settle(cx, &view, "the mistake", |_, _| {
        file("mine.luau").as_deref() == Some("local = 1")
    });
    follow(cx);
    assert!(shows(cx, "plugin-error-0"));
    let now = field(cx, "plugin-text-");
    assert_eq!(now.read_with(cx, |s, _| s.value().to_string()), "local = 1");

    // A change from elsewhere, and one not saved, are asked about.
    std::fs::write(dir.join("mine.luau"), "-- theirs").unwrap();
    write(cx, "plugin-text-", "-- ours");
    click_on(cx, &view, "plugin-save");
    settle(cx, &view, "the question", |v, _| {
        format!("{:?}", v.layout).contains("changed since it was opened")
    });
    assert_eq!(file("mine.luau").as_deref(), Some("-- theirs"));
    click_on(cx, &view, "plugin-ask-cancel");
    click_on(cx, &view, "plugin-close");
    assert!(shows(cx, "Close without saving"));
    click_on(cx, &view, "plugin-ask-cancel");
    click_on(cx, &view, "plugin-save");
    settle(cx, &view, "the question again", |v, _| {
        format!("{:?}", v.layout).contains("changed since it was opened")
    });
    click_on(cx, &view, "plugin-ask-confirm");
    settle(cx, &view, "ours", |_, _| {
        file("mine.luau").as_deref() == Some("-- ours")
    });
    follow(cx);
    click_on(cx, &view, "plugin-close");
    assert!(shows(cx, "settings-sheet") && !shows(cx, "plugin-sheet"));

    // The same name again is refused.
    click_on(cx, &view, "settings-plugins-new");
    write(cx, "plugin-name-", "Mine");
    click_on(cx, &view, "plugin-save");
    settle(cx, &view, "the refusal", |v, _| {
        format!("{:?}", v.layout).contains("There is already mine.luau.")
    });
    click_on(cx, &view, "plugin-close");

    // One that takes the window away: the link opens Settings without it.
    let bad = "require(\"babysit/ui\").replace(\"App\", function() return nil end)";
    std::fs::write(dir.join("mine.luau"), bad).unwrap();
    follow(cx);
    assert!(!shows(cx, "settings-sheet"));
    action(cx, &view, json!("hide_settings"), None);
    view.update(cx, |v, cx| {
        v.follow_link(babysit_app_core::link::Link::Plugins, cx)
    });
    follow(cx);
    settle(cx, &view, "Settings without it", |v, _| {
        format!("{:?}", v.layout).contains("settings-plugins-paused")
    });
    assert!(script::current().running().is_empty());

    // Deleted after a question; closing Settings runs what is left.
    std::fs::create_dir_all(dir.join("b")).unwrap();
    std::fs::write(dir.join("b/init.luau"), "require(\"./x\")").unwrap();
    std::fs::write(dir.join("b/x.luau"), "return 1").unwrap();
    follow(cx);
    for (row, name) in [(1, "mine.luau"), (0, "b")] {
        click_on(cx, &view, &format!("settings-plugin-{row}-edit"));
        settle(cx, &view, "the plugin", |v, _| {
            format!("{:?}", v.layout).contains("plugin-delete")
        });
        click_on(cx, &view, "plugin-delete");
        assert!(dir.join(name).exists());
        click_on(cx, &view, "plugin-ask-confirm");
        settle(cx, &view, name, |_, _| !dir.join(name).exists());
        follow(cx);
    }
    assert!(!shows(cx, "settings-plugins-0-edit"));
    std::fs::write(dir.join("c.luau"), "").unwrap();
    action(cx, &view, json!("hide_settings"), None);
    follow(cx);
    assert_eq!(script::current().running(), ["c.luau"]);
    script::install(std::rc::Rc::new(Script::builtin()));
    let _ = std::fs::remove_dir_all(&root);
}

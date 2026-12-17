//! Integration test: a fake pi RPC server under local babysit.
//!
//! Covers opening a session from the end of its output (the window), live
//! streaming, commands and their responses, dialogs, and resuming by
//! offset after the attach connection drops in the middle of a line.
//!
//! Needs `babysit` on PATH (or `BABYSIT_APP_BABYSIT`) and `python3`. Without
//! babysit the test is skipped unless `BABYSIT_APP_REQUIRE_BABYSIT` is set (CI).

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::Result;
use babysit_app_core::driver::ConnState;
use babysit_app_core::pi::rpc::{DialogAnswer, Kind, Line, command};
use babysit_app_core::pi::sync::{Command, run_session};
use babysit_app_core::screen::Screen;
use babysit_app_core::transcript::{ItemBody, Transcript};
use babysit_app_core::transport::{
    Attachment, CliTransport, KeyedSend, LogFilter, LogStream, RemoteHost, RunSpec, SessionInfo,
    SessionRef, SessionScope, SessionStatus, Transport,
};
use babysit_app_core::update::Update;
use futures::channel::mpsc;
use futures::future::{Either, select};
use futures::io::AsyncRead;
use futures::{StreamExt, pin_mut};

/// Wraps the CLI transport; the first attach (when armed) ends in the middle
/// of the first line containing `needle`, as a dropped connection would.
struct CuttingTransport {
    inner: CliTransport,
    armed: Arc<AtomicBool>,
    /// The armed attach was cut.
    cut: Arc<AtomicBool>,
    needle: &'static [u8],
}

struct CutReader {
    inner: Pin<Box<dyn AsyncRead + Send>>,
    needle: &'static [u8],
    /// The end of what was delivered, to find a needle split across reads.
    carry: Vec<u8>,
    cut: Arc<AtomicBool>,
}

impl AsyncRead for CutReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.cut.load(Ordering::SeqCst) {
            return Poll::Ready(Ok(0));
        }
        let needle = self.needle;
        match self.inner.as_mut().poll_read(cx, buf) {
            Poll::Ready(Ok(n)) => {
                let mut seen = std::mem::take(&mut self.carry);
                let carried = seen.len();
                seen.extend_from_slice(&buf[..n]);
                if let Some(p) = seen.windows(needle.len()).position(|w| w == needle) {
                    self.cut.store(true, Ordering::SeqCst);
                    // Deliver a partial line: up to the middle of the needle
                    // (nothing more when that was delivered already).
                    let middle = p + needle.len() / 2;
                    return Poll::Ready(Ok(middle.saturating_sub(carried)));
                }
                let keep = seen.len().saturating_sub(needle.len() - 1);
                self.carry = seen.split_off(keep);
                Poll::Ready(Ok(n))
            }
            other => other,
        }
    }
}

impl Transport for CuttingTransport {
    async fn status(&self, s: &SessionRef) -> Result<SessionStatus> {
        self.inner.status(s).await
    }
    fn attach(&self, s: &SessionRef, since: u64) -> Result<Attachment> {
        let mut a = self.inner.attach(s, since)?;
        if self.armed.swap(false, Ordering::SeqCst) {
            a.reader = Box::pin(CutReader {
                inner: a.reader,
                needle: self.needle,
                carry: Vec::new(),
                cut: self.cut.clone(),
            });
        }
        Ok(a)
    }
    fn log(&self, s: &SessionRef, since: u64, follow: bool) -> Result<LogStream> {
        self.inner.log(s, since, follow)
    }
    fn log_with(
        &self,
        s: &SessionRef,
        since: u64,
        follow: bool,
        filter: &LogFilter,
    ) -> Result<LogStream> {
        self.inner.log_with(s, since, follow, filter)
    }
    fn log_flags(&self, host: &str) -> babysit_app_core::transport::LogFlags {
        self.inner.log_flags(host)
    }
    fn set_log_flags(&self, host: &str, flags: babysit_app_core::transport::LogFlags) {
        self.inner.set_log_flags(host, flags)
    }
    async fn screenshot(&self, s: &SessionRef) -> Result<Screen> {
        self.inner.screenshot(s).await
    }
    async fn list(&self, host: &str, scope: SessionScope) -> Result<Vec<SessionInfo>> {
        self.inner.list(host, scope).await
    }
    async fn hosts(&self, known: &[String]) -> Result<Vec<RemoteHost>> {
        self.inner.hosts(known).await
    }
    async fn run(&self, spec: &RunSpec) -> Result<SessionRef> {
        self.inner.run(spec).await
    }
    async fn kill(&self, s: &SessionRef) -> Result<()> {
        self.inner.kill(s).await
    }
}

fn babysit_available() -> bool {
    let program = std::env::var(CliTransport::ENV_OVERRIDE).unwrap_or_else(|_| "babysit".into());
    std::process::Command::new(program)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

struct Run {
    transcript: Transcript,
    updates: Vec<Update>,
}

/// Applies `u` to `t` as the engine does, without the history it keeps:
/// a window's lines are applied in order.
fn apply_update(t: &mut Transcript, u: &Update) {
    match u {
        Update::Window { frames, .. } => {
            for f in frames {
                Update::Frame {
                    bytes: f.bytes.clone(),
                    start: f.start,
                    end: f.end,
                }
                .apply_to(t);
            }
        }
        u => u.apply_to(t),
    }
}

/// The line of an [`Update::Frame`], parsed.
fn line_of(u: &Update) -> Option<Line> {
    match u {
        Update::Frame { bytes, .. } => Some(Line::parse(bytes)),
        _ => None,
    }
}

/// Whether `u` is a line of the output that settles a run.
fn settles(u: &Update) -> bool {
    matches!(line_of(u), Some(Line::Json(r)) if matches!(r.kind, Kind::AgentSettled { .. }))
}

fn assistant_texts(t: &Transcript) -> Vec<String> {
    t.items
        .iter()
        .filter(|i| matches!(i.body, ItemBody::Assistant { .. }))
        .map(|i| i.to_value()["text"].as_str().unwrap().to_owned())
        .collect()
}

fn user_texts(t: &Transcript) -> Vec<String> {
    t.items
        .iter()
        .filter_map(|i| match &i.body {
            ItemBody::User { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// Opens the session, waits until it is live, sends `prompt`, and runs until the
/// reply `echo: <prompt>` is complete and the run settled.
async fn open_and_prompt<T: Transport>(transport: &T, session: SessionRef, prompt: &str) -> Run {
    let (cmd_tx, cmd_rx) = mpsc::unbounded();
    let (up_tx, mut up_rx) = mpsc::unbounded();
    // Never fired: the session runs throughout.
    let (_end_tx, end_rx) = futures::channel::oneshot::channel();
    let driver = run_session(transport, session, cmd_rx, end_rx, up_tx);
    let want = format!("echo: {prompt}");
    let collector = async move {
        let mut run = Run {
            transcript: Transcript::new(),
            updates: Vec::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut sent = false;
        // After the run settled the driver asks for the state and the
        // session stats (the status line); the run ends with their answers
        // (and what is asked after them, see `until_quiet`).
        let mut settled = false;
        let mut refreshed = false;
        loop {
            let next = up_rx.next();
            let timer = async_io::Timer::at(deadline);
            pin_mut!(next, timer);
            let u = match select(next, timer).await {
                Either::Left((Some(u), _)) => u,
                Either::Left((None, _)) => panic!("driver ended early: {:#?}", run.updates),
                Either::Right(_) => panic!("timed out: {:#?}", run.transcript.items),
            };
            apply_update(&mut run.transcript, &u);
            let live = matches!(u, Update::Synced);
            if let Some(Line::Json(r)) = line_of(&u) {
                match &r.kind {
                    Kind::AgentSettled { .. } if sent => settled = true,
                    Kind::Response(resp)
                        if settled && resp.command.as_deref() == Some("get_session_stats") =>
                    {
                        refreshed = true
                    }
                    _ => {}
                }
            }
            run.updates.push(u);
            if live && !sent {
                let (cmd, _written) = Command::new(command::prompt(prompt, None));
                cmd_tx.unbounded_send(cmd).unwrap();
                sent = true;
            }
            if sent
                && refreshed
                && !run.transcript.streaming
                && assistant_texts(&run.transcript).last() == Some(&want)
                && run.transcript.items.iter().all(|i| {
                    !matches!(
                        i.body,
                        ItemBody::Assistant {
                            streaming: true,
                            ..
                        }
                    )
                })
            {
                break;
            }
        }
        until_quiet(&mut up_rx, &mut run).await;
        drop(cmd_tx); // closes the driver
        while let Some(u) = up_rx.next().await {
            apply_update(&mut run.transcript, &u);
            run.updates.push(u);
        }
        run
    };
    let (result, run) = futures::join!(driver, collector);
    result.expect("driver");
    run
}

/// Takes the updates that come until the session is quiet for a while. A
/// refresh asked while an earlier one was outstanding is sent once that is
/// answered (e.g. the thinking levels a reconnect's probe asked for, then
/// those after a run's `get_state`): a client closed before its answers
/// came would leave them in the output, after what it read.
async fn until_quiet(up_rx: &mut mpsc::UnboundedReceiver<Update>, run: &mut Run) {
    loop {
        let next = up_rx.next();
        let quiet = async_io::Timer::after(Duration::from_millis(500));
        pin_mut!(next, quiet);
        match select(next, quiet).await {
            Either::Left((Some(u), _)) => {
                apply_update(&mut run.transcript, &u);
                run.updates.push(u);
            }
            _ => break,
        }
    }
}

/// Runs a client of `session` until `step` returns true. `step` is called
/// after every update with what the client has so far, and may push pi
/// commands to send.
async fn client<T: Transport>(
    transport: &T,
    session: SessionRef,
    mut step: impl FnMut(&Run, &mut Vec<serde_json::Value>) -> bool,
) -> Run {
    let (cmd_tx, cmd_rx) = mpsc::unbounded();
    let (up_tx, mut up_rx) = mpsc::unbounded();
    let (_end_tx, end_rx) = futures::channel::oneshot::channel();
    let driver = run_session(transport, session, cmd_rx, end_rx, up_tx);
    let collector = async move {
        let mut run = Run {
            transcript: Transcript::new(),
            updates: Vec::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let next = up_rx.next();
            let timer = async_io::Timer::at(deadline);
            pin_mut!(next, timer);
            let u = match select(next, timer).await {
                Either::Left((Some(u), _)) => u,
                Either::Left((None, _)) => panic!("driver ended early: {:#?}", run.updates),
                Either::Right(_) => panic!("timed out: {:#?}", run.updates),
            };
            apply_update(&mut run.transcript, &u);
            run.updates.push(u);
            let mut send = Vec::new();
            let done = step(&run, &mut send);
            for rpc in send {
                let (cmd, _written) = Command::new(rpc);
                cmd_tx.unbounded_send(cmd).unwrap();
            }
            if done {
                break;
            }
        }
        until_quiet(&mut up_rx, &mut run).await;
        drop(cmd_tx);
        while let Some(u) = up_rx.next().await {
            apply_update(&mut run.transcript, &u);
            run.updates.push(u);
        }
        run
    };
    let (result, run) = futures::join!(driver, collector);
    result.expect("driver");
    run
}

/// The dialogs a transcript shows: (request id, method, pending).
fn dialogs(t: &Transcript) -> Vec<(String, String, bool)> {
    t.items
        .iter()
        .filter_map(|i| match &i.body {
            ItemBody::ExtensionDialog {
                request_id,
                method,
                response,
                ..
            } => Some((request_id.clone(), method.clone(), response.is_none())),
            _ => None,
        })
        .collect()
}

/// The `fake_answer` records: what fake pi received for each dialog.
fn fake_answers(run: &Run) -> Vec<serde_json::Value> {
    run.updates
        .iter()
        .filter_map(|u| match line_of(u) {
            Some(Line::Json(r)) if r.raw["type"] == "fake_answer" => {
                Some(r.raw["response"].clone())
            }
            _ => None,
        })
        .collect()
}

/// Dialogs pi asked before a client attached are found in the output
/// before its offset and answered, each with the response pi's RPC
/// documents; once the run settled, a later client shows none pending.
#[test]
fn dialogs_asked_before_attaching_are_answered() {
    if !babysit_available() {
        assert!(
            std::env::var_os("BABYSIT_APP_REQUIRE_BABYSIT").is_none(),
            "babysit is required but not found"
        );
        eprintln!("skipping: babysit not found");
        return;
    }
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_pi.py");
    let cli = CliTransport::new();
    let session = futures::executor::block_on(cli.run(&RunSpec {
        host: "local".into(),
        id: None,
        command: vec!["python3".into(), "-u".into(), script.into()],
    }))
    .expect("start fake pi");
    let methods = ["confirm", "select", "input", "editor"];
    let result = std::panic::catch_unwind(|| {
        futures::executor::block_on(async {
            // 1. A client asks for the dialogs and leaves without answering.
            let mut asked = false;
            let first = client(&cli, session.clone(), |run, send| {
                let synced = run.updates.iter().any(|u| matches!(u, Update::Synced));
                if synced && !asked {
                    asked = true;
                    send.push(command::prompt("/ask confirm select input editor", None));
                }
                dialogs(&run.transcript).len() == 4
            })
            .await;
            assert!(dialogs(&first.transcript).iter().all(|d| d.2));

            // 2. The next client attaches after them: they come from the
            // output before its offset (its window), pending, and it
            // answers each, once the dialogs report came (answered before
            // it, the run may settle before the scan reports them).
            let mut answered = false;
            let second = client(&cli, session.clone(), |run, send| {
                let reported = run.updates.iter().any(|u| matches!(u, Update::Dialogs(_)));
                if !answered && reported && dialogs(&run.transcript).len() == 4 {
                    answered = true;
                    for (id, method, _) in dialogs(&run.transcript) {
                        let answer = match method.as_str() {
                            "confirm" => DialogAnswer::Confirmed(true),
                            "select" => DialogAnswer::Value("Block".into()),
                            "input" => DialogAnswer::Value("Ada".into()),
                            _ => DialogAnswer::Value("draft\nmore".into()),
                        };
                        send.push(command::extension_ui_response(&id, &answer));
                    }
                }
                fake_answers(run).len() == 4 && run.updates.iter().any(settles)
            })
            .await;
            let found = second
                .updates
                .iter()
                .find_map(|u| match u {
                    Update::Dialogs(d) => Some(d.open.len()),
                    _ => None,
                })
                .expect("the dialogs from before the offset");
            assert_eq!(found, 4);
            // Reported once.
            assert_eq!(
                second
                    .updates
                    .iter()
                    .filter(|u| matches!(u, Update::Dialogs(_)))
                    .count(),
                1
            );
            let ids: Vec<String> = dialogs(&second.transcript)
                .into_iter()
                .map(|d| d.0)
                .collect();
            let expected_ids: Vec<String> = methods
                .iter()
                .enumerate()
                .map(|(i, m)| format!("ask-{m}-{i}"))
                .collect();
            assert_eq!(ids, expected_ids);
            assert_eq!(
                fake_answers(&second),
                [
                    serde_json::json!({"type": "extension_ui_response", "id": "ask-confirm-0", "confirmed": true}),
                    serde_json::json!({"type": "extension_ui_response", "id": "ask-select-1", "value": "Block"}),
                    serde_json::json!({"type": "extension_ui_response", "id": "ask-input-2", "value": "Ada"}),
                    serde_json::json!({"type": "extension_ui_response", "id": "ask-editor-3", "value": "draft\nmore"}),
                ]
            );
            // The run settled: pi no longer waits for any of them.
            assert!(dialogs(&second.transcript).iter().all(|d| !d.2));

            // 3. A later client finds them answered: none is pending (its
            // window shows them, resolved with their run).
            let third = client(&cli, session.clone(), |run, _| {
                run.updates.iter().any(|u| matches!(u, Update::Dialogs(_)))
            })
            .await;
            let found: Vec<usize> = third
                .updates
                .iter()
                .filter_map(|u| match u {
                    Update::Dialogs(d) => Some(d.open.len()),
                    _ => None,
                })
                .collect();
            assert_eq!(found, [0]);
            assert!(dialogs(&third.transcript).iter().all(|d| !d.2));
        })
    });
    futures::executor::block_on(cli.kill(&session)).expect("kill fake pi");
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// A dialog asked before attaching is found however many large responses
/// follow it: here `get_messages` responses holding the whole conversation
/// (one line, 700 KB each), as other clients (older versions of this app)
/// ask on every open. The window holds only the end of the last one; the
/// scan of the output before it reads past them. Each client is a fresh
/// driver, as after an app restart.
#[test]
fn dialogs_asked_before_large_responses_are_found() {
    if !babysit_available() {
        assert!(
            std::env::var_os("BABYSIT_APP_REQUIRE_BABYSIT").is_none(),
            "babysit is required but not found"
        );
        eprintln!("skipping: babysit not found");
        return;
    }
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_pi.py");
    let cli = CliTransport::new();
    let session = futures::executor::block_on(cli.run(&RunSpec {
        host: "local".into(),
        id: None,
        command: vec!["python3".into(), "-u".into(), script.into()],
    }))
    .expect("start fake pi");
    let result = std::panic::catch_unwind(|| {
        futures::executor::block_on(async {
            // 1. A large conversation, then a dialog nobody answers.
            let mut asked = false;
            client(&cli, session.clone(), |run, send| {
                let synced = run.updates.iter().any(|u| matches!(u, Update::Synced));
                if synced && !asked {
                    asked = true;
                    send.push(command::prompt("/big 700000", None));
                    send.push(command::prompt("/ask confirm", None));
                    // What other clients add to the output.
                    for _ in 0..3 {
                        send.push(serde_json::json!({"type": "get_messages"}));
                    }
                }
                dialogs(&run.transcript).len() == 1
                    && run.updates.iter().filter(|u| big(u)).count() == 3
            })
            .await;

            // 2.-4. Each later client finds it pending, before those
            // responses; the last one answers it.
            for n in 0..3 {
                let last = n == 2;
                let mut answered = false;
                let run = client(&cli, session.clone(), |run, send| {
                    let reported = run.updates.iter().any(|u| matches!(u, Update::Dialogs(_)));
                    if !last {
                        return reported;
                    }
                    if reported && !answered && dialogs(&run.transcript).iter().any(|d| d.2) {
                        answered = true;
                        send.push(command::extension_ui_response(
                            "ask-confirm-0",
                            &DialogAnswer::Confirmed(false),
                        ));
                    }
                    fake_answers(run).len() == 1
                })
                .await;
                let found: Vec<String> = run
                    .updates
                    .iter()
                    .filter_map(|u| match u {
                        Update::Dialogs(d) => Some(d.open.iter().map(|d| d.id().to_owned())),
                        _ => None,
                    })
                    .flatten()
                    .collect();
                assert_eq!(found, ["ask-confirm-0"], "client {}", n + 2);
                if last {
                    assert_eq!(
                        fake_answers(&run),
                        [serde_json::json!({"type": "extension_ui_response",
                            "id": "ask-confirm-0", "confirmed": false})]
                    );
                }
            }
            let status = cli.status(&session).await.expect("status");
            assert!(
                status.output_bytes > 3 * 700_000,
                "three large responses follow the dialog: {}",
                status.output_bytes
            );
        })
    });
    futures::executor::block_on(cli.kill(&session)).expect("kill fake pi");
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// A session with more output than the window opens from its end: the
/// window starts inside the output, the attach where it ends, and the
/// output before it (what scrolling up loads) joins it without a line lost
/// or read twice; lines after the attach follow.
#[test]
fn a_long_session_opens_from_its_end_and_joins_earlier_output() {
    if !babysit_available() {
        assert!(
            std::env::var_os("BABYSIT_APP_REQUIRE_BABYSIT").is_none(),
            "babysit is required but not found"
        );
        eprintln!("skipping: babysit not found");
        return;
    }
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_pi.py");
    let cli = CliTransport::new();
    let session = futures::executor::block_on(cli.run(&RunSpec {
        host: "local".into(),
        id: None,
        command: vec!["python3".into(), "-u".into(), script.into()],
    }))
    .expect("start fake pi");
    let numbered = |t: &Transcript| -> Vec<u32> {
        user_texts(t)
            .iter()
            .filter_map(|s| s.strip_prefix("line ")?.get(..5)?.parse().ok())
            .collect()
    };
    let result = std::panic::catch_unwind(|| {
        futures::executor::block_on(async {
            // 1. Long output.
            let mut asked = false;
            client(&cli, session.clone(), |run, send| {
                let live = run.updates.iter().any(|u| matches!(u, Update::Synced));
                if live && !asked {
                    asked = true;
                    send.push(command::prompt("/lines 4000", None));
                }
                numbered(&run.transcript).last() == Some(&3999)
            })
            .await;

            // 2. A new client: the window, then a prompt and its reply.
            let second = open_and_prompt(&cli, session.clone(), "after").await;
            let (frames, from) = second
                .updates
                .iter()
                .find_map(|u| match u {
                    Update::Window { frames, from } => Some((frames.clone(), *from)),
                    _ => None,
                })
                .expect("a window");
            assert!(from > 0, "the window starts inside the output");
            let mut window = Transcript::new();
            for f in &frames {
                Update::Frame {
                    bytes: f.bytes.clone(),
                    start: f.start,
                    end: f.end,
                }
                .apply_to(&mut window);
            }
            let shown = numbered(&window);
            assert_eq!(shown.last(), Some(&3999));
            assert!(shown.windows(2).all(|w| w[1] == w[0] + 1), "contiguous");
            let last_end = frames.last().unwrap().end;
            let first_live = second
                .updates
                .iter()
                .find_map(|u| match u {
                    Update::Frame { start, .. } => Some(*start),
                    _ => None,
                })
                .expect("a live line");
            // The attach starts where the window ends: the first line after
            // it is the first after the window's last, but for command
            // responses, which a window leaves out (the client's answers to
            // what it asked when the attachment worked can come before
            // the attach's first line).
            assert!(first_live >= last_end, "{first_live} < {last_end}");
            let mut between = Vec::new();
            let mut log = cli.log(&session, last_end, false).unwrap();
            futures::AsyncReadExt::read_to_end(&mut log.reader, &mut between)
                .await
                .unwrap();
            let between = &between[..((first_live - last_end) as usize).min(between.len())];
            for l in between.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
                let v: serde_json::Value = serde_json::from_slice(l).unwrap_or_default();
                assert_eq!(
                    v["type"],
                    "response",
                    "only responses between the window and the attach: {}",
                    String::from_utf8_lossy(l)
                );
            }
            assert_eq!(user_texts(&second.transcript).last().unwrap(), "after");

            // 3. Scrolling up: the output before the window joins it.
            let step = babysit_app_core::tail::TRANSCRIPT_STEP_BYTES;
            let (earlier, earlier_from) = babysit_app_core::tail::fetch_earlier(
                &cli,
                &session,
                from,
                step,
                babysit_app_core::pi::TRANSCRIPT_SKIP,
            )
            .await
            .expect("earlier output");
            let mut before = Transcript::new();
            for f in &earlier {
                Update::Frame {
                    bytes: f.bytes.clone(),
                    start: f.start,
                    end: f.end,
                }
                .apply_to(&mut before);
            }
            let mut all = numbered(&before);
            assert!(!all.is_empty());
            all.extend(&shown);
            assert!(
                all.windows(2).all(|w| w[1] == w[0] + 1),
                "no line lost or read twice where they join"
            );
            assert_eq!(earlier.last().unwrap().end, frames[0].start);

            // 4. babysit 0.34.0 finds where that step starts itself
            // (`--last-kept`, one read); read in growing steps (as from an
            // older babysit), the lines from there are the same.
            let stepped = CliTransport::new();
            stepped.set_log_flags("local", babysit_app_core::transport::LogFlags::SkipPartial);
            let (old, old_from) = babysit_app_core::tail::fetch_earlier(
                &stepped,
                &session,
                from,
                step,
                babysit_app_core::pi::TRANSCRIPT_SKIP,
            )
            .await
            .expect("earlier output in steps");
            eprintln!(
                "babysit log flags: {:?}; from {earlier_from} (in steps {old_from})",
                cli.log_flags("local")
            );
            assert!(old_from <= earlier_from);
            let lines = |frames: &[babysit_app_core::framing::Frame]| -> Vec<(u64, Vec<u8>)> {
                frames
                    .iter()
                    .filter(|f| f.start >= earlier_from)
                    .map(|f| (f.start, f.bytes.clone()))
                    .collect()
            };
            assert_eq!(lines(&old), lines(&earlier));
        })
    });
    futures::executor::block_on(cli.kill(&session)).expect("kill fake pi");
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// A large line of the output (one of the `get_messages` responses).
fn big(u: &Update) -> bool {
    matches!(u, Update::Frame { bytes, .. } if bytes.len() > 700_000)
}

#[test]
fn open_live_and_resume_by_offset() {
    if !babysit_available() {
        assert!(
            std::env::var_os("BABYSIT_APP_REQUIRE_BABYSIT").is_none(),
            "babysit is required but not found"
        );
        eprintln!("skipping: babysit not found");
        return;
    }
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_pi.py");
    let cli = CliTransport::new();
    let session = futures::executor::block_on(cli.run(&RunSpec {
        host: "local".into(),
        id: None,
        command: vec!["python3".into(), "-u".into(), script.into()],
    }))
    .expect("start fake pi");

    let result = std::panic::catch_unwind(|| {
        futures::executor::block_on(async {
            // 1. First client: plain open + prompt.
            let first = open_and_prompt(&cli, session.clone(), "first").await;
            assert_eq!(user_texts(&first.transcript), vec!["first"]);
            assert_eq!(assistant_texts(&first.transcript), vec!["echo: first"]);
            // The stderr line written before we attached is in the window
            // (the output is what the transcript shows).
            let texts: Vec<String> = first
                .transcript
                .items
                .iter()
                .filter_map(|i| match &i.body {
                    ItemBody::Text { text } => Some(text.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(texts, ["fake-pi: ready"]);
            // Nothing asks pi for its conversation.
            let written = format!("{:?}", first.updates);
            assert!(!written.contains("get_messages"));

            // 2. Second client: what came before comes from its window, and
            // the first attach drops mid-line during the streamed reply.
            let cutting = CuttingTransport {
                inner: CliTransport::new(),
                armed: Arc::new(AtomicBool::new(true)),
                cut: Arc::new(AtomicBool::new(false)),
                needle: b"text_delta",
            };
            let second = open_and_prompt(&cutting, session.clone(), "second").await;
            assert!(
                cutting.cut.load(Ordering::SeqCst),
                "the cutting attach was cut"
            );
            let window = second
                .updates
                .iter()
                .find_map(|u| match u {
                    Update::Window { frames, from } => Some((frames.len(), *from)),
                    _ => None,
                })
                .expect("a window");
            assert!(
                window.0 > 2 && window.1 == 0,
                "the first exchange: {window:?}"
            );
            // It reconnected from the middle of a line: the byte before
            // the offset is not a line's end.
            let cut_at = second
                .updates
                .iter()
                .find_map(|u| match u {
                    Update::State(ConnState::Reconnecting { offset }) => Some(*offset),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("reconnected: {:#?}", second.updates));
            let mut before = Vec::new();
            let mut log = cli.log(&session, cut_at - 1, false).unwrap();
            futures::AsyncReadExt::read_to_end(&mut log.reader, &mut before)
                .await
                .unwrap();
            assert_ne!(before.first(), Some(&b'\n'), "cut at a line boundary");
            // Nothing lost or duplicated across the reconnect.
            assert_eq!(user_texts(&second.transcript), vec!["first", "second"]);
            assert_eq!(
                assistant_texts(&second.transcript),
                vec!["echo: first", "echo: second"]
            );
            let raw: Vec<_> = second
                .transcript
                .items
                .iter()
                .filter(|i| match &i.body {
                    // Rows of records pi does not show (`turn_start`,
                    // responses, ...) are whole records, not garbled.
                    ItemBody::Raw { .. } => !i.quiet(),
                    ItemBody::Text { text } => text != "fake-pi: ready",
                    _ => false,
                })
                .collect();
            assert!(raw.is_empty(), "no garbled lines: {raw:#?}");
            // The status line from the stats asked for after the run.
            assert_eq!(
                second.transcript.to_value()["stats"]["text"],
                "$0.004 2.2%/200k (auto)"
            );

            // The final offset accounts for every byte of the session output.
            let last_offset = second
                .updates
                .iter()
                .rev()
                .find_map(|u| match u {
                    Update::Offset(o) => Some(*o),
                    _ => None,
                })
                .unwrap();
            // It is after the last complete line: what follows it is at
            // most the part of a line read so far (the output can grow
            // in pieces of a line).
            let mut rest = Vec::new();
            let mut log = cli.log(&session, last_offset, false).unwrap();
            futures::AsyncReadExt::read_to_end(&mut log.reader, &mut rest)
                .await
                .unwrap();
            assert!(
                !rest.contains(&b'\n'),
                "complete lines after offset {last_offset}: {}",
                String::from_utf8_lossy(&rest)
            );
        })
    });
    futures::executor::block_on(cli.kill(&session)).expect("kill fake pi");
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// Earlier transcript output is read without the lines a transcript leaves
/// out (`babysit log --until --skip-json`, babysit 0.30.0) when the host's
/// babysit can; an older babysit rejects the flags, and the app reads the
/// plain output instead and remembers the host.
#[test]
fn earlier_output_is_filtered_when_babysit_can() {
    if !babysit_available() {
        assert!(
            std::env::var_os("BABYSIT_APP_REQUIRE_BABYSIT").is_none(),
            "babysit is required but not found"
        );
        eprintln!("skipping: babysit not found");
        return;
    }
    let lines = [
        r#"{"type":"agent_start"}"#,
        r#"{"type":"turn_end"}"#,
        r#"{"type":"message_end","n":1}"#,
        r#"{"type":"agent_end"}"#,
        r#"{"type":"agent_settled"}"#,
    ];
    let script = lines
        .iter()
        .map(|l| format!("'{l}'"))
        .collect::<Vec<_>>()
        .join(" ");
    let cli = CliTransport::new();
    let session = futures::executor::block_on(cli.run(&RunSpec {
        host: "local".into(),
        id: None,
        command: vec!["sh".into(), "-c".into(), format!("printf '%s\\n' {script}")],
    }))
    .expect("start printf");
    let end = Instant::now() + Duration::from_secs(10);
    let status = loop {
        let s = futures::executor::block_on(cli.status(&session)).expect("status");
        if !s.is_running() {
            break s;
        }
        assert!(Instant::now() < end, "the session did not end");
        std::thread::sleep(Duration::from_millis(50));
    };
    let expected: usize = lines.iter().map(|l| l.len() + 1).sum();
    assert_eq!(status.output_bytes, expected as u64);

    let read = || {
        futures::executor::block_on(babysit_app_core::tail::fetch_earlier(
            &cli,
            &session,
            status.output_bytes,
            status.output_bytes,
            babysit_app_core::pi::TRANSCRIPT_SKIP,
        ))
        .expect("earlier output")
        .0
    };
    let texts = |frames: &[babysit_app_core::framing::Frame]| {
        frames
            .iter()
            .map(|f| String::from_utf8(f.bytes.clone()).unwrap())
            .collect::<Vec<_>>()
    };
    let frames = read();
    if cli.log_flags("local") == babysit_app_core::transport::LogFlags::Plain {
        eprintln!("babysit cannot filter its log: read plain");
        assert_eq!(texts(&frames), lines);
        // Remembered: plain at once.
        assert_eq!(texts(&read()), lines);
    } else {
        assert_eq!(texts(&frames), [lines[0], lines[2], lines[4]]);
        let starts: Vec<u64> = frames.iter().map(|f| f.start).collect();
        let at = |i: usize| lines[..i].iter().map(|l| l.len() as u64 + 1).sum::<u64>();
        assert_eq!(starts, [at(0), at(2), at(4)]);
        // Up to `until`: the lines that start before it. A step of the
        // bytes from 1 to `until` holds fewer bytes of lines kept: reading
        // starts earlier, here at the output's start.
        let (frames, from) = futures::executor::block_on(babysit_app_core::tail::fetch_earlier(
            &cli,
            &session,
            at(3),
            at(3) - 1,
            babysit_app_core::pi::TRANSCRIPT_SKIP,
        ))
        .expect("earlier output");
        assert_eq!(texts(&frames), [lines[0], lines[2]]);
        assert_eq!(from, 0);
    }
}

/// The outbox's send against babysit: a prompt sent twice with one key
/// (`send --key`) is written once and answered once by (fake) pi; the
/// repeat reports a duplicate. A lone newline (what ends a torn line) is
/// a line pi reads as a bad command. Skipped when this babysit has no
/// `--key` (a usage error).
#[test]
fn keyed_sends_are_written_once() {
    if !babysit_available() {
        assert!(
            std::env::var_os("BABYSIT_APP_REQUIRE_BABYSIT").is_none(),
            "babysit is required but not found"
        );
        eprintln!("skipping: babysit not found");
        return;
    }
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_pi.py");
    let cli = CliTransport::new();
    let session = futures::executor::block_on(cli.run(&RunSpec {
        host: "local".into(),
        id: None,
        command: vec!["python3".into(), "-u".into(), script.into()],
    }))
    .expect("start fake pi");
    let result = std::panic::catch_unwind(|| {
        futures::executor::block_on(async {
            let key = format!("babysit-app-test-{}", std::process::id());
            let mut prompt = command::prompt("hello", None);
            prompt["id"] = serde_json::json!(key);
            let line = serde_json::to_string(&prompt).unwrap();
            let first = match cli.send_keyed(&session, &key, &line).await {
                Err(e) if format!("{e:#}").contains("Usage:") => {
                    eprintln!("skipping: this babysit has no send --key");
                    return;
                }
                r => r.expect("send --key"),
            };
            assert!(
                matches!(
                    first,
                    KeyedSend::Sent {
                        duplicate: false,
                        ..
                    }
                ),
                "{first:?}"
            );
            let again = cli.send_keyed(&session, &key, &line).await.unwrap();
            assert!(
                matches!(
                    again,
                    KeyedSend::Sent {
                        duplicate: true,
                        ..
                    }
                ),
                "{again:?}"
            );
            let closer = format!("{key}-close");
            let closed = cli.send_keyed(&session, &closer, "").await.unwrap();
            assert!(matches!(closed, KeyedSend::Sent { .. }), "{closed:?}");
            // Fake pi answers the prompt once, and the empty line as a bad
            // command.
            let end = Instant::now() + Duration::from_secs(10);
            loop {
                let mut log = cli.log(&session, 0, false).unwrap();
                let mut out = Vec::new();
                futures::io::AsyncReadExt::read_to_end(&mut log.reader, &mut out)
                    .await
                    .unwrap();
                let records: Vec<serde_json::Value> = out
                    .split(|b| *b == b'\n')
                    .filter_map(|l| serde_json::from_slice(l).ok())
                    .collect();
                let answers = records
                    .iter()
                    .filter(|r| r["type"] == "response" && r["id"] == key.as_str())
                    .count();
                let parse = records
                    .iter()
                    .filter(|r| r["type"] == "response" && r["command"] == "parse")
                    .count();
                if answers >= 1 && parse >= 1 {
                    assert_eq!(answers, 1);
                    assert_eq!(parse, 1);
                    break;
                }
                assert!(Instant::now() < end, "no answers: {answers}, {parse}");
                async_io::Timer::after(Duration::from_millis(50)).await;
            }
        })
    });
    futures::executor::block_on(cli.kill(&session)).expect("kill fake pi");
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

//! Integration tests of the CLI transport's process handling: streams
//! report a failed babysit process, stopping a stream stops every process
//! babysit started, and `babysit events` stays open while the app reads it.
//!
//! The process tests run small shell scripts in place of babysit. The
//! `events` and `log` tests need `babysit` on PATH (or `BABYSIT_APP_BABYSIT`);
//! without it they are skipped unless `BABYSIT_APP_REQUIRE_BABYSIT` is set (CI).

#![cfg(unix)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use babysit_app_core::transport::{
    CliTransport, ProcessFailed, RunSpec, SessionRef, SessionScope, Transport,
};
use futures::AsyncReadExt as _;
use futures::future::{Either, select};
use futures::pin_mut;

/// The shell scripts the tests run in place of babysit, by name.
const SCRIPTS: &[(&str, &str)] = &[
    (
        "group.sh",
        "sleep 300 &\necho $!\n# Ignored, as a helper that does not stop on SIGTERM.\ntrap '' TERM\nwait",
    ),
    ("group-quit.sh", "sleep 300 &\necho $!\nwait"),
    (
        "fails.sh",
        "echo partial\necho 'Error: no session matching `s`' >&2\nexit 3",
    ),
    (
        "usage.sh",
        "echo \"error: unrecognized subcommand 'events'\" >&2\necho >&2\necho 'Usage: babysit [OPTIONS] <COMMAND>' >&2\nexit 2",
    ),
    ("works.sh", "echo whole"),
    // `babysit --host local put -s s -- NAME`: stdin into put.in, then
    // the path, as babysit prints it.
    (
        "put.sh",
        "d=$(dirname \"$0\")\necho \"$@\" > \"$d/put.args\"\ncat > \"$d/put.in\"\necho \"/home/u/.babysit/uploads/$5/$7\"",
    ),
    // Reads stdin to its end, then says it got all of it.
    (
        "put-ends.sh",
        "d=$(dirname \"$0\")\ncat > /dev/null\ntouch \"$d/put-ended\"\necho /x",
    ),
    // A list row whose id is the command line.
    ("list-args.sh", "printf '[{\"id\":\"%s\"}]\\n' \"$*\""),
    // A babysit older than 0.28.0: no `--recent`.
    (
        "old-list.sh",
        "for a in \"$@\"; do\n  if [ \"$a\" = --recent ]; then\n    echo \"error: unexpected argument '--recent' found\" >&2\n    echo >&2\n    echo 'Usage: babysit list [OPTIONS]' >&2\n    exit 2\n  fi\ndone\necho '[]'",
    ),
    (
        "chatty.sh",
        "i=0\nwhile [ $i -lt 4000 ]; do echo \"warning: line $i of noise for the pipe\" >&2; i=$((i+1)); done\necho done\nexit 1",
    ),
];

/// The executable script `name` of [`SCRIPTS`], in the test's scratch
/// folder. Every script is written once, before any test starts a process:
/// a file still open for writing in a process forked meanwhile cannot be
/// run ("text file busy").
fn script(name: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let dir = DIR.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("cli-transport");
        std::fs::create_dir_all(&dir).unwrap();
        for (name, body) in SCRIPTS {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        dir
    });
    assert!(SCRIPTS.iter().any(|(n, _)| *n == name), "no script {name}");
    dir.join(name)
}

fn cli(path: &std::path::Path) -> CliTransport {
    CliTransport::with_program(path.to_str().unwrap())
}

fn session() -> SessionRef {
    SessionRef::new("local", "s")
}

/// Runs `f` to completion, failing after `secs` seconds instead of hanging.
fn within<T>(secs: u64, f: impl std::future::Future<Output = T>) -> T {
    futures::executor::block_on(async {
        let timeout = async_io::Timer::after(Duration::from_secs(secs));
        pin_mut!(f);
        match select(f, timeout).await {
            Either::Left((v, _)) => v,
            Either::Right(_) => panic!("timed out after {secs} s"),
        }
    })
}

/// Whether process `pid` is alive (a zombie is not).
fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // The state follows the command name in parentheses.
        Ok(stat) => !stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        Err(_) => true,
    }
}

fn gone_within(pid: i32, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    !alive(pid)
}

/// Dropping a stream stops what babysit started too (its `__tailnet-exec`
/// helper for a `ts://` host), not only babysit.
#[test]
fn dropping_a_stream_stops_its_whole_process_group() {
    let path = script("group.sh");
    let cli = cli(&path);
    let mut log = cli.log(&session(), 0, true).unwrap();
    let mut line = Vec::new();
    within(10, async {
        let mut b = [0u8; 1];
        while log.reader.read(&mut b).await.unwrap() == 1 && b[0] != b'\n' {
            line.push(b[0]);
        }
    });
    let pid: i32 = String::from_utf8(line).unwrap().trim().parse().unwrap();
    let leader = cli.stream_pids()[0] as i32;
    assert!(alive(pid) && alive(leader));
    drop(log);
    assert!(cli.stream_pids().is_empty());
    assert!(
        gone_within(pid, Duration::from_secs(5)),
        "the child {pid} outlived the stream"
    );
    assert!(
        gone_within(leader, Duration::from_secs(5)),
        "babysit outlived the stream"
    );
}

/// `kill_attached` (on quit) stops the process groups as well.
#[test]
fn kill_attached_stops_whole_process_groups() {
    let path = script("group-quit.sh");
    let cli = cli(&path);
    let mut log = cli.log(&session(), 0, true).unwrap();
    let mut out = [0u8; 32];
    let n = within(10, log.reader.read(&mut out)).unwrap();
    let pid: i32 = String::from_utf8_lossy(&out[..n]).trim().parse().unwrap();
    cli.kill_attached();
    assert!(
        gone_within(pid, Duration::from_secs(5)),
        "the child {pid} outlived the quit"
    );
    drop(log);
}

/// A stream whose process fails says so at its end, with the end of its
/// stderr; one that succeeds does not.
#[test]
fn a_failed_stream_process_is_reported() {
    let path = script("fails.sh");
    let mut log = cli(&path).log(&session(), 0, false).unwrap();
    let mut out = Vec::new();
    within(10, log.reader.read_to_end(&mut out)).unwrap();
    assert_eq!(out, b"partial\n");
    let e = within(10, log.guard.finish()).unwrap_err();
    let failed = e.downcast_ref::<ProcessFailed>().expect("a ProcessFailed");
    assert_eq!(failed.code, Some(3));
    assert!(failed.stderr.contains("no session matching"), "{failed}");
    assert!(!failed.is_usage_error());

    // clap's usage error: babysit lacks the subcommand.
    let path = script("usage.sh");
    let mut events = cli(&path).events("local", SessionScope::RECENT).unwrap();
    within(10, events.reader.read_to_end(&mut Vec::new())).unwrap();
    let e = within(10, events.guard.finish()).unwrap_err();
    assert!(e.downcast_ref::<ProcessFailed>().unwrap().is_usage_error());

    let path = script("works.sh");
    let mut log = cli(&path).log(&session(), 0, false).unwrap();
    within(10, log.reader.read_to_end(&mut Vec::new())).unwrap();
    within(10, log.guard.finish()).unwrap();
}

/// A short call that fails names its subcommand, and so does one whose
/// program cannot be started.
#[test]
fn a_failed_short_call_names_its_subcommand() {
    let path = script("fails.sh");
    let e = within(10, cli(&path).kill(&session())).unwrap_err();
    let failed = e.downcast_ref::<ProcessFailed>().expect("a ProcessFailed");
    assert_eq!(failed.command, "babysit kill");
    assert_eq!(failed.code, Some(3));

    let missing = CliTransport::with_program("/nonexistent/babysit");
    let e = within(10, missing.kill(&session())).unwrap_err();
    assert!(
        format!("{e:#}").contains("/nonexistent/babysit kill"),
        "{e:#}"
    );
}

/// `list` asks for recent sessions, or for every session; a babysit that
/// rejects `--recent` fails with a usage error the caller can tell apart.
#[test]
fn list_asks_for_its_scope_and_reports_a_rejected_command_line() {
    let path = script("list-args.sh");
    let args = |scope| {
        let rows = within(10, cli(&path).list("local", scope)).unwrap();
        rows[0].id.clone()
    };
    assert!(
        args(SessionScope::RECENT).ends_with("list --json --recent 6h"),
        "{}",
        args(SessionScope::RECENT)
    );
    assert!(
        args(SessionScope::ALL).ends_with("list --json"),
        "{}",
        args(SessionScope::ALL)
    );
    // A short window in seconds, and cut command lines (babysit 0.32.0).
    let running = SessionScope::within(std::time::Duration::from_millis(1500)).cmd_max(Some(512));
    assert!(
        args(running).ends_with("list --json --recent 2s --cmd-max 512"),
        "{}",
        args(running)
    );

    let path = script("old-list.sh");
    let e = within(10, cli(&path).list("local", SessionScope::RECENT)).unwrap_err();
    let failed = e.downcast_ref::<ProcessFailed>().expect("a ProcessFailed");
    assert!(failed.is_usage_error(), "{failed}");
    assert!(
        within(10, cli(&path).list("local", SessionScope::ALL))
            .unwrap()
            .is_empty()
    );
}

/// A process that writes much to stderr does not stall its stream: stderr
/// is read alongside, and only its end kept.
#[test]
fn a_chatty_stderr_does_not_stall_the_stream() {
    let path = script("chatty.sh");
    let mut log = cli(&path).log(&session(), 0, false).unwrap();
    let mut out = Vec::new();
    within(20, log.reader.read_to_end(&mut out)).unwrap();
    assert_eq!(out, b"done\n");
    let e = within(10, log.guard.finish()).unwrap_err();
    let failed = e.downcast_ref::<ProcessFailed>().unwrap();
    assert!(failed.stderr.len() <= 4096, "{}", failed.stderr.len());
    assert!(failed.stderr.ends_with("line 3999 of noise for the pipe"));
}

/// `write_file` sends the bytes as babysit's stdin and returns the path
/// it printed.
#[test]
fn write_file_sends_the_bytes_and_returns_the_printed_path() {
    let path = script("put.sh");
    let dir = path.parent().unwrap().to_owned();
    let bytes: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
    let written = within(
        20,
        cli(&path).write_file(
            &session(),
            "a b.bin",
            Box::pin(futures::io::Cursor::new(bytes.clone())),
        ),
    )
    .unwrap();
    assert_eq!(written, "/home/u/.babysit/uploads/s/a b.bin");
    assert_eq!(std::fs::read(dir.join("put.in")).unwrap(), bytes);
    assert_eq!(
        std::fs::read_to_string(dir.join("put.args")).unwrap(),
        "--host local put -s s -- a b.bin\n"
    );

    // An older babysit rejects the command line.
    let e = within(
        10,
        cli(&script("usage.sh")).write_file(
            &session(),
            "a.txt",
            Box::pin(futures::io::Cursor::new(vec![0u8; 200_000])),
        ),
    )
    .unwrap_err();
    let failed = e.downcast_ref::<ProcessFailed>().expect("a ProcessFailed");
    assert_eq!(failed.command, "babysit put");
    assert!(failed.is_usage_error(), "{failed}");
}

/// Reads `first`, then fails.
struct FailingReader(Option<Vec<u8>>);

impl futures::io::AsyncRead for FailingReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        buf: &mut [u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Ready(match self.0.take() {
            Some(first) => {
                buf[..first.len()].copy_from_slice(&first);
                Ok(first.len())
            }
            None => Err(std::io::Error::other("disk gone")),
        })
    }
}

/// A file that fails to read stops babysit before its stdin ends: it never
/// takes what it got for the whole file.
#[test]
fn write_file_whose_input_fails_stops_babysit_before_the_end() {
    let path = script("put-ends.sh");
    let ended = path.parent().unwrap().join("put-ended");
    let _ = std::fs::remove_file(&ended);
    let e = within(
        10,
        cli(&path).write_file(
            &session(),
            "a.txt",
            Box::pin(FailingReader(Some(b"part".to_vec()))),
        ),
    )
    .unwrap_err();
    assert!(format!("{e:#}").contains("disk gone"), "{e:#}");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!ended.exists(), "babysit saw the end of its stdin");
}

fn babysit_available() -> bool {
    // Spawns nothing while the scripts are written.
    script("works.sh");
    let program = std::env::var(CliTransport::ENV_OVERRIDE).unwrap_or_else(|_| "babysit".into());
    let found = std::process::Command::new(program)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !found {
        assert!(
            std::env::var_os("BABYSIT_APP_REQUIRE_BABYSIT").is_none(),
            "babysit is required but not found"
        );
        eprintln!("skipping: babysit not found");
    }
    found
}

/// `babysit events` ends when its stdin closes, so the transport keeps
/// that pipe open: the stream says `hello` and a snapshot with the
/// session, and stays open. Dropped, its process ends. `log` without
/// following ends at the current end of the output.
#[test]
fn events_stay_open_and_log_ends_at_the_end() {
    if !babysit_available() {
        return;
    }
    let cli = CliTransport::new();
    let session = futures::executor::block_on(cli.run(&RunSpec {
        host: "local".into(),
        id: None,
        command: vec!["sh".into(), "-c".into(), "echo ready; sleep 60".into()],
    }))
    .expect("start a session");
    let result = std::panic::catch_unwind(|| {
        // Every session: CI's babysit may predate `--recent`.
        let mut events = cli.events("local", SessionScope::ALL).unwrap();
        let pid = cli.stream_pids()[0] as i32;
        let mut seen = String::new();
        within(20, async {
            let mut buf = vec![0u8; 64 * 1024];
            while !(seen.contains("\"hello\"") && seen.contains(&session.id)) {
                let n = events.reader.read(&mut buf).await.unwrap();
                assert!(n > 0, "events ended early: {seen}");
                seen.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
        // Still open after a few seconds (its interval is 1 s).
        futures::executor::block_on(async {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let read = events.reader.read(&mut buf);
                let timer = async_io::Timer::at(deadline);
                pin_mut!(read, timer);
                match select(read, timer).await {
                    Either::Left((r, _)) => assert!(r.unwrap() > 0, "events ended"),
                    Either::Right(_) => break,
                }
            }
        });
        drop(events);
        assert!(
            gone_within(pid, Duration::from_secs(5)),
            "events outlived its stream"
        );

        // The output so far, and the end.
        let mut log = cli.log(&session, 0, false).unwrap();
        let mut out = Vec::new();
        within(20, log.reader.read_to_end(&mut out)).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("ready"));
        within(10, log.guard.finish()).unwrap();
    });
    futures::executor::block_on(cli.kill(&session)).expect("kill the session");
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

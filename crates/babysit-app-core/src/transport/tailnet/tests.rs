//! [`TailnetTransport`] against a fake `babysit serve` on localhost that
//! speaks the exec protocol from the server's side.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream as StdTcpStream};
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use serde_json::{Value, json};
use zstd::stream::raw::{Encoder, InBuffer, Operation, OutBuffer};

use super::*;

const HOST: &str = "ts://h";

/// One accepted connection, seen from the server.
struct Conn {
    reader: BufReader<StdTcpStream>,
    writer: StdTcpStream,
    header: Value,
}

impl Conn {
    fn args(&self) -> Vec<String> {
        serde_json::from_value(self.header["args"].clone()).unwrap()
    }

    /// The next frame other than a ping; `None` at the end.
    fn frame(&mut self) -> Option<(u8, Vec<u8>)> {
        loop {
            let mut head = [0u8; 5];
            self.reader.read_exact(&mut head).ok()?;
            let len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
            let mut payload = vec![0u8; len];
            self.reader.read_exact(&mut payload).ok()?;
            if head[0] != PING {
                return Some((head[0], payload));
            }
        }
    }

    fn send(&mut self, kind: u8, payload: &[u8]) {
        let mut buf = vec![kind];
        buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        buf.extend_from_slice(payload);
        let _ = self.writer.write_all(&buf);
    }

    fn exit(&mut self, code: i32) {
        self.send(EXIT, &code.to_be_bytes());
    }
}

/// A fake serve answering one connection with `script` on a thread; the
/// transport dials it for [`HOST`].
fn serve(script: impl FnOnce(&mut Conn) + Send + 'static) -> TailnetTransport {
    serve_many(vec![Box::new(script)])
}

type Script = Box<dyn FnOnce(&mut Conn) + Send>;

/// Like [`serve`], one script per connection in order.
fn serve_many(scripts: Vec<Script>) -> TailnetTransport {
    let t = TailnetTransport::new();
    t.set_address(HOST, listen(scripts));
    t
}

/// A fake serve answering one connection per script, in order, on a
/// thread; returns its address.
fn listen(scripts: Vec<Script>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for script in scripts {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let header = serde_json::from_str(&line).unwrap();
            let mut conn = Conn {
                reader,
                writer: stream,
                header,
            };
            script(&mut conn);
            // Close as serve does: half-close, then read until the client
            // hangs up, so nothing unread turns the close into a reset that
            // drops output the client has not read yet.
            let _ = conn.writer.shutdown(std::net::Shutdown::Write);
            while conn.frame().is_some() {}
        }
    });
    addr
}

/// Compresses chunks as babysit's server does: one zstd stream, flushed
/// after each chunk.
struct Compressor(Encoder<'static>);

impl Compressor {
    fn new() -> Self {
        Self(Encoder::new(3).unwrap())
    }

    fn compress(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut input = InBuffer::around(data);
        loop {
            out.reserve(16 * 1024);
            let pos = out.len();
            let mut output = OutBuffer::around_pos(&mut out, pos);
            if input.pos() < data.len() {
                self.0.run(&mut input, &mut output).unwrap();
            } else if self.0.flush(&mut output).unwrap() == 0 {
                return out;
            }
        }
    }
}

fn session() -> SessionRef {
    SessionRef::new(HOST, "s1")
}

#[test]
fn short_calls_send_the_cli_arguments_and_decode_compressed_output() {
    let t = serve(|c| {
        assert_eq!(c.args(), ["list", "--json", "--recent", "6h"]);
        assert_eq!(c.header["version"], 1);
        assert_eq!(c.header["compress"], json!(["zstd"]));
        // The stdin is closed at once.
        assert_eq!(c.frame(), Some((STDIN_EOF, Vec::new())));
        let rows = json!([
            {"id": "a1", "namespace": "pi-rpc", "cmd": ["pi", "--mode", "rpc"], "alive": true},
            {"id": "b2", "namespace": "default", "cmd": ["sleep", "9"], "alive": true}
        ])
        .to_string();
        let (first, rest) = rows.as_bytes().split_at(rows.len() / 2);
        let mut z = Compressor::new();
        c.send(STDOUT_ZSTD, &z.compress(first));
        c.send(STDOUT_ZSTD, &z.compress(rest));
        c.exit(0);
    });
    let rows = async_io::block_on(t.list(HOST, SessionScope::RECENT)).unwrap();
    let ids: Vec<_> = rows
        .iter()
        .map(|r| (r.host.as_str(), r.id.as_str()))
        .collect();
    assert_eq!(ids, [(HOST, "a1"), (HOST, "b2")]);
}

#[test]
fn a_failing_command_reports_its_stderr() {
    let t = serve(|c| {
        assert_eq!(c.args(), ["kill", "-s", "s1"]);
        c.send(STDERR, b"error: no such session s1\n");
        c.exit(1);
    });
    let e = async_io::block_on(t.kill(&session())).unwrap_err();
    let text = format!("{e:#}");
    assert!(text.contains("exit status 1"), "{text}");
    assert!(text.contains("no such session s1"), "{text}");
}

/// A babysit older than 0.28.0 rejects `list --recent` with a usage error,
/// which the caller can tell from other failures; `list` of every session
/// sends no `--recent`.
#[test]
fn a_rejected_command_line_is_a_usage_error() {
    let t = serve(|c| {
        assert_eq!(c.args(), ["list", "--json", "--recent", "6h"]);
        c.send(
            STDERR,
            b"error: unexpected argument '--recent' found\n\nUsage: babysit list [OPTIONS]\n",
        );
        c.exit(2);
    });
    let e = async_io::block_on(t.list(HOST, SessionScope::RECENT)).unwrap_err();
    let failed = e.downcast_ref::<ProcessFailed>().expect("ProcessFailed");
    assert_eq!(failed.command, format!("babysit list on {HOST}"));
    assert!(failed.is_usage_error(), "{failed:?}");

    let t = serve(|c| {
        assert_eq!(c.args(), ["list", "--json"]);
        c.send(STDOUT, b"[]");
        c.exit(0);
    });
    assert!(
        async_io::block_on(t.list(HOST, SessionScope::ALL))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_refusal_is_an_error() {
    let t = serve(|c| c.send(ERROR, b"peer is not owned by this node's user"));
    let e = async_io::block_on(t.status(&session())).unwrap_err();
    assert!(format!("{e:#}").contains("not owned"), "{e:#}");
}

#[test]
fn a_lost_connection_is_an_error() {
    let t = serve(|_| {});
    assert!(async_io::block_on(t.list(HOST, SessionScope::ALL)).is_err());
}

#[test]
fn a_silent_server_times_out_and_is_pinged() {
    let (tx, rx) = std_mpsc::channel();
    let t = serve(move |c| {
        let mut head = [0u8; 5];
        // STDIN_EOF, then pings until the client gives up.
        let mut pings = 0;
        while c.reader.read_exact(&mut head).is_ok() {
            let len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
            let mut payload = vec![0u8; len];
            c.reader.read_exact(&mut payload).unwrap();
            pings += usize::from(head[0] == PING);
        }
        tx.send(pings).unwrap();
    });
    let e = async_io::block_on(t.list(HOST, SessionScope::ALL)).unwrap_err();
    assert!(format!("{e:#}").contains("stopped responding"), "{e:#}");
    assert!(rx.recv().unwrap() >= 2);
}

#[test]
fn attach_relays_stdin_and_streams_stdout() {
    let (tx, rx) = std_mpsc::channel();
    let t = serve(move |c| {
        assert_eq!(c.args(), ["attach", "-s", "s1", "--since", "42"]);
        c.send(STDOUT, b"{\"type\":\"ready\"}\n");
        let mut got = Vec::new();
        while got.len() < 6 {
            let (kind, payload) = c.frame().expect("stdin");
            assert_eq!(kind, STDIN);
            got.extend(payload);
        }
        c.send(STDOUT, b"{\"type\":\"done\"}\n");
        // Dropping the attachment ends the connection (its writer, dropped
        // first, may close the stdin just before).
        let mut after = Vec::new();
        while let Some(f) = c.frame() {
            after.push(f);
        }
        tx.send((got, after)).unwrap();
    });
    let mut a = t.attach(&session(), 42).unwrap();
    async_io::block_on(async {
        let mut buf = vec![0u8; 17];
        a.reader.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, b"{\"type\":\"ready\"}\n");
        a.writer.write_all(b"hello\n").await.unwrap();
        a.writer.flush().await.unwrap();
        let mut buf = vec![0u8; 16];
        a.reader.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, b"{\"type\":\"done\"}\n");
    });
    drop(a);
    let (got, after) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(got, b"hello\n");
    assert!(
        after.is_empty() || after == [(STDIN_EOF, Vec::new())],
        "the connection closed without more input: {after:?}"
    );
}

#[test]
fn log_closes_stdin_and_ends_with_the_command() {
    let t = serve(|c| {
        assert_eq!(
            c.args(),
            ["log", "-s", "s1", "--raw", "--follow", "--since", "7"]
        );
        assert_eq!(c.frame(), Some((STDIN_EOF, Vec::new())));
        c.send(STDOUT, b"line 1\nline 2\n");
        c.exit(0);
    });
    let mut s = t.log(&session(), 7, true).unwrap();
    let mut out = Vec::new();
    async_io::block_on(s.reader.read_to_end(&mut out)).unwrap();
    assert_eq!(out, b"line 1\nline 2\n");
    async_io::block_on(s.guard.finish()).unwrap();
}

#[test]
fn a_stream_whose_command_fails_finishes_with_its_stderr() {
    let t = serve(|c| {
        c.send(
            STDERR,
            b"error: unrecognized subcommand 'events'\n\nUsage: babysit",
        );
        c.exit(2);
    });
    let mut s = t.events(HOST, SessionScope::ALL).unwrap();
    let mut out = Vec::new();
    async_io::block_on(s.reader.read_to_end(&mut out)).unwrap();
    assert!(out.is_empty());
    let e = async_io::block_on(s.guard.finish()).unwrap_err();
    let failed = e.downcast_ref::<ProcessFailed>().expect("ProcessFailed");
    assert_eq!(failed.command, "babysit events");
    assert_eq!(failed.code, Some(2));
    assert!(failed.is_usage_error(), "{failed:?}");
}

#[test]
fn a_stream_whose_connection_is_lost_finishes_with_an_error() {
    let t = serve(|c| {
        assert_eq!(c.frame(), Some((STDIN_EOF, Vec::new())));
        // Ends without an exit frame.
        c.send(STDOUT, b"partial");
    });
    let mut s = t.log(&session(), 0, false).unwrap();
    let mut out = Vec::new();
    async_io::block_on(s.reader.read_to_end(&mut out)).unwrap();
    assert_eq!(out, b"partial");
    let e = async_io::block_on(s.guard.finish()).unwrap_err();
    assert!(e.downcast_ref::<ProcessFailed>().is_none());
    assert!(format!("{e:#}").contains("lost"), "{e:#}");
}

#[test]
fn write_file_sends_the_bytes_as_stdin_and_returns_the_printed_path() {
    let bytes: Vec<u8> = (0..=255u8).cycle().take(100_000).collect();
    let (tx, rx) = std_mpsc::channel();
    let t = serve(move |c| {
        assert_eq!(c.args(), ["put", "-s", "s1", "--", "-a b.bin"]);
        let mut got = Vec::new();
        loop {
            match c.frame().expect("stdin") {
                (STDIN, payload) => got.extend(payload),
                (STDIN_EOF, _) => break,
                other => panic!("unexpected frame {other:?}"),
            }
        }
        tx.send(got).unwrap();
        c.send(STDOUT, b"/home/u/.babysit/uploads/s1/-a b 2.bin\n");
        c.exit(0);
    });
    let path = async_io::block_on(t.write_file(
        &session(),
        "-a b.bin",
        Box::pin(futures::io::Cursor::new(bytes.clone())),
    ))
    .unwrap();
    assert_eq!(path, "/home/u/.babysit/uploads/s1/-a b 2.bin");
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), bytes);
}

#[test]
fn write_file_on_an_older_babysit_is_a_usage_error() {
    let t = serve(|c| {
        c.send(
            STDERR,
            b"error: unrecognized subcommand 'put'\n\nUsage: babysit",
        );
        c.exit(2);
    });
    let e = async_io::block_on(t.write_file(
        &session(),
        "a.txt",
        Box::pin(futures::io::Cursor::new(b"x".to_vec())),
    ))
    .unwrap_err();
    let failed = e.downcast_ref::<ProcessFailed>().expect("ProcessFailed");
    assert_eq!(failed.command, "babysit put");
    assert!(failed.is_usage_error(), "{failed:?}");
}

/// Reads `first`, then fails.
struct FailingReader(Option<Vec<u8>>);

impl AsyncRead for FailingReader {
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

#[test]
fn write_file_whose_input_fails_never_ends_the_remote_stdin() {
    let (tx, rx) = std_mpsc::channel();
    let t = serve(move |c| {
        let mut frames = Vec::new();
        while let Some(f) = c.frame() {
            frames.push(f);
        }
        tx.send(frames).unwrap();
    });
    let e = async_io::block_on(t.write_file(
        &session(),
        "a.txt",
        Box::pin(FailingReader(Some(b"part".to_vec()))),
    ))
    .unwrap_err();
    assert!(format!("{e:#}").contains("disk gone"), "{e:#}");
    // The connection closed without STDIN_EOF (the part may or may not
    // have gone out first).
    let frames = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(frames.iter().all(|(kind, _)| *kind == STDIN), "{frames:?}");
}

#[test]
fn events_keep_stdin_open() {
    let (tx, rx) = std_mpsc::channel();
    let t = serve(move |c| {
        assert_eq!(c.args(), ["events", "--interval", "1s", "--recent", "6h"]);
        c.send(STDOUT, b"{\"event\":\"hello\"}\n");
        // For a while, only pings come (no STDIN_EOF).
        let until = std::time::Instant::now() + Duration::from_millis(300);
        let mut kinds = Vec::new();
        let mut head = [0u8; 5];
        while std::time::Instant::now() < until && c.reader.read_exact(&mut head).is_ok() {
            let len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
            let mut payload = vec![0u8; len];
            c.reader.read_exact(&mut payload).unwrap();
            kinds.push(head[0]);
        }
        tx.send(kinds).unwrap();
    });
    let mut s = t.events(HOST, SessionScope::RECENT).unwrap();
    let mut buf = vec![0u8; 18];
    async_io::block_on(s.reader.read_exact(&mut buf)).unwrap();
    assert_eq!(buf, b"{\"event\":\"hello\"}\n");
    let kinds = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        !kinds.is_empty() && kinds.iter().all(|&k| k == PING),
        "{kinds:?}"
    );
    drop(s);
}

/// `send --key` reads babysit's outcome from stdout whether it exited 0 or
/// 1, and a usage error (an older babysit) stays an error.
#[test]
fn keyed_sends_read_the_outcome_on_any_exit() {
    let t = serve_many(vec![
        Box::new(|c: &mut Conn| {
            assert_eq!(
                c.args(),
                [
                    "send",
                    "-s",
                    "s1",
                    "--key",
                    "k1",
                    "--json",
                    "--",
                    "{\"type\":\"prompt\"}"
                ]
            );
            c.send(STDOUT, br#"{"sent":17,"offset":40,"duplicate":true}"#);
            c.exit(0);
        }),
        Box::new(|c: &mut Conn| {
            c.send(
                STDOUT,
                br#"{"error":"timed out","written":"maybe","duplicate":false}"#,
            );
            c.exit(1);
        }),
        Box::new(|c: &mut Conn| {
            c.send(
                STDERR,
                b"error: unexpected argument '--key' found\n\nUsage: babysit send",
            );
            c.exit(2);
        }),
    ]);
    let send =
        |key: &str| async_io::block_on(t.send_keyed(&session(), key, r#"{"type":"prompt"}"#));
    assert_eq!(
        send("k1").unwrap(),
        KeyedSend::Sent {
            offset: 40,
            duplicate: true
        }
    );
    assert_eq!(
        send("k2").unwrap(),
        KeyedSend::Maybe {
            error: "timed out".into()
        }
    );
    let e = send("k3").unwrap_err();
    assert!(crate::transport::is_usage_error(&e), "{e:#}");
}

#[test]
fn run_and_title_send_the_cli_arguments() {
    let t = serve_many(vec![
        Box::new(|c: &mut Conn| {
            assert_eq!(
                c.args(),
                [
                    "run", "-d", "--no-tty", "--json", "--", "pi", "--mode", "rpc"
                ]
            );
            c.send(STDOUT, br#"{"id":"n1"}"#);
            c.exit(0);
        }),
        Box::new(|c: &mut Conn| {
            assert_eq!(c.args(), ["title", "-s", "s1", "--", "Fix it"]);
            c.exit(0);
        }),
    ]);
    let spec = RunSpec {
        host: HOST.into(),
        id: None,
        command: vec!["pi".into(), "--mode".into(), "rpc".into()],
    };
    let started = async_io::block_on(t.run(&spec)).unwrap();
    assert_eq!(started, SessionRef::new(HOST, "n1"));
    async_io::block_on(t.set_title(&session(), Some("Fix it"))).unwrap();
}

#[test]
fn hosts_asks_the_known_hosts_and_learns_addresses() {
    let t = serve(|c| {
        assert_eq!(c.args(), ["hosts", "--json"]);
        let rows = json!([
            {"host": "ts://a", "name": "a", "node": "babysit-a", "ipv4": "100.64.0.1", "online": true},
            {"name": "b", "node": "babysit-b", "ipv4": "100.64.0.2", "online": false},
            {"host": "ts://h", "name": "h", "ipv4": null, "online": true}
        ]);
        c.send(STDOUT, rows.to_string().as_bytes());
        c.exit(0);
    });
    let known = ["local".to_owned(), "ts://down".to_owned(), HOST.to_owned()];
    // `ts://down` is asked too and cannot be reached (refused).
    t.set_address("ts://down", SocketAddr::from(([127, 0, 0, 1], 1)));
    let hosts = async_io::block_on(t.hosts(&known)).unwrap();
    // A known host takes the online state the answer reports for it; one
    // it does not report is not known to be either.
    let online: Vec<(&str, Option<bool>)> =
        hosts.iter().map(|h| (h.host.as_str(), h.online)).collect();
    assert_eq!(
        online,
        [
            ("ts://down", None),
            ("ts://h", Some(true)),
            ("ts://a", Some(true)),
            ("ts://b", Some(false)),
        ]
    );
    assert_eq!(
        t.address("ts://a"),
        Some(SocketAddr::from(([100, 64, 0, 1], PORT)))
    );
    assert_eq!(
        t.address("ts://b"),
        Some(SocketAddr::from(([100, 64, 0, 2], PORT)))
    );
}

/// A fake serve that takes connections and never answers.
fn silent() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        while let Ok((s, _)) = listener.accept() {
            held.push(s);
        }
    });
    addr
}

fn hosts_script() -> Script {
    Box::new(|c: &mut Conn| {
        let rows = json!([
            {"host": "ts://a", "name": "a", "ipv4": "100.64.0.1"},
            {"host": "ts://h", "name": "h", "ipv4": null}
        ]);
        c.send(STDOUT, rows.to_string().as_bytes());
        c.exit(0);
    })
}

#[test]
fn hosts_are_asked_at_once_so_a_silent_one_holds_nothing_up() {
    let t = serve_many(vec![hosts_script()]);
    t.set_address("ts://silent", silent());
    let known = ["ts://silent".to_owned(), HOST.to_owned()];
    let started = std::time::Instant::now();
    let hosts = async_io::block_on(t.hosts(&known)).unwrap();
    let names: Vec<&str> = hosts.iter().map(|h| h.host.as_str()).collect();
    assert_eq!(names, ["ts://silent", "ts://h", "ts://a"]);
    // Asked one after the other, the silent host would hold the answer
    // up until its keepalive gave up.
    assert!(
        started.elapsed() < KEEPALIVE_TIMEOUT,
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn learned_addresses_are_kept_in_the_address_file() {
    let dir = std::env::temp_dir().join(format!("babysit-app-tailnet-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let file = dir.join("addresses.json");
    // The host to ask is known from the file.
    let addr = listen(vec![hosts_script()]);
    write_addresses(&file, &BTreeMap::from([(HOST.to_owned(), addr)])).unwrap();
    let t = TailnetTransport::with_address_file(&file);
    assert_eq!(t.address(HOST), Some(addr));
    async_io::block_on(t.hosts(&[HOST.to_owned()])).unwrap();
    // Written on a thread of its own.
    t.saved();
    // The next start dials what was learned.
    let next = TailnetTransport::with_address_file(&file);
    assert_eq!(
        next.address("ts://a"),
        Some(SocketAddr::from(([100, 64, 0, 1], PORT)))
    );
    assert_eq!(next.address(HOST), Some(addr));
    // A file that cannot be read is left out.
    std::fs::write(&file, b"not json").unwrap();
    assert_eq!(
        TailnetTransport::with_address_file(&file).address(HOST),
        None
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Only addresses Tailscale gives are learned: a host reported elsewhere
/// is dialed by name.
#[test]
fn only_tailnet_addresses_are_learned() {
    for ip in [
        "100.64.0.1",
        "100.127.255.254",
        "100.100.100.100",
        "fd7a:115c:a1e0::1",
    ] {
        assert!(is_tailnet_ip(ip.parse().unwrap()), "{ip}");
    }
    for ip in [
        "100.63.255.255",
        "100.128.0.1",
        "192.168.1.5",
        "127.0.0.1",
        "fd7a:115c:a1e1::1",
        "::1",
    ] {
        assert!(!is_tailnet_ip(ip.parse().unwrap()), "{ip}");
    }
    let t = serve(|c| {
        let rows = json!([
            {"host": "ts://a", "name": "a", "ipv4": "100.64.0.1"},
            {"host": "ts://lan", "name": "lan", "ipv4": "192.168.1.5"}
        ]);
        c.send(STDOUT, rows.to_string().as_bytes());
        c.exit(0);
    });
    let hosts = async_io::block_on(t.hosts(&[HOST.to_owned()])).unwrap();
    assert!(hosts.iter().any(|h| h.host == "ts://lan"), "{hosts:?}");
    assert_eq!(t.address("ts://lan"), None);
    assert_eq!(
        t.address("ts://a"),
        Some(SocketAddr::from(([100, 64, 0, 1], PORT)))
    );
}

/// A known address that fails (the node may have another one now) is
/// followed by a dial of the host's MagicDNS name; where that leads is
/// dialed from then on, or the name when it is not a tailnet address.
#[test]
fn a_failing_address_is_dialed_by_name_again() {
    let t = TailnetTransport::new();
    // Refused: nothing listens there.
    let stale = SocketAddr::from(([127, 0, 0, 1], 1));
    t.set_address(HOST, stale);
    t.set_name_address(
        "babysit-h",
        listen(vec![Box::new(|c: &mut Conn| {
            assert_eq!(c.args(), ["kill", "-s", "s1"]);
            c.exit(0);
        })]),
    );
    async_io::block_on(t.kill(&session())).unwrap();
    // The name led to a loopback address: the stale one is forgotten.
    assert_eq!(t.address(HOST), None);

    // A tailnet address the name led to replaces the stale one, unless
    // another connect changed it meanwhile.
    let now = SocketAddr::from(([100, 64, 0, 9], 40000));
    t.set_address(HOST, stale);
    t.relearn(HOST, stale, Some(now));
    let learned = SocketAddr::from(([100, 64, 0, 9], PORT));
    assert_eq!(t.address(HOST), Some(learned));
    t.relearn(
        HOST,
        stale,
        Some(SocketAddr::from(([100, 64, 0, 10], PORT))),
    );
    assert_eq!(t.address(HOST), Some(learned));

    // Both fail: the error says so of each.
    let t = TailnetTransport::new();
    t.set_address(HOST, stale);
    t.set_name_address("babysit-h", stale);
    let e = async_io::block_on(t.kill(&session())).unwrap_err();
    let text = format!("{e:#}");
    assert!(text.contains("babysit-h:7447"), "{text}");
    assert!(text.contains("127.0.0.1:1"), "{text}");
}

/// A stream's reader that does not take its output for longer than
/// [`KEEPALIVE_TIMEOUT`] does not end the connection: the peer, which
/// keeps pinging, is not silent; only nothing is read meanwhile.
#[test]
fn a_slow_reader_is_not_a_silent_peer() {
    const CHUNK: usize = 32 * 1024;
    const CHUNKS: usize = 32;
    let t = serve(|c| {
        // More than the stream's pipe holds: the reading waits for its
        // reader.
        for i in 0..CHUNKS {
            c.send(STDOUT, &vec![b'a' + (i % 26) as u8; CHUNK]);
        }
        for _ in 0..30 {
            c.send(PING, &[]);
            std::thread::sleep(KEEPALIVE_INTERVAL);
        }
        c.exit(0);
    });
    let mut log = t.log(&session(), 0, true).unwrap();
    std::thread::sleep(KEEPALIVE_TIMEOUT * 3);
    let mut out = Vec::new();
    async_io::block_on(log.reader.read_to_end(&mut out)).unwrap();
    assert_eq!(out.len(), CHUNK * CHUNKS);
    async_io::block_on(log.guard.finish()).unwrap();
}

#[test]
fn hosts_without_tailnet_hosts_known_is_empty() {
    let t = TailnetTransport::new();
    let hosts = async_io::block_on(t.hosts(&["local".to_owned()])).unwrap();
    assert!(hosts.is_empty());
}

#[test]
fn other_hosts_are_refused() {
    let t = TailnetTransport::new();
    assert!(t.events("local", SessionScope::RECENT).is_err());
    assert!(t.log(&SessionRef::new("me@box", "s1"), 0, false).is_err());
    let e = async_io::block_on(t.list("local", SessionScope::RECENT)).unwrap_err();
    assert!(format!("{e:#}").contains("only tailnet hosts"), "{e:#}");
}

/// How a fake dial of the [`dial`] tests ends.
#[derive(Clone, Copy)]
enum Fake {
    /// Never answered.
    Hang,
    /// Connects after this long.
    After(Duration),
    /// Fails at once.
    Fail(std::io::ErrorKind),
}

/// Runs [`dial`] over fake dials: the `n`th dial behaves as `plan(n)`, and
/// connects to `n`. Returns the outcome and how long it took.
fn fake_dial(
    plan: impl Fn(u32) -> Fake,
    redial: &event_listener::Event,
    interval: Duration,
    limit: Duration,
) -> (std::result::Result<(u32, u32), DialError>, Duration) {
    let started = Instant::now();
    let next = std::cell::Cell::new(0u32);
    let r = async_io::block_on(dial(
        || {
            let n = next.replace(next.get() + 1);
            let fake = plan(n);
            async move {
                match fake {
                    Fake::Hang => futures::future::pending().await,
                    Fake::After(d) => {
                        async_io::Timer::after(d).await;
                        Ok(n)
                    }
                    Fake::Fail(kind) => Err(std::io::Error::from(kind)),
                }
            }
        },
        redial,
        interval,
        limit,
    ));
    (r, started.elapsed())
}

/// Notifies `redial` after `d`, from another thread.
fn notify_after(redial: &Arc<event_listener::Event>, d: Duration) -> std::thread::JoinHandle<()> {
    let redial = redial.clone();
    std::thread::spawn(move || {
        std::thread::sleep(d);
        redial.notify(usize::MAX);
    })
}

#[test]
fn an_unanswered_dial_gets_another_alongside() {
    let redial = event_listener::Event::new();
    let (r, took) = fake_dial(
        |n| {
            if n == 0 {
                Fake::Hang
            } else {
                Fake::After(Duration::ZERO)
            }
        },
        &redial,
        Duration::from_millis(50),
        Duration::from_secs(5),
    );
    assert_eq!(r.unwrap(), (1, 2));
    assert!(took >= Duration::from_millis(50), "{took:?}");
    assert!(took < Duration::from_secs(2), "{took:?}");
}

/// A dial that answers late still counts after another started.
#[test]
fn a_slow_dial_is_not_dropped_for_the_next() {
    let redial = event_listener::Event::new();
    let (r, _) = fake_dial(
        |n| {
            if n == 0 {
                Fake::After(Duration::from_millis(80))
            } else {
                Fake::Hang
            }
        },
        &redial,
        Duration::from_millis(50),
        Duration::from_secs(5),
    );
    assert_eq!(r.unwrap(), (0, 2));
}

#[test]
fn a_network_change_dials_again_at_once() {
    let redial = Arc::new(event_listener::Event::new());
    let notifier = notify_after(&redial, Duration::from_millis(50));
    let (r, took) = fake_dial(
        |n| {
            if n == 0 {
                Fake::Hang
            } else {
                Fake::After(Duration::ZERO)
            }
        },
        &redial,
        Duration::from_secs(60),
        Duration::from_secs(60),
    );
    notifier.join().unwrap();
    assert_eq!(r.unwrap(), (1, 2));
    assert!(took < Duration::from_secs(5), "{took:?}");
}

#[test]
fn a_refused_dial_fails_at_once() {
    let redial = event_listener::Event::new();
    let (r, took) = fake_dial(
        |_| Fake::Fail(std::io::ErrorKind::ConnectionRefused),
        &redial,
        Duration::from_secs(60),
        Duration::from_secs(60),
    );
    assert!(matches!(r, Err(DialError::Failed(_))), "{r:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
}

/// A failure other than a refusal (the network does not work yet) waits
/// for the next dial.
#[test]
fn other_failures_wait_for_the_next_dial() {
    let redial = event_listener::Event::new();
    let (r, _) = fake_dial(
        |n| {
            if n == 0 {
                Fake::Fail(std::io::ErrorKind::NetworkUnreachable)
            } else {
                Fake::After(Duration::ZERO)
            }
        },
        &redial,
        Duration::from_millis(30),
        Duration::from_secs(5),
    );
    assert_eq!(r.unwrap(), (1, 2));
}

#[test]
fn dials_give_up_after_the_limit_with_the_last_failure() {
    let redial = event_listener::Event::new();
    let (r, took) = fake_dial(
        |n| {
            if n == 0 {
                Fake::Fail(std::io::ErrorKind::NetworkUnreachable)
            } else {
                Fake::Hang
            }
        },
        &redial,
        Duration::from_millis(30),
        Duration::from_millis(150),
    );
    match r {
        Err(DialError::TimedOut { attempts, last }) => {
            assert!(attempts >= 3, "{attempts}");
            assert_eq!(
                last.map(|e| e.kind()),
                Some(std::io::ErrorKind::NetworkUnreachable)
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(took >= Duration::from_millis(150), "{took:?}");
}

/// A network change gives the dials their whole time again.
#[test]
fn a_network_change_restarts_the_limit() {
    let redial = Arc::new(event_listener::Event::new());
    let notifier = notify_after(&redial, Duration::from_millis(200));
    let (r, took) = fake_dial(
        |n| {
            if n == 0 {
                Fake::Hang
            } else {
                Fake::After(Duration::from_millis(300))
            }
        },
        &redial,
        Duration::from_secs(60),
        Duration::from_millis(400),
    );
    notifier.join().unwrap();
    assert_eq!(r.unwrap(), (1, 2));
    assert!(took >= Duration::from_millis(400), "{took:?}");
}

/// Only the newest dials wait: an older one is dropped for a new one.
#[test]
fn the_oldest_dial_is_dropped_for_a_new_one() {
    let redial = event_listener::Event::new();
    let (r, _) = fake_dial(
        // The first would connect after two more started: dropped by then.
        |n| {
            if n == 0 {
                Fake::After(Duration::from_millis(150))
            } else {
                Fake::Hang
            }
        },
        &redial,
        Duration::from_millis(50),
        Duration::from_millis(300),
    );
    assert!(matches!(r, Err(DialError::TimedOut { .. })), "{r:?}");
}

/// A network change drops the dials waiting on the old path.
#[test]
fn a_network_change_drops_the_waiting_dials() {
    let redial = Arc::new(event_listener::Event::new());
    let notifier = notify_after(&redial, Duration::from_millis(30));
    let (r, _) = fake_dial(
        |n| {
            if n == 0 {
                Fake::After(Duration::from_millis(500))
            } else {
                Fake::Hang
            }
        },
        &redial,
        Duration::from_secs(60),
        Duration::from_secs(1),
    );
    notifier.join().unwrap();
    assert!(matches!(r, Err(DialError::TimedOut { .. })), "{r:?}");
}

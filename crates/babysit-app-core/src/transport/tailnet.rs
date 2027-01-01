//! [`TailnetTransport`]: babysit hosts on the tailnet (`ts://<name>`),
//! reached over plain TCP through the operating system's Tailscale (the iOS
//! Tailscale app), without the `babysit` CLI.
//!
//! Every operation is babysit's exec protocol to the host's `babysit serve`
//! on [`PORT`]: the client sends one JSON header line naming the `babysit`
//! arguments, then both directions carry frames `[kind u8][len u32 BE]
//! [payload]` (babysit `src/tailnet/frame.rs` and `exec.rs`). The server runs
//! `babysit <args>` and relays its stdin, stdout, stderr and exit code, so
//! each [`Transport`] method sends the same arguments [`super::CliTransport`]
//! runs. serve accepts connections only from nodes of the same Tailscale
//! user that are not tagged.
//!
//! The client asks for zstd-compressed output, pings every
//! [`KEEPALIVE_INTERVAL`] and gives up after [`KEEPALIVE_TIMEOUT`] without a
//! frame (the server drops silent peers as well); time spent waiting for
//! the reader of a stream's output to take it is not the peer's silence. A
//! host is dialed at the IPv4 address `babysit hosts --json` last reported
//! for it, else by its MagicDNS name `babysit-<name>`; when the address
//! fails (the node may have another one now), by the name too, and where
//! that connects is dialed from then on. Only tailnet addresses are learned
//! ([`is_tailnet_ip`]). With an address file
//! ([`TailnetTransport::with_address_file`]) the addresses learned are kept
//! there (written on a thread of its own), so the next start dials them at
//! once too.
//!
//! A dial that goes unanswered is not waited out alone ([`dial`]): another
//! one starts every [`DIAL_INTERVAL`] alongside the newest still waiting
//! ([`DIALS_KEPT`] at most; older ones are dropped), the first to connect
//! is used, and when the network path changes
//! ([`TailnetTransport::network_changed`]) the waiting dials are dropped
//! for a new one. A dial sent while the network does not work
//! yet (an iPhone back in the foreground, before its Tailscale tunnel
//! carries packets again) may never be answered; the next one is.
//! Connections already made are left alone.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use async_net::TcpStream;
use futures::channel::{mpsc, oneshot};
use futures::future::{Either, select};
use futures::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use futures::{FutureExt as _, SinkExt as _, StreamExt as _};
use serde::Serialize;
use serde_json::Value;
use zstd::stream::raw::{Decoder, InBuffer, Operation, OutBuffer};

use super::{
    Attachment, BoxReader, CALL_TIMEOUT, FilterlessHosts, KeyedSend, LogFilter, LogStream,
    NODE_PREFIX, ProcessFailed, RemoteHost, RunSpec, STDERR_TAIL, SessionInfo, SessionRef,
    SessionScope, SessionStatus, StreamGuard, Transport, args, parse_host_list, parse_keyed_send,
    parse_put, parse_size, parse_status,
};
use crate::screen::{Screen, parse_screenshot};

/// TCP port of `babysit serve`, on its tailnet address.
pub const PORT: u16 = 7447;
/// The `--host` prefix of tailnet hosts.
pub const HOST_SCHEME: &str = "ts://";
/// Exec protocol version (babysit `PROTOCOL_VERSION`).
const PROTOCOL_VERSION: u32 = 1;

// Frame kinds (babysit `src/tailnet/frame.rs`).
const STDIN: u8 = 1;
const STDIN_EOF: u8 = 2;
const PING: u8 = 3;
const STDOUT: u8 = 10;
const STDERR: u8 = 11;
const EXIT: u8 = 12;
const ERROR: u8 = 13;
const STDOUT_ZSTD: u8 = 14;
const STDERR_ZSTD: u8 = 15;
/// Upper bound of one frame's payload; anything larger is a protocol error.
const MAX_PAYLOAD: usize = 1 << 20;
/// What one compressed frame may expand to (the server compresses at most
/// one 32 KiB read per frame).
const MAX_DECOMPRESSED: usize = 16 << 20;

/// How often the client pings (babysit's `Keepalive`, as its ssh options).
/// (Short in tests.)
pub const KEEPALIVE_INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(3)
};
/// How long the client waits for any frame before it gives up.
pub const KEEPALIVE_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(400)
} else {
    Duration::from_secs(10)
};
/// How long connecting to a host may take (since the last network change).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a dial may go unanswered before another starts alongside it.
const DIAL_INTERVAL: Duration = Duration::from_secs(2);
/// How many dials of one connect wait at most: the newest ones (each gets
/// at least `DIALS_KEPT * DIAL_INTERVAL`).
const DIALS_KEPT: usize = 2;
/// Connects that took this long are written to the diagnostics.
const SLOW_CONNECT: Duration = Duration::from_secs(1);
/// Size of one read from a stream's stdin.
const STDIN_CHUNK: usize = 32 * 1024;

/// The first line the client sends (babysit `ExecHeader`).
#[derive(Serialize)]
struct Header<'a> {
    version: u32,
    args: &'a [String],
    term: Option<&'a str>,
    compress: &'a [&'a str],
}

/// Babysit hosts on the tailnet, through the OS's Tailscale. Hosts other
/// than `ts://<name>` are refused. Clones share the learned addresses.
#[derive(Debug, Clone, Default)]
pub struct TailnetTransport {
    /// Where to dial each host (`ts://<name>`): learned from `babysit hosts
    /// --json`, or set by tests.
    addrs: Arc<Mutex<HashMap<String, SocketAddr>>>,
    /// Hosts whose babysit rejected [`Transport::log_with`]'s flags.
    filterless: FilterlessHosts,
    /// Notified when the network path changes: the dials waiting then are
    /// dropped for a new one.
    redial: Arc<event_listener::Event>,
    /// Where the learned addresses are kept between runs, if anywhere.
    addr_file: Option<Arc<PathBuf>>,
    /// Writes them there (see [`Self::save_addresses`]).
    saver: Arc<Mutex<AddressSaver>>,
    /// Where MagicDNS names lead instead of resolving them (tests).
    #[cfg(test)]
    names: Arc<Mutex<HashMap<String, SocketAddr>>>,
}

/// The address file's writer: the newest addresses wait while a write
/// runs, and one thread writes until none waits.
#[derive(Debug, Default)]
struct AddressSaver {
    /// The newest addresses not written yet.
    pending: Option<BTreeMap<String, SocketAddr>>,
    /// A thread writes now.
    writing: bool,
}

/// Whether `ip` is an address Tailscale gives its nodes: IPv4 in
/// 100.64.0.0/10, IPv6 in fd7a:115c:a1e0::/48. Other addresses are not
/// learned: a host is dialed by name instead.
pub fn is_tailnet_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            a == 100 && b & 0xc0 == 64
        }
        IpAddr::V6(v6) => {
            let [a, b, c, ..] = v6.segments();
            (a, b, c) == (0xfd7a, 0x115c, 0xa1e0)
        }
    }
}

impl TailnetTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keeps the learned addresses in `path` (a JSON object of host to
    /// `ip:port`), starting from those it holds. A file that cannot be read
    /// is left out: the addresses are learned again (`babysit hosts`).
    pub fn with_address_file(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let t = Self {
            addr_file: Some(Arc::new(path.clone())),
            ..Self::default()
        };
        match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<BTreeMap<String, SocketAddr>>(&bytes) {
                Ok(stored) => {
                    if let Ok(mut a) = t.addrs.lock() {
                        a.extend(stored);
                    }
                }
                Err(e) => crate::diag!("{}: ignored: {e}", path.display()),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => crate::diag!("{}: ignored: {e}", path.display()),
        }
        t
    }

    /// Dials `host` at `addr` instead of resolving it (tests).
    pub fn set_address(&self, host: impl Into<String>, addr: SocketAddr) {
        if let Ok(mut a) = self.addrs.lock() {
            a.insert(host.into(), addr);
        }
    }

    /// Where `host` is dialed, when known.
    pub fn address(&self, host: &str) -> Option<SocketAddr> {
        self.addrs.lock().ok().and_then(|a| a.get(host).copied())
    }

    /// The network path changed (the system says so): the dials waiting
    /// for an answer are dropped for a new one, which may take
    /// [`CONNECT_TIMEOUT`] from now. Connections already made stay.
    pub fn network_changed(&self) {
        self.redial.notify(usize::MAX);
    }

    /// The `babysit-<name>` node of `host` (`ts://<name>`).
    fn node(host: &str) -> Result<String> {
        match host.strip_prefix(HOST_SCHEME) {
            Some(name) if !name.is_empty() => Ok(format!("{NODE_PREFIX}{name}")),
            _ => bail!("{host}: only tailnet hosts (ts://<name>) can be reached here"),
        }
    }

    /// Where MagicDNS name `node` leads instead of resolving it (tests).
    #[cfg(test)]
    fn set_name_address(&self, node: impl Into<String>, addr: SocketAddr) {
        if let Ok(mut n) = self.names.lock() {
            n.insert(node.into(), addr);
        }
    }

    /// Connects to `host`'s serve: at its known address, else by its
    /// MagicDNS name. When the known address fails or goes unanswered (the
    /// node may have another one now), by the name too; where that leads
    /// is then dialed instead (see [`Self::relearn`]).
    async fn connect(&self, host: &str) -> Result<TcpStream> {
        let node = Self::node(host)?;
        let stream = match self.address(host) {
            Some(addr) => {
                match dial_logged(host, &addr.to_string(), &self.redial, || {
                    TcpStream::connect(addr)
                })
                .await
                {
                    Ok(stream) => stream,
                    Err(by_addr) => {
                        let stream = self
                            .dial_name(host, &node)
                            .await
                            .map_err(|by_name| anyhow!("{by_name:#}; before: {by_addr:#}"))?;
                        self.relearn(host, addr, stream.peer_addr().ok());
                        stream
                    }
                }
            }
            None => self.dial_name(host, &node).await?,
        };
        // Small frames (pings, prompts) go out at once.
        let _ = stream.set_nodelay(true);
        Ok(stream)
    }

    /// Dials `host` by its MagicDNS name `node`.
    async fn dial_name(&self, host: &str, node: &str) -> Result<TcpStream> {
        #[cfg(test)]
        let named = self.names.lock().ok().and_then(|n| n.get(node).copied());
        #[cfg(not(test))]
        let named: Option<SocketAddr> = None;
        dial_logged(host, &format!("{node}:{PORT}"), &self.redial, || {
            let node = node.to_owned();
            async move {
                match named {
                    Some(addr) => TcpStream::connect(addr).await,
                    None => TcpStream::connect((node.as_str(), PORT)).await,
                }
            }
        })
        .await
    }

    /// `host`'s known address `stale` failed and its name connected to
    /// `peer`: `host` is dialed there from now on (and the address file
    /// says so), or by name when `peer` is not a tailnet address. Nothing
    /// changes when another connect changed the address meanwhile.
    fn relearn(&self, host: &str, stale: SocketAddr, peer: Option<SocketAddr>) {
        let peer = peer
            .filter(|p| is_tailnet_ip(p.ip()))
            .map(|p| SocketAddr::new(p.ip(), PORT));
        let changed = self.addrs.lock().is_ok_and(|mut a| {
            if a.get(host) != Some(&stale) {
                return false;
            }
            match peer {
                Some(p) => a.insert(host.to_owned(), p) != Some(p),
                None => a.remove(host).is_some(),
            }
        });
        if changed {
            match peer {
                Some(p) => crate::diag!("{host}: {stale} failed; dialed at {p} from now on"),
                None => crate::diag!("{host}: {stale} failed; dialed by name from now on"),
            }
            self.save_addresses();
        }
    }

    /// Keeps the learned addresses in the address file, if any, written on
    /// a thread of its own: never on the caller's (the engine's) thread.
    fn save_addresses(&self) {
        let Some(path) = self.addr_file.clone() else {
            return;
        };
        let Ok(all) = self
            .addrs
            .lock()
            .map(|a| a.iter().map(|(h, a)| (h.clone(), *a)).collect())
        else {
            return;
        };
        let Ok(mut saver) = self.saver.lock() else {
            return;
        };
        saver.pending = Some(all);
        if std::mem::replace(&mut saver.writing, true) {
            // The thread writing now takes them next.
            return;
        }
        drop(saver);
        let shared = self.saver.clone();
        let spawned = std::thread::Builder::new()
            .name("babysit-app addresses".to_owned())
            .spawn(move || {
                loop {
                    let next = {
                        let Ok(mut s) = shared.lock() else {
                            return;
                        };
                        match s.pending.take() {
                            Some(next) => next,
                            None => {
                                s.writing = false;
                                return;
                            }
                        }
                    };
                    if let Err(e) = write_addresses(&path, &next) {
                        crate::diag!("cannot save {}: {e}", path.display());
                    }
                }
            });
        if let Err(e) = spawned {
            crate::diag!("cannot save the addresses: {e}");
            if let Ok(mut s) = self.saver.lock() {
                s.writing = false;
            }
        }
    }

    /// Waits until the address file's writer is done (tests).
    #[cfg(test)]
    fn saved(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self
            .saver
            .lock()
            .is_ok_and(|s| s.writing || s.pending.is_some())
        {
            assert!(Instant::now() < deadline, "the addresses were not saved");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Runs `babysit <args>` on `host` and returns its stdout, failing with
    /// its stderr when it exits non-zero. Gives up after [`CALL_TIMEOUT`].
    async fn output(&self, host: &str, args: Vec<String>) -> Result<Vec<u8>> {
        let (code, stdout, stderr) = self.output_status(host, &args).await?;
        if code != 0 {
            return Err(ProcessFailed {
                command: format!(
                    "babysit {} on {host}",
                    args.first().map(String::as_str).unwrap_or_default()
                ),
                code: Some(code),
                stderr: String::from_utf8_lossy(&stderr).trim().to_owned(),
            }
            .into());
        }
        Ok(stdout)
    }

    /// Runs `babysit <args>` on `host` to its end and returns its exit code,
    /// stdout and stderr. Gives up after [`CALL_TIMEOUT`].
    async fn output_status(&self, host: &str, args: &[String]) -> Result<(i32, Vec<u8>, Vec<u8>)> {
        let run = async {
            let stream = self.connect(host).await?;
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let (_cancel, cancelled) = oneshot::channel::<()>();
            // `_cancel` lives as long as this call: never cancelled.
            let code = exec(
                stream,
                args,
                Stdin::<futures::io::Empty>::Closed,
                &mut stdout,
                &mut stderr,
                cancelled,
            )
            .await?
            .ok_or_else(|| anyhow!("cancelled"))?;
            Ok((code, stdout, stderr))
        };
        with_timeout(run, CALL_TIMEOUT).await.unwrap_or_else(|| {
            bail!(
                "babysit {} on {host} timed out after {}s",
                args.first().map(String::as_str).unwrap_or_default(),
                CALL_TIMEOUT.as_secs()
            )
        })
    }

    /// Runs `babysit <args>` on `host` on a thread of its own, its stdout
    /// streamed into the returned reader. With `stdin`, the returned writer
    /// feeds the remote stdin. The connection ends when the command exits
    /// (the reader then ends), when it fails, or when the guard is dropped;
    /// the guard's [`StreamGuard::finish`] says how it ended.
    fn stream(&self, host: &str, args: Vec<String>, mode: StreamStdin) -> Result<Stream> {
        Self::node(host)?;
        let (out_reader, out_writer) = piper::pipe(256 * 1024);
        let (in_reader, in_writer) = match mode {
            StreamStdin::Piped => {
                let (r, w) = piper::pipe(64 * 1024);
                (Some(r), Some(w))
            }
            StreamStdin::Open | StreamStdin::Closed => (None, None),
        };
        let (cancel, cancelled) = oneshot::channel::<()>();
        let (outcome_tx, outcome_rx) = oneshot::channel::<Result<()>>();
        let this = self.clone();
        let host = host.to_owned();
        std::thread::Builder::new()
            .name(format!(
                "babysit {}",
                args.first().map(String::as_str).unwrap_or("exec")
            ))
            .spawn(move || {
                async_io::block_on(async move {
                    let stdin = match (mode, in_reader) {
                        (StreamStdin::Piped, Some(r)) => Stdin::Piped(r),
                        (StreamStdin::Open, _) => Stdin::Open,
                        _ => Stdin::Closed,
                    };
                    let mut out_writer = out_writer;
                    let mut stderr = Vec::new();
                    let result = async {
                        // A guard dropped while dialing ends the dials.
                        let mut cancelled = cancelled;
                        let connecting = std::pin::pin!(this.connect(&host));
                        let stream = match select(connecting, &mut cancelled).await {
                            Either::Left((r, _)) => r?,
                            Either::Right(_) => return Ok(None),
                        };
                        exec(
                            stream,
                            &args,
                            stdin,
                            &mut out_writer,
                            &mut stderr,
                            cancelled,
                        )
                        .await
                    }
                    .await;
                    let command = format!(
                        "babysit {}",
                        args.first().map(String::as_str).unwrap_or_default()
                    );
                    let outcome = match result {
                        // Exited cleanly, or the guard was dropped (the
                        // usual end of a followed stream).
                        Ok(Some(0) | None) => Ok(()),
                        Ok(Some(code)) => Err(ProcessFailed {
                            command,
                            code: Some(code),
                            stderr: String::from_utf8_lossy(&stderr).trim().to_owned(),
                        }
                        .into()),
                        Err(e) => {
                            let e = e.context(format!("{command} on {host}"));
                            crate::diag!("{e:#}");
                            Err(e)
                        }
                    };
                    let _ = outcome_tx.send(outcome);
                    // The reader sees the end once the writer is dropped
                    // (after the outcome is there), as when the CLI
                    // process ends.
                    drop(out_writer);
                })
            })
            .context("starting a connection thread")?;
        Ok(Stream {
            reader: out_reader,
            writer: in_writer,
            guard: TailnetGuard {
                _cancel: cancel,
                outcome: Some(outcome_rx),
            },
        })
    }

    /// Asks `host` for the babysit hosts it reaches, and learns their
    /// addresses (tailnet ones only, see [`is_tailnet_ip`]).
    async fn hosts_via(&self, host: &str) -> Result<Vec<RemoteHost>> {
        let out = self.output(host, args::hosts()).await?;
        let rows = parse_host_rows(&out)?;
        let changed = self.addrs.lock().is_ok_and(|mut a| {
            let mut changed = false;
            for r in &rows {
                match r.ipv4 {
                    Some(ip) if is_tailnet_ip(IpAddr::V4(ip)) => {
                        let addr = SocketAddr::from((ip, PORT));
                        changed |= a.insert(r.host.clone(), addr) != Some(addr);
                    }
                    Some(ip) => crate::diag!("{}: {ip} is not a tailnet address", r.host),
                    None => {}
                }
            }
            changed
        });
        if changed {
            self.save_addresses();
        }
        Ok(rows
            .into_iter()
            .map(|r| RemoteHost {
                host: r.host,
                online: r.online,
            })
            .collect())
    }
}

/// Writes `addrs` to `path` through a file beside it, renamed over it once
/// complete: a crash while writing leaves the old file, never a part.
fn write_addresses(path: &Path, addrs: &BTreeMap<String, SocketAddr>) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let write = || -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(addrs)?)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    write().inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// How a streamed command's stdin is set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamStdin {
    /// Fed through the returned writer.
    Piped,
    /// Kept open and never written (`babysit events` ends when it closes).
    Open,
    /// Closed at once, like `ssh -n`.
    Closed,
}

/// A streamed command (see [`TailnetTransport::stream`]).
struct Stream {
    reader: piper::Reader,
    writer: Option<piper::Writer>,
    guard: TailnetGuard,
}

/// Keeps a streamed command's connection open; dropping it ends the
/// connection (the remote command is then stopped by serve).
struct TailnetGuard {
    _cancel: oneshot::Sender<()>,
    /// How the connection ended, once it has.
    outcome: Option<oneshot::Receiver<Result<()>>>,
}

impl StreamGuard for TailnetGuard {
    /// The remote command exited with 0: `Ok`. Another exit code: a
    /// [`ProcessFailed`] with the end of its stderr. The connection failed
    /// (refused, lost, silent peer): that error.
    fn finish(&mut self) -> std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async move {
            match self.outcome.take() {
                Some(rx) => rx
                    .await
                    .unwrap_or_else(|_| Err(anyhow!("the connection thread ended"))),
                None => Ok(()),
            }
        })
    }
}

/// The remote command's stdin, as [`exec`] relays it.
enum Stdin<R> {
    /// Closed at once.
    Closed,
    /// Open, never written.
    Open,
    /// Relayed from this reader; closed when it ends.
    Piped(R),
}

/// A `babysit hosts --json` row.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HostRow {
    /// `ts://<name>`.
    host: String,
    ipv4: Option<std::net::Ipv4Addr>,
    /// Whether Tailscale has the node online (`None`: not said).
    online: Option<bool>,
}

/// Parses `babysit hosts --json` with the addresses and online states of
/// its rows (babysit 0.24 prints `host`, `name`, `node`, `ipv4`,
/// `online`, `reachable`).
fn parse_host_rows(json: &[u8]) -> Result<Vec<HostRow>> {
    let v: Value = serde_json::from_slice(json).context("hosts JSON")?;
    let rows = v
        .as_array()
        .ok_or_else(|| anyhow!("hosts output is not an array"))?;
    Ok(rows
        .iter()
        .filter_map(|r| {
            let host = r
                .get("host")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    r.get("name")
                        .and_then(Value::as_str)
                        .map(|n| format!("{HOST_SCHEME}{n}"))
                })?;
            let ipv4 = r
                .get("ipv4")
                .and_then(Value::as_str)
                .and_then(|s| s.parse().ok());
            Some(HostRow {
                host,
                ipv4,
                online: crate::transport::row_online(r),
            })
        })
        .collect())
}

/// Why [`dial`] gave up.
#[derive(Debug)]
enum DialError {
    /// A dial was refused: the host is there and its serve is not.
    Failed(std::io::Error),
    /// No dial connected in time: `attempts` were started, the last to fail
    /// failed with `last`.
    TimedOut {
        attempts: u32,
        last: Option<std::io::Error>,
    },
}

/// Dials with `attempt` until one connects, and returns it with the
/// number of dials started. While none has connected, another starts
/// every `interval`, alongside the newest [`DIALS_KEPT`]` - 1` still
/// waiting (older ones are dropped: a dial unanswered that long was most
/// likely sent where nothing answers). When `redial` is notified (the
/// network path changed), every waiting dial is dropped (it went out on
/// the old path), one starts at once, and the `limit` restarts. A refused
/// dial fails at once; other failures wait for the next dial.
async fn dial<T, F, Fut>(
    attempt: F,
    redial: &event_listener::Event,
    interval: Duration,
    limit: Duration,
) -> std::result::Result<(T, u32), DialError>
where
    F: Fn() -> Fut,
    Fut: Future<Output = std::io::Result<T>>,
{
    use std::collections::VecDeque;
    use std::task::Poll;

    enum Step<T> {
        Connected(T),
        Refused(std::io::Error),
        Next,
        Changed,
        TimedOut,
    }
    let mut pending: VecDeque<std::pin::Pin<Box<Fut>>> = VecDeque::new();
    let mut attempts = 0u32;
    let mut last = None;
    let mut deadline = async_io::Timer::after(limit);
    // Listening before the first dial: a change while it starts counts.
    let mut changed = redial.listen();
    loop {
        if pending.len() >= DIALS_KEPT {
            pending.pop_front();
        }
        pending.push_back(Box::pin(attempt()));
        attempts += 1;
        let mut next = async_io::Timer::after(interval);
        let step = futures::future::poll_fn(|cx| {
            let mut i = 0;
            while i < pending.len() {
                match pending[i].as_mut().poll(cx) {
                    Poll::Pending => i += 1,
                    Poll::Ready(r) => {
                        drop(pending.remove(i));
                        match r {
                            Ok(t) => return Poll::Ready(Step::Connected(t)),
                            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                                return Poll::Ready(Step::Refused(e));
                            }
                            Err(e) => last = Some(e),
                        }
                    }
                }
            }
            if changed.poll_unpin(cx).is_ready() {
                return Poll::Ready(Step::Changed);
            }
            if next.poll_unpin(cx).is_ready() {
                return Poll::Ready(Step::Next);
            }
            if deadline.poll_unpin(cx).is_ready() {
                return Poll::Ready(Step::TimedOut);
            }
            Poll::Pending
        })
        .await;
        match step {
            Step::Connected(t) => return Ok((t, attempts)),
            Step::Refused(e) => return Err(DialError::Failed(e)),
            Step::Next => {}
            Step::Changed => {
                pending.clear();
                changed = redial.listen();
                deadline = async_io::Timer::after(limit);
            }
            Step::TimedOut => return Err(DialError::TimedOut { attempts, last }),
        }
    }
}

/// [`dial`]s `host` at `target` with `attempt` (redialing when `redial`
/// is notified, for at most [`CONNECT_TIMEOUT`]), and writes a slow or
/// failed connect to the diagnostics.
async fn dial_logged<F, Fut>(
    host: &str,
    target: &str,
    redial: &event_listener::Event,
    attempt: F,
) -> Result<TcpStream>
where
    F: Fn() -> Fut,
    Fut: Future<Output = std::io::Result<TcpStream>>,
{
    let started = Instant::now();
    let dialed = dial(attempt, redial, DIAL_INTERVAL, CONNECT_TIMEOUT).await;
    let secs = started.elapsed().as_secs_f64();
    match dialed {
        Ok((stream, attempts)) => {
            if attempts > 1 || started.elapsed() >= SLOW_CONNECT {
                crate::diag!("{host}: connected to {target} in {secs:.1} s ({attempts} dials)");
            }
            Ok(stream)
        }
        Err(e) => {
            let e = match e {
                DialError::Failed(e) => {
                    anyhow!(e).context(format!("{host}: connecting to {target}"))
                }
                DialError::TimedOut { attempts, last } => {
                    let last = last.map(|e| format!(" (last: {e})")).unwrap_or_default();
                    anyhow!("{host}: timed out connecting to {target} after {attempts} dials{last}")
                }
            };
            crate::diag!("{e:#} ({secs:.1} s)");
            Err(e)
        }
    }
}

/// Awaits `f` for at most `limit`; `None` when the time ran out first.
async fn with_timeout<T>(f: impl Future<Output = T>, limit: Duration) -> Option<T> {
    let f = std::pin::pin!(f);
    let timer = std::pin::pin!(async_io::Timer::after(limit));
    match select(f, timer).await {
        Either::Left((v, _)) => Some(v),
        Either::Right(_) => None,
    }
}

/// One frame.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Frame {
    kind: u8,
    payload: Vec<u8>,
}

async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, kind: u8, payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_PAYLOAD {
        bail!("frame payload too large: {} bytes", payload.len());
    }
    let mut buf = Vec::with_capacity(5 + payload.len());
    buf.push(kind);
    buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    buf.extend_from_slice(payload);
    w.write_all(&buf).await?;
    w.flush().await?;
    Ok(())
}

/// Reads one frame; `None` when the stream ended cleanly between frames.
async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Frame>> {
    let mut kind = [0u8; 1];
    if r.read(&mut kind).await? == 0 {
        return Ok(None);
    }
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_PAYLOAD {
        bail!("frame payload too large: {len} bytes");
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).await?;
    Ok(Some(Frame {
        kind: kind[0],
        payload,
    }))
}

/// One zstd stream of an output, decoded chunk by chunk (each frame is a
/// flushed chunk that decodes completely on its own, given the earlier
/// ones).
struct Decompressor(Decoder<'static>);

impl Decompressor {
    fn new() -> std::io::Result<Self> {
        Decoder::new().map(Self)
    }

    fn decompress(&mut self, data: &[u8]) -> std::io::Result<Vec<u8>> {
        const CHUNK: usize = 16 * 1024;
        let mut out = Vec::new();
        let mut input = InBuffer::around(data);
        loop {
            out.reserve(CHUNK);
            let pos = out.len();
            let mut output = OutBuffer::around_pos(&mut out, pos);
            self.0.run(&mut input, &mut output)?;
            let drained = output.pos() < output.capacity();
            if input.pos() == data.len() && drained {
                return Ok(out);
            }
            if out.len() > MAX_DECOMPRESSED {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "compressed frame expands beyond the frame limit",
                ));
            }
        }
    }
}

/// When an exec's peer was last heard from, as its keepalive sees it.
struct Liveness {
    /// When the last frame arrived, or output was last written.
    last_seen: Instant,
    /// Output is being written to the reader of stdout, which may not take
    /// it for a while: no frame is read meanwhile.
    writing: bool,
}

/// What ended the frame reader.
enum ReadEnd {
    Exit(i32),
    Error(String),
}

/// Runs one exec request on `stream`: sends the header and the stdin,
/// writes the remote stdout to `stdout` and keeps the last
/// [`STDERR_TAIL`] bytes of its stderr in `stderr`, pings, and returns the
/// remote exit code, or
/// `None` once `cancelled` resolves (its sender was dropped). Errors: the
/// connection failed or was refused (babysit's exit 255), or the peer went
/// silent.
async fn exec<R, O>(
    stream: TcpStream,
    args: &[String],
    stdin: Stdin<R>,
    stdout: &mut O,
    stderr: &mut Vec<u8>,
    cancelled: oneshot::Receiver<()>,
) -> Result<Option<i32>>
where
    R: AsyncRead + Unpin,
    O: AsyncWrite + Unpin,
{
    let mut writer = stream.clone();
    let mut reader = futures::io::BufReader::new(stream.clone());
    let mut header = serde_json::to_vec(&Header {
        version: PROTOCOL_VERSION,
        args,
        term: None,
        compress: &["zstd"],
    })?;
    header.push(b'\n');
    writer.write_all(&header).await?;
    writer.flush().await?;

    // Frames to send (stdin, pings) go through one writer.
    let (out_tx, mut out_rx) = mpsc::channel::<(u8, Vec<u8>)>(16);
    let mut stdin_src = match stdin {
        Stdin::Closed => {
            write_frame(&mut writer, STDIN_EOF, &[]).await?;
            None
        }
        Stdin::Open => None,
        Stdin::Piped(r) => Some(r),
    };
    let liveness = Arc::new(Mutex::new(Liveness {
        last_seen: Instant::now(),
        writing: false,
    }));
    let seen_now = |l: &Mutex<Liveness>| {
        if let Ok(mut l) = l.lock() {
            l.last_seen = Instant::now();
        }
    };

    // Reads frames until the exit, an error frame or the end. Output is
    // written here, so a slow consumer of stdout never holds up the pings.
    let reading = {
        let liveness = liveness.clone();
        async move {
            let mut out_zstd: Option<Decompressor> = None;
            let mut err_zstd: Option<Decompressor> = None;
            loop {
                let frame = match read_frame(&mut reader).await {
                    Ok(Some(f)) => f,
                    Ok(None) => bail!("connection to the remote babysit was lost"),
                    Err(e) => return Err(e.context("reading from the remote babysit")),
                };
                seen_now(&liveness);
                match frame.kind {
                    STDOUT => write_output(&liveness, stdout, &frame.payload).await?,
                    STDOUT_ZSTD => {
                        let d = match &mut out_zstd {
                            Some(d) => d,
                            None => out_zstd.insert(Decompressor::new()?),
                        };
                        let bytes = d.decompress(&frame.payload).context("corrupt stdout")?;
                        write_output(&liveness, stdout, &bytes).await?;
                    }
                    STDERR | STDERR_ZSTD => {
                        let bytes = if frame.kind == STDERR {
                            frame.payload
                        } else {
                            let d = match &mut err_zstd {
                                Some(d) => d,
                                None => err_zstd.insert(Decompressor::new()?),
                            };
                            d.decompress(&frame.payload).context("corrupt stderr")?
                        };
                        stderr.extend_from_slice(&bytes);
                        let excess = stderr.len().saturating_sub(STDERR_TAIL);
                        stderr.drain(..excess);
                    }
                    EXIT => {
                        let code = <[u8; 4]>::try_from(frame.payload.as_slice())
                            .map(i32::from_be_bytes)
                            .map_err(|_| anyhow!("malformed exit frame"))?;
                        return Ok(ReadEnd::Exit(code));
                    }
                    ERROR => {
                        return Ok(ReadEnd::Error(
                            String::from_utf8_lossy(&frame.payload).into_owned(),
                        ));
                    }
                    _ => {}
                }
            }
        }
    };

    // Sends what the stdin source and the keepalive queue.
    let writing = async move {
        loop {
            match out_rx.next().await {
                Some((kind, payload)) => write_frame(&mut writer, kind, &payload).await?,
                None => return anyhow::Ok(()),
            }
        }
    };

    // Relays the stdin source, then its end. A source that fails to read
    // fails the request without the end: the remote command (`babysit
    // put`, say) must not take what it got so far for all of it.
    let stdin_pump = {
        let mut tx = out_tx.clone();
        async move {
            let Some(src) = stdin_src.as_mut() else {
                return futures::future::pending::<anyhow::Error>().await;
            };
            let mut buf = vec![0u8; STDIN_CHUNK];
            loop {
                match src.read(&mut buf).await {
                    Ok(0) => break,
                    Err(e) => return anyhow!(e).context("reading the input"),
                    Ok(n) => {
                        if tx.send((STDIN, buf[..n].to_vec())).await.is_err() {
                            return futures::future::pending::<anyhow::Error>().await;
                        }
                    }
                }
            }
            let _ = tx.send((STDIN_EOF, Vec::new())).await;
            futures::future::pending::<anyhow::Error>().await
        }
    };

    // Pings, and gives up on a silent peer (not while output waits for its
    // reader, see `write_output`).
    let keepalive = {
        let mut tx = out_tx;
        async move {
            loop {
                async_io::Timer::after(KEEPALIVE_INTERVAL).await;
                let silent = liveness
                    .lock()
                    .map(|l| {
                        if l.writing {
                            Duration::ZERO
                        } else {
                            l.last_seen.elapsed()
                        }
                    })
                    .unwrap_or_default();
                if silent > KEEPALIVE_TIMEOUT {
                    return anyhow!("the remote babysit stopped responding");
                }
                let _ = tx.send((PING, Vec::new())).await;
            }
        }
    };

    let mut reading = std::pin::pin!(reading.fuse());
    let mut writing = std::pin::pin!(writing.fuse());
    let mut stdin_pump = std::pin::pin!(stdin_pump.fuse());
    let mut keepalive = std::pin::pin!(keepalive.fuse());
    let mut cancelled = cancelled.fuse();
    let end = futures::select! {
        r = reading => r?,
        w = writing => {
            w.context("writing to the remote babysit")?;
            bail!("connection to the remote babysit was lost")
        }
        e = stdin_pump => return Err(e),
        e = keepalive => return Err(e),
        _ = cancelled => return Ok(None),
    };
    match end {
        ReadEnd::Exit(code) => Ok(Some(code)),
        ReadEnd::Error(message) => bail!("the remote babysit refused: {message}"),
    }
}

/// Writes output to `stdout` for [`exec`]. While its reader does not take
/// it (its pipe is full), no frame is read and the peer's silence is ours:
/// that time does not count for the keepalive (`liveness` says so, and its
/// clock restarts once written).
async fn write_output<O: AsyncWrite + Unpin>(
    liveness: &Mutex<Liveness>,
    stdout: &mut O,
    bytes: &[u8],
) -> Result<()> {
    if let Ok(mut l) = liveness.lock() {
        l.writing = true;
    }
    let written = stdout_write(stdout, bytes).await;
    if let Ok(mut l) = liveness.lock() {
        l.writing = false;
        l.last_seen = Instant::now();
    }
    written
}

async fn stdout_write<O: AsyncWrite + Unpin>(stdout: &mut O, bytes: &[u8]) -> Result<()> {
    stdout
        .write_all(bytes)
        .await
        .context("the reader of the output went away")?;
    stdout.flush().await?;
    Ok(())
}

impl Transport for TailnetTransport {
    async fn status(&self, session: &SessionRef) -> Result<SessionStatus> {
        parse_status(&self.output(&session.host, args::status(session)).await?)
    }

    fn attach(&self, session: &SessionRef, since: u64) -> Result<Attachment> {
        let s = self.stream(
            &session.host,
            args::attach(session, since),
            StreamStdin::Piped,
        )?;
        Ok(Attachment {
            reader: Box::pin(s.reader),
            writer: Box::pin(s.writer.expect("piped stdin")),
            guard: Box::new(s.guard),
        })
    }

    fn log(&self, session: &SessionRef, since: u64, follow: bool) -> Result<LogStream> {
        self.log_with(session, since, follow, &LogFilter::default())
    }

    fn log_with(
        &self,
        session: &SessionRef,
        since: u64,
        follow: bool,
        filter: &LogFilter,
    ) -> Result<LogStream> {
        // Stdin closed at once: this connection cannot write to the session.
        let s = self.stream(
            &session.host,
            args::log_with(session, since, follow, filter),
            StreamStdin::Closed,
        )?;
        Ok(LogStream {
            reader: Box::pin(s.reader),
            guard: Box::new(s.guard),
        })
    }

    fn log_flags(&self, host: &str) -> super::LogFlags {
        self.filterless.get(host)
    }

    fn set_log_flags(&self, host: &str, flags: super::LogFlags) {
        self.filterless.set(host, flags);
    }

    fn reset_log_flags(&self, host: &str) {
        self.filterless.reset(host);
    }

    fn read_file(&self, session: &SessionRef, path: &str) -> Result<LogStream> {
        let s = self.stream(&session.host, args::cat(session, path), StreamStdin::Closed)?;
        Ok(LogStream {
            reader: Box::pin(s.reader),
            guard: Box::new(s.guard),
        })
    }

    async fn file_size(&self, session: &SessionRef, path: &str) -> Result<u64> {
        parse_size(
            &self
                .output(&session.host, args::cat_size(session, path))
                .await?,
        )
    }

    async fn host_file(&self, host: &str, path: &str) -> Result<Vec<u8>> {
        self.output(host, args::host_cat(path)).await
    }

    async fn host_digest(&self, host: &str, path: &str) -> Result<(String, u64)> {
        super::parse_digest(&self.output(host, args::host_digest(path)).await?)
    }

    async fn host_run(
        &self,
        host: &str,
        command: &[String],
        stdin: Vec<u8>,
        limit: Duration,
    ) -> Result<Vec<u8>> {
        let run = async {
            let stream = self.connect(host).await?;
            let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
            // `_cancel` lives as long as this call: never cancelled.
            let (_cancel, cancelled) = oneshot::channel::<()>();
            let code = exec(
                stream,
                &args::host_run(command, limit),
                Stdin::Piped(futures::io::Cursor::new(stdin)),
                &mut stdout,
                &mut stderr,
                cancelled,
            )
            .await?
            .ok_or_else(|| anyhow!("cancelled"))?;
            if code != 0 {
                // With pipes, babysit prints the command's stderr there too.
                let said = if stdout.is_empty() { &stderr } else { &stdout };
                return Err(ProcessFailed {
                    command: "babysit run".to_owned(),
                    code: Some(code),
                    stderr: String::from_utf8_lossy(said).trim().to_owned(),
                }
                .into());
            }
            Ok(stdout)
        };
        // babysit ends the command at `limit`; a little more to say so.
        with_timeout(run, limit + CALL_TIMEOUT)
            .await
            .unwrap_or_else(|| bail!("babysit run on {host} timed out"))
    }

    /// `babysit put` with `data` as its stdin, on the caller's task. No
    /// [`CALL_TIMEOUT`]: an upload takes as long as its size needs; a
    /// silent host ends it after [`KEEPALIVE_TIMEOUT`].
    async fn write_file(
        &self,
        session: &SessionRef,
        name: &str,
        data: BoxReader,
    ) -> Result<String> {
        let host = &session.host;
        let stream = self.connect(host).await?;
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        // `_cancel` lives as long as this call: never cancelled.
        let (_cancel, cancelled) = oneshot::channel::<()>();
        let code = exec(
            stream,
            &args::put(session, name),
            Stdin::Piped(data),
            &mut stdout,
            &mut stderr,
            cancelled,
        )
        .await
        .map_err(|e| e.context(format!("babysit put on {host}")))?
        .ok_or_else(|| anyhow!("cancelled"))?;
        if code != 0 {
            return Err(ProcessFailed {
                command: "babysit put".to_owned(),
                code: Some(code),
                stderr: String::from_utf8_lossy(&stderr).trim().to_owned(),
            }
            .into());
        }
        parse_put(&stdout)
    }

    fn events(&self, host: &str, scope: SessionScope) -> Result<LogStream> {
        // `babysit events` ends when its stdin closes: keep it open.
        let s = self.stream(host, args::events(scope), StreamStdin::Open)?;
        Ok(LogStream {
            reader: Box::pin(s.reader),
            guard: Box::new(s.guard),
        })
    }

    async fn screenshot(&self, session: &SessionRef) -> Result<Screen> {
        parse_screenshot(
            &self
                .output(&session.host, args::screenshot(session))
                .await?,
        )
    }

    async fn list(&self, host: &str, scope: SessionScope) -> Result<Vec<SessionInfo>> {
        parse_host_list(&self.output(host, args::list(scope)).await?, host)
    }

    /// None: no babysit runs on this machine; the user configures hosts.
    fn base_hosts(&self) -> Vec<String> {
        Vec::new()
    }

    /// The tailnet hosts of `known` and those the first of them to answer
    /// reports (`babysit hosts --json` there). They are all asked at once,
    /// so a host that is asleep or off the tailnet holds nothing up. No
    /// `local`. A host of `known` takes the online state the answer
    /// reports for it; one it does not report is not known to be either.
    async fn hosts(&self, known: &[String]) -> Result<Vec<RemoteHost>> {
        let seeds: Vec<&String> = known
            .iter()
            .filter(|h| h.starts_with(HOST_SCHEME))
            .collect();
        let mut out: Vec<RemoteHost> = seeds.iter().map(|h| RemoteHost::new(*h)).collect();
        if seeds.is_empty() {
            return Ok(out);
        }
        let asks = seeds.iter().map(|seed| self.hosts_via(seed).boxed());
        // The first answer; the others are dropped (their connections end).
        let (found, _) = futures::future::select_ok(asks).await?;
        for h in found {
            match out.iter_mut().find(|o| o.host == h.host) {
                Some(seed) => seed.online = h.online,
                None => out.push(h),
            }
        }
        Ok(out)
    }

    async fn run(&self, spec: &RunSpec) -> Result<SessionRef> {
        let out = self.output(&spec.host, args::run(spec, None)).await?;
        let v: Value = serde_json::from_slice(&out)?;
        let id = v
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("run without id: {v}"))?;
        Ok(SessionRef::new(spec.host.clone(), id))
    }

    async fn kill(&self, session: &SessionRef) -> Result<()> {
        self.output(&session.host, args::kill(session))
            .await
            .map(|_| ())
    }

    async fn send_keyed(&self, session: &SessionRef, key: &str, text: &str) -> Result<KeyedSend> {
        let args = args::send_keyed(session, key, text);
        // Every failure babysit decides exits 1 with its outcome on stdout;
        // a connection that failed (babysit's 255) is an error here.
        let (code, stdout, stderr) = self.output_status(&session.host, &args).await?;
        parse_keyed_send(
            &format!("babysit send on {}", session.host),
            Some(code),
            &stdout,
            &String::from_utf8_lossy(&stderr),
        )
    }

    async fn set_title(&self, session: &SessionRef, title: Option<&str>) -> Result<()> {
        self.output(&session.host, args::title(session, title))
            .await
            .map(|_| ())
    }

    async fn host_label(&self, host: &str, change: super::LabelChange) -> Result<Option<String>> {
        let out = self.output(host, args::host_label(&change)).await?;
        super::parse_host_label(&out)
    }
}

#[cfg(test)]
mod tests;

//! How bytes reach a babysit session. Views and the reducer never see this.
//!
//! [`Transport`] is the interface; [`CliTransport`] runs the `babysit` CLI
//! (macOS), and [`TailnetTransport`] speaks babysit's exec protocol to
//! `babysit serve` on tailnet hosts directly (iOS). Both send the same
//! `babysit` arguments ([`args`]). [`SharedTransport`] is a cheap,
//! cloneable, type-erased handle the app keeps so it does not need to be
//! generic over the transport.

use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use futures::future::{Either, select};
use futures::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use serde_json::Value;

use crate::screen::{Screen, parse_screenshot};

mod tailnet;
pub use tailnet::TailnetTransport;

/// The `babysit` arguments (after `--host <host>`) of each operation, the
/// same for every transport.
pub(crate) mod args {
    use super::{LogFilter, RunSpec, SessionRef, SessionScope};

    fn owned(args: &[&str]) -> Vec<String> {
        args.iter().map(|&a| a.to_owned()).collect()
    }

    /// `args` restricted to `scope`: `--recent <secs>s` (babysit 0.28.0)
    /// and `--cmd-max N` (babysit 0.32.0) when it has them.
    fn scoped(mut args: Vec<String>, scope: SessionScope) -> Vec<String> {
        if let Some(within) = scope.recent {
            let secs = within.as_secs();
            let window = if secs % 3600 == 0 {
                format!("{}h", secs / 3600)
            } else {
                format!("{secs}s")
            };
            args.extend(owned(&["--recent", &window]));
        }
        if let Some(max) = scope.cmd_max {
            args.extend(owned(&["--cmd-max", &max.to_string()]));
        }
        args
    }

    pub fn status(s: &SessionRef) -> Vec<String> {
        owned(&["status", "-s", &s.id, "--json"])
    }

    pub fn attach(s: &SessionRef, since: u64) -> Vec<String> {
        owned(&["attach", "-s", &s.id, "--since", &since.to_string()])
    }

    pub fn log(s: &SessionRef, since: u64, follow: bool) -> Vec<String> {
        let mut a = owned(&["log", "-s", &s.id, "--raw"]);
        if follow {
            a.push("--follow".to_owned());
        }
        a.extend(owned(&["--since", &since.to_string()]));
        a
    }

    /// [`log`] with `filter` (babysit 0.30.0): `--until N` when it has an
    /// end, one `--skip-json` per skip rule, `--skip-partial` (0.31.0) and
    /// `--last-kept N` (0.34.0).
    pub fn log_with(s: &SessionRef, since: u64, follow: bool, filter: &LogFilter) -> Vec<String> {
        let mut a = log(s, since, follow);
        if let Some(until) = filter.until {
            a.extend(owned(&["--until", &until.to_string()]));
        }
        for rule in filter.skip {
            a.extend(owned(&["--skip-json", rule]));
        }
        if filter.skip_partial {
            a.push("--skip-partial".to_owned());
        }
        if let Some(bytes) = filter.last_kept {
            a.extend(owned(&["--last-kept", &bytes.to_string()]));
        }
        a
    }

    pub fn events(scope: SessionScope) -> Vec<String> {
        scoped(owned(&["events", "--interval", "1s"]), scope)
    }

    pub fn screenshot(s: &SessionRef) -> Vec<String> {
        owned(&["screenshot", "-s", &s.id, "--format", "json"])
    }

    /// `babysit cat` (0.26.0): a relative `path` starts at the session's
    /// working directory. `--` keeps a path that starts with `-` a path.
    pub fn cat(s: &SessionRef, path: &str) -> Vec<String> {
        owned(&["cat", "-s", &s.id, "--", path])
    }

    /// [`cat`] of a file of the host, of no session: `path` is absolute or
    /// starts with `~/`.
    pub fn host_cat(path: &str) -> Vec<String> {
        owned(&["cat", "--", path])
    }

    /// `babysit digest` of the file [`host_cat`] prints.
    pub fn host_digest(path: &str) -> Vec<String> {
        owned(&["digest", "--json", "--", path])
    }

    /// A command run to its end with pipes, of no session's. It takes its
    /// stdin from the caller and leaves an ended session.
    pub fn host_run(command: &[String], limit: std::time::Duration) -> Vec<String> {
        let mut a = owned(&["run", "--no-tty", "--no-parent", "--timeout"]);
        a.push(format!("{}s", limit.as_secs().max(1)));
        a.push("--".to_owned());
        a.extend(command.iter().cloned());
        a
    }

    /// `babysit cat --size`: the size of the file [`cat`] prints.
    pub fn cat_size(s: &SessionRef, path: &str) -> Vec<String> {
        owned(&["cat", "--size", "-s", &s.id, "--", path])
    }

    /// `babysit put` (0.27.0): stdin into a new file named `name` in the
    /// session's uploads directory on its host. `--` keeps a name that
    /// starts with `-` a name.
    pub fn put(s: &SessionRef, name: &str) -> Vec<String> {
        owned(&["put", "-s", &s.id, "--", name])
    }

    pub fn list(scope: SessionScope) -> Vec<String> {
        scoped(owned(&["list", "--json"]), scope)
    }

    pub fn hosts() -> Vec<String> {
        owned(&["hosts", "--json"])
    }

    pub fn tailnet_status() -> Vec<String> {
        owned(&["tailnet", "status", "--json"])
    }

    /// `babysit run`, detached, with `--id` when the spec names one and
    /// `--cwd cwd` when given. No `--namespace`: the app does not use
    /// babysit's namespaces (who owns a session is its `parent`).
    pub fn run(spec: &RunSpec, cwd: Option<&str>) -> Vec<String> {
        let mut a = owned(&["run", "-d", "--no-tty", "--json"]);
        if let Some(id) = &spec.id {
            a.extend(owned(&["--id", id]));
        }
        if let Some(cwd) = cwd {
            a.extend(owned(&["--cwd", cwd]));
        }
        a.push("--".to_owned());
        a.extend(spec.command.iter().cloned());
        a
    }

    pub fn kill(s: &SessionRef) -> Vec<String> {
        owned(&["kill", "-s", &s.id])
    }

    /// `babysit send --key` (see [`super::Transport::send_keyed`]): `text`
    /// and the newline babysit appends, at most once per `key`. `--` keeps
    /// a text that starts with `-` a text.
    pub fn send_keyed(s: &SessionRef, key: &str, text: &str) -> Vec<String> {
        owned(&["send", "-s", &s.id, "--key", key, "--json", "--", text])
    }

    /// `babysit host-label --json` (0.40.0): reads the label, sets it or
    /// clears it, as `change` says.
    pub fn host_label(change: &super::LabelChange) -> Vec<String> {
        let mut a = owned(&["host-label", "--json"]);
        match change {
            super::LabelChange::Read => {}
            super::LabelChange::Set(t) => a.extend(owned(&["--", t])),
            super::LabelChange::Clear => a.push("--clear".to_owned()),
        }
        a
    }

    /// `babysit title`: sets `title`, or clears it with `None`.
    pub fn title(s: &SessionRef, title: Option<&str>) -> Vec<String> {
        let mut a = owned(&["title", "-s", &s.id]);
        match title {
            Some(t) => a.extend(owned(&["--", t])),
            None => a.push("--clear".to_owned()),
        }
        a
    }
}

/// Which sessions of a host [`Transport::events`] and [`Transport::list`]
/// ask for, and how long their `cmd` may be. A babysit that does not take
/// the flags rejects them with a usage error ([`ProcessFailed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionScope {
    /// Only sessions that have not finished (dead ones too) and those
    /// whose state changed within this long (`--recent`, whole seconds,
    /// babysit 0.28.0); `None`: every session.
    pub recent: Option<Duration>,
    /// Each `cmd` element cut to at most this many bytes, plus `…`
    /// (`--cmd-max`, babysit 0.32.0); `None`: whole.
    pub cmd_max: Option<usize>,
}

impl SessionScope {
    /// The window of [`Self::RECENT`]: what the list shows of ended
    /// sessions.
    pub const RECENT_WINDOW: Duration = Duration::from_secs(6 * 3600);
    /// Every session, whole.
    pub const ALL: Self = Self {
        recent: None,
        cmd_max: None,
    };
    /// Sessions that have not finished and those changed within
    /// [`Self::RECENT_WINDOW`], whole.
    pub const RECENT: Self = Self::within(Self::RECENT_WINDOW);

    /// Sessions that have not finished and those changed within `window`
    /// (rounded up to whole seconds, at least one), whole.
    pub const fn within(window: Duration) -> Self {
        let secs = window.as_secs() + (window.subsec_nanos() > 0) as u64;
        let secs = if secs == 0 { 1 } else { secs };
        Self {
            recent: Some(Duration::from_secs(secs)),
            cmd_max: None,
        }
    }

    /// This scope with each `cmd` element cut to `max` bytes (or whole
    /// with `None`).
    pub const fn cmd_max(self, max: Option<usize>) -> Self {
        Self {
            cmd_max: max,
            ..self
        }
    }

    /// Whether it holds every ended session the list shows: every
    /// session, or a window at least [`Self::RECENT_WINDOW`] long.
    pub fn has_ended(&self) -> bool {
        self.recent.is_none_or(|w| w >= Self::RECENT_WINDOW)
    }
}

/// A session on a host. `host` is `local`, an SSH destination or `ts://name`.
#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
pub struct SessionRef {
    pub host: String,
    pub id: String,
}

impl SessionRef {
    pub fn new(host: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            id: id.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    Running,
    /// Exited, killed or any other non-running state reported by babysit.
    Stopped(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStatus {
    pub state: SessionState,
    pub output_bytes: u64,
    pub exit_code: Option<i64>,
}

impl SessionStatus {
    pub fn is_running(&self) -> bool {
        self.state == SessionState::Running
    }

    /// Its state in a word: how it ended, or `running`.
    pub fn state_text(&self) -> String {
        match &self.state {
            SessionState::Running => "running".to_owned(),
            SessionState::Stopped(how) => how.clone(),
        }
    }
}

/// What a session's program reports it is doing: a session row's
/// `activity` (`babysit list --json` and `babysit events`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    /// Working (pi: a run is under way).
    Busy,
    /// Waiting for input.
    Idle,
}

impl Activity {
    /// `busy` or `idle`; `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "busy" => Some(Self::Busy),
            "idle" => Some(Self::Idle),
            _ => None,
        }
    }
}

/// A row of `babysit list --json` (or of a `babysit events` snapshot).
///
/// babysit 0.21.0 rows: `id`, `host` (`local` or `ts://<name>`, with
/// `--all-hosts`), `namespace`, `state`, `status`, `alive`, `exit_code`,
/// `started_at`, `last_change`, `cmd`, `note`; `parent` since 0.25.0. The
/// app does not read `namespace` (it stays in `raw`). `status` accounts for a dead
/// owner (`dead`), while `state` (and `babysit status`) can still say
/// `running` for such a session. There is no working directory; `cwd` is
/// read when a later version adds it. `title` (babysit 0.22.0, `run --title` or `babysit
/// title`) is a human-readable name. `activity` (`busy` or `idle`) is what
/// the session's own program last reported (pi-babysit sets it for pi);
/// older babysit has none. The whole row is kept in `raw`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    /// `local` when the row has no host.
    pub host: String,
    pub id: String,
    /// `running`, `exited`, `killed`, `dead`, ... (`unknown` when absent):
    /// babysit's `status`, else derived from `state` and `alive`. This is
    /// what the app trusts for liveness.
    pub state: String,
    pub alive: Option<bool>,
    pub exit_code: Option<i64>,
    /// RFC 3339 timestamp as babysit prints it.
    pub started_at: Option<String>,
    pub cwd: Option<String>,
    /// Human-readable title, when the session has one.
    pub title: Option<String>,
    /// What the session's program last reported it is doing (`activity`),
    /// when it reported it: absent, `null` (never set or cleared, or the
    /// session does not run) and a value the app does not know are `None`.
    /// Any program can set it; it is not tied to pi.
    pub activity: Option<Activity>,
    /// Id of the session this one was started from (babysit 0.25.0:
    /// the inherited `$BABYSIT_SESSION_ID`, on any host), when there is one
    /// (`None` for a `null`, empty or absent `parent`). A pi agent without
    /// one is top-level, the user's: the app controls it (see
    /// [`crate::agent::detect`]).
    pub parent: Option<String>,
    pub cmd: Vec<String>,
    pub raw: Value,
}

impl SessionInfo {
    /// Reads one list row. Fails only without a string `id`.
    pub fn from_value(raw: Value) -> Result<Self> {
        let s = |k: &str| raw.get(k).and_then(Value::as_str).map(str::to_owned);
        let id = s("id").ok_or_else(|| anyhow!("list row without id: {raw}"))?;
        let alive = raw.get("alive").and_then(Value::as_bool);
        // babysit's `status` already accounts for a dead owner. Older
        // babysit only has `state`, which stays `running` for a session whose
        // owner died (`alive: false`); its CLI shows that as `dead`.
        let state = match s("status").or_else(|| s("state")) {
            Some(st) if (st == "running" || st == "starting") && alive == Some(false) => {
                "dead".to_owned()
            }
            Some(st) => st,
            None => "unknown".to_owned(),
        };
        Ok(Self {
            host: s("host").unwrap_or_else(|| "local".to_owned()),
            id,
            state,
            alive,
            exit_code: raw.get("exit_code").and_then(Value::as_i64),
            started_at: s("started_at"),
            cwd: s("cwd"),
            title: s("title").filter(|t| !t.trim().is_empty()),
            activity: s("activity").as_deref().and_then(Activity::parse),
            parent: s("parent").filter(|p| !p.is_empty()),
            cmd: raw
                .get("cmd")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
            raw,
        })
    }

    pub fn session_ref(&self) -> SessionRef {
        SessionRef::new(self.host.clone(), self.id.clone())
    }

    /// The session is live: `running`, or `starting` (with an owner that
    /// is alive, else it is `dead`, see [`SessionInfo::from_value`]).
    pub fn is_running(&self) -> bool {
        is_live_state(&self.state)
    }

    /// The row as the [`SessionStatus`] of a session that does not run
    /// (`None` while it runs). `output_bytes` is unknown here (0).
    pub fn ended_status(&self) -> Option<SessionStatus> {
        (!self.is_running()).then(|| SessionStatus {
            state: SessionState::Stopped(self.state.clone()),
            output_bytes: 0,
            exit_code: self.exit_code,
        })
    }
}

/// Whether a babysit session state is live: `running`, or `starting` (the
/// session is being started; it counts as running, not as ended).
fn is_live_state(state: &str) -> bool {
    matches!(state, "running" | "starting")
}

/// Parses `babysit --host HOST list --json`: every row's `host` is `host`.
pub fn parse_host_list(json: &[u8], host: &str) -> Result<Vec<SessionInfo>> {
    let mut rows = parse_list(json)?;
    for r in &mut rows {
        r.host = host.to_owned();
        r.raw["host"] = Value::String(host.to_owned());
    }
    Ok(rows)
}

/// Parses `babysit list [--all-hosts] --json`. Rows without an id are skipped.
pub fn parse_list(json: &[u8]) -> Result<Vec<SessionInfo>> {
    let v: Value = serde_json::from_slice(json).context("list JSON")?;
    // Rows are taken out of the parsed list, not copied.
    let Value::Array(rows) = v else {
        bail!("list output is not an array");
    };
    Ok(rows
        .into_iter()
        .filter_map(|r| SessionInfo::from_value(r).ok())
        .collect())
}

/// A remote host as `babysit hosts` lists it (see [`Transport::hosts`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteHost {
    /// The `--host` value (`ts://<name>`).
    pub host: String,
    /// Whether the host is on the tailnet now, as babysit reports it
    /// (Tailscale's view: a node that was terminated but is still
    /// registered is offline): `None` when babysit does not say.
    pub online: Option<bool>,
}

impl RemoteHost {
    /// `host`, its online state not known.
    pub fn new(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            online: None,
        }
    }

    /// babysit reports the host offline.
    pub fn is_offline(&self) -> bool {
        self.online == Some(false)
    }
}

/// A `babysit hosts --json` row's `online`: `true` or `false`; `None`
/// when it is missing, `null` or not a boolean.
pub(crate) fn row_online(row: &Value) -> Option<bool> {
    row.get("online").and_then(Value::as_bool)
}

/// Parses `babysit hosts --json` into `--host` values (`ts://<name>`),
/// each with its online state (`online`).
///
/// babysit 0.20.0 prints objects with `host` (`ts://<name>`) and `name`
/// (0.24 adds `online`); plain strings are accepted too, their online
/// state not known.
pub fn parse_hosts(json: &[u8]) -> Result<Vec<RemoteHost>> {
    let v: Value = serde_json::from_slice(json).context("hosts JSON")?;
    let rows = v
        .as_array()
        .ok_or_else(|| anyhow!("hosts output is not an array"))?;
    Ok(rows
        .iter()
        .filter_map(|h| {
            let host = h
                .as_str()
                .map(str::to_owned)
                .or_else(|| h.get("host").and_then(Value::as_str).map(str::to_owned))
                .or_else(|| {
                    h.get("name")
                        .and_then(Value::as_str)
                        .map(|n| format!("ts://{n}"))
                })?;
            Some(RemoteHost {
                host,
                online: row_online(h),
            })
        })
        .collect())
}

/// Babysit's node names: `babysit-<name>` for the host `ts://<name>`.
const NODE_PREFIX: &str = "babysit-";

/// Parses `babysit tailnet status --json` into this machine's `ts://<name>`
/// host. A `host` field (`ts://<name>`) is taken as it is; without one, the
/// name comes from `node` (`babysit-<name>`) as `babysit hosts` derives it.
/// `None` without a node (no serve, or not on the tailnet).
///
/// babysit 0.24.6 prints `{"node": "babysit-<name>", "auth": ..., "ipv4":
/// ..., "listening": ...}`.
pub fn parse_tailnet_self(json: &[u8]) -> Result<Option<String>> {
    let v: Value = serde_json::from_slice(json).context("tailnet status JSON")?;
    let field = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    if let Some(host) = field("host").filter(|h| h.starts_with("ts://") && h.len() > 5) {
        return Ok(Some(host.to_owned()));
    }
    Ok(field("node")
        .and_then(|n| n.strip_prefix(NODE_PREFIX))
        .filter(|n| !n.is_empty())
        .map(|n| format!("ts://{n}")))
}

/// What to start with `run`. It always starts in the home folder of its
/// host: there is no choice of folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSpec {
    pub host: String,
    /// The session id to give it (`run --id`); `None`: babysit makes one.
    /// A client that names it can repeat a `run` whose answer it lost
    /// without starting a second session (babysit refuses an id that
    /// exists).
    pub id: Option<String>,
    pub command: Vec<String>,
}

/// What `babysit send --key --json` decided (see `docs/concepts.md`,
/// "Idempotent send", of babysit). A send whose outcome babysit could not
/// tell (no JSON: the connection broke, the call timed out) is an error
/// of [`Transport::send_keyed`] instead, and so is a babysit CLI that
/// predates `--key` (a usage error, [`ProcessFailed::is_usage_error`]);
/// neither wrote anything twice, so the same key may be sent again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyedSend {
    /// The text and its newline were written; `duplicate`: by an earlier
    /// send with this key. `offset`: the output size before they were.
    Sent { offset: u64, duplicate: bool },
    /// The key recorded a failure after part of the text may have been
    /// written (`written: "maybe"`): repeats of the key fail the same way.
    Maybe { error: String },
    /// Nothing was written and the key recorded nothing (`written:
    /// "none"`): the same key may be sent again.
    Unwritten { error: String },
    /// The session's worker predates `send --key` (`unsupported: "key"`):
    /// nothing was written.
    Unsupported { error: String },
}

/// Reads what `babysit send --key --json` printed (`stdout`) and how it
/// exited (`code`, `None` for a signal; `stderr`): the one JSON object
/// babysit prints for every outcome it decides, else an error (a
/// [`ProcessFailed`] when it exited with a failure).
pub(crate) fn parse_keyed_send(
    command: &str,
    code: Option<i32>,
    stdout: &[u8],
    stderr: &str,
) -> Result<KeyedSend> {
    let object = serde_json::from_slice::<Value>(stdout)
        .ok()
        .filter(Value::is_object);
    let Some(v) = object else {
        if code == Some(0) {
            bail!(
                "{command} printed no outcome: {:?}",
                String::from_utf8_lossy(stdout)
            );
        }
        return Err(ProcessFailed {
            command: command.to_owned(),
            code,
            stderr: stderr.trim().to_owned(),
        }
        .into());
    };
    let error = || {
        v.get("error")
            .and_then(Value::as_str)
            .unwrap_or("failed")
            .to_owned()
    };
    if v.get("sent").is_some() {
        return Ok(KeyedSend::Sent {
            offset: v.get("offset").and_then(Value::as_u64).unwrap_or(0),
            duplicate: v.get("duplicate").and_then(Value::as_bool) == Some(true),
        });
    }
    if v.get("unsupported").and_then(Value::as_str) == Some("key") {
        return Ok(KeyedSend::Unsupported { error: error() });
    }
    match v.get("written").and_then(Value::as_str) {
        Some("maybe") => Ok(KeyedSend::Maybe { error: error() }),
        Some("none") => Ok(KeyedSend::Unwritten { error: error() }),
        _ => bail!("{command} printed an outcome it does not explain: {v}"),
    }
}

pub type BoxReader = Pin<Box<dyn AsyncRead + Send>>;
pub type BoxWriter = Pin<Box<dyn AsyncWrite + Send>>;

/// An open byte pipe to a session: reads its output from the requested
/// offset, writes to its stdin. Dropping it ends the attachment only; the
/// session keeps running.
pub struct Attachment {
    pub reader: BoxReader,
    pub writer: BoxWriter,
    /// Keeps the underlying connection (for the CLI: the attach process)
    /// alive; dropping it closes the connection.
    pub guard: Box<dyn StreamGuard>,
}

/// A read-only byte stream of a session's raw output. It has no way to write
/// to the session. Dropping it ends the stream only.
pub struct LogStream {
    pub reader: BoxReader,
    /// Keeps the underlying connection (for the CLI: the log process) alive.
    pub guard: Box<dyn StreamGuard>,
}

/// What a `babysit log` leaves out (babysit 0.30.0, see
/// [`Transport::log_with`]). The default leaves out nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogFilter {
    /// Stop after the line that holds byte `until - 1` (`--until`): no line
    /// that starts at or after `until` is sent.
    pub until: Option<u64>,
    /// `--skip-json` rules, each `K=V[,K=V...]`: a complete line that is a
    /// JSON object whose leading top-level string members match every
    /// `K=V` of one rule is replaced by a marker line
    /// ([`crate::framing::skip_marker`]) that says how long it was.
    pub skip: &'static [&'static str],
    /// `--skip-partial` (babysit 0.31.0): when the first line read starts
    /// before `since` (byte `since - 1` is not a LF), it is replaced by one
    /// skip marker for its bytes from `since` through its LF. Only for a
    /// read that drops that partial line anyway, never for one that
    /// resumes inside a line it continues.
    pub skip_partial: bool,
    /// `--last-kept BYTES` (babysit 0.34.0, with `until`): only the end of
    /// the range is sent, from the latest line start `S` from which the
    /// lines not skipped hold `BYTES` (or the first line start when they
    /// never do); the bytes from `since` to `S` come as one skip marker
    /// first, so offsets stay exact. One round trip for what a reader that
    /// wants that many bytes of lines shown would otherwise read in growing
    /// steps (see [`crate::tail::read_window`]).
    pub last_kept: Option<u64>,
}

impl LogFilter {
    /// Leaves out nothing: a plain `babysit log`.
    pub fn is_empty(&self) -> bool {
        self.until.is_none()
            && self.skip.is_empty()
            && !self.skip_partial
            && self.last_kept.is_none()
    }

    /// What of this filter a babysit taking `flags` is given.
    pub fn within(&self, flags: LogFlags) -> LogFilter {
        match flags {
            LogFlags::Plain => LogFilter::default(),
            LogFlags::Filters => LogFilter {
                skip_partial: false,
                last_kept: None,
                ..*self
            },
            LogFlags::SkipPartial => LogFilter {
                last_kept: None,
                ..*self
            },
            LogFlags::LastKept => *self,
        }
    }
}

/// Which `babysit log` flags a host's babysit takes. Ordered: each level
/// takes those of the levels below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogFlags {
    /// None of them (older than 0.30.0): a plain `babysit log`.
    Plain,
    /// `--until` and `--skip-json` (0.30.0).
    Filters,
    /// Also `--skip-partial` (0.31.0).
    SkipPartial,
    /// Also `--last-kept` (0.34.0).
    LastKept,
}

impl LogFlags {
    /// The newest level, assumed until a host rejects it.
    pub const NEWEST: LogFlags = LogFlags::LastKept;

    /// The level to try after a babysit rejected `filter` (given at its
    /// level): the one below what it used.
    pub fn below(filter: &LogFilter) -> LogFlags {
        if filter.last_kept.is_some() {
            LogFlags::SkipPartial
        } else if filter.skip_partial {
            LogFlags::Filters
        } else {
            LogFlags::Plain
        }
    }
}

/// Whether `e` is a babysit process's usage error
/// ([`ProcessFailed::is_usage_error`]): it rejected the command line.
pub(crate) fn is_usage_error(e: &anyhow::Error) -> bool {
    e.downcast_ref::<ProcessFailed>()
        .is_some_and(ProcessFailed::is_usage_error)
}

/// What keeps a stream's connection open (dropping it closes the
/// connection), and says how the connection ended.
///
/// A reader that ends looks the same whether the output was complete or
/// the connection failed; [`StreamGuard::finish`] tells them apart.
pub trait StreamGuard: Send {
    /// Called once the stream's reader ended: waits for the connection to
    /// close and says whether it ended cleanly. An error says that what was
    /// read may be incomplete; for the CLI the babysit process exited with
    /// a failure, and the error is a [`ProcessFailed`]. A transport that
    /// cannot tell reports success.
    fn finish(&mut self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

/// Nothing to keep open, and nothing that can fail.
impl StreamGuard for () {}

/// A babysit process behind a stream that exited with a failure status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessFailed {
    /// The babysit command, such as `babysit log`.
    pub command: String,
    /// The exit code; `None` when a signal ended the process.
    pub code: Option<i32>,
    /// The end of what the process wrote to stderr.
    pub stderr: String,
}

impl ProcessFailed {
    /// babysit rejected the command line (clap's usage error: exit status 2
    /// with a usage text), as an older babysit does for a subcommand or an
    /// argument it does not have.
    pub fn is_usage_error(&self) -> bool {
        self.code == Some(2) && self.stderr.contains("Usage:")
    }
}

impl std::fmt::Display for ProcessFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code {
            Some(code) => write!(f, "{} failed (exit status {code})", self.command)?,
            None => write!(f, "{} was killed", self.command)?,
        }
        if !self.stderr.is_empty() {
            write!(f, ": {}", self.stderr)?;
        }
        Ok(())
    }
}

impl std::error::Error for ProcessFailed {}

pub trait Transport: Send + Sync + 'static {
    /// The session's state and output size. babysit 0.21.0 reports
    /// `running` for a session whose owner died; the list row's status
    /// ([`SessionInfo::state`]) says `dead`.
    fn status(&self, session: &SessionRef) -> impl Future<Output = Result<SessionStatus>> + Send;
    /// Streams the session output from byte `since` on, with stdin attached.
    fn attach(&self, session: &SessionRef, since: u64) -> Result<Attachment>;
    /// Streams the session's raw output from byte `since` on. With `follow`
    /// it follows the output until the session exits; without, it ends at
    /// the current end of the output. Read-only by construction: nothing is
    /// ever written to the session.
    fn log(&self, session: &SessionRef, since: u64, follow: bool) -> Result<LogStream>;
    /// [`Self::log`] leaving out what `filter` says (`--until`,
    /// `--skip-json`, babysit 0.30.0): skipped lines arrive as marker lines
    /// ([`crate::framing::skip_marker`]). An older babysit rejects the
    /// flags with a usage error ([`ProcessFailed`]) from
    /// [`StreamGuard::finish`], before any output. A transport without
    /// filters (the default) reads the plain output, which is a valid
    /// answer too.
    fn log_with(
        &self,
        session: &SessionRef,
        since: u64,
        follow: bool,
        filter: &LogFilter,
    ) -> Result<LogStream> {
        let _ = filter;
        self.log(session, since, follow)
    }
    /// Which of [`Self::log_with`]'s flags `host`'s babysit takes, as far as
    /// known (see [`Self::set_log_flags`]): for a transport with filters,
    /// the newest until it rejected some. A transport without filters (the
    /// default, whose [`Self::log_with`] reads the plain output) takes none:
    /// [`LogFlags::Plain`].
    fn log_flags(&self, host: &str) -> LogFlags {
        let _ = host;
        LogFlags::Plain
    }
    /// Remembers that `host`'s babysit takes only `flags` (it rejected
    /// more), for this transport and its clones: until
    /// [`Self::reset_log_flags`], or for a while (the transports'
    /// [`LOG_FLAGS_RETRY`]), after which the newest are tried again.
    fn set_log_flags(&self, host: &str, flags: LogFlags) {
        let _ = (host, flags);
    }
    /// Forgets what [`Self::set_log_flags`] remembered of `host`: its
    /// babysit may take more now. Called when the host's event stream says
    /// `hello` (babysit was restarted, perhaps upgraded).
    fn reset_log_flags(&self, host: &str) {
        let _ = host;
    }
    /// The session's current rendered terminal screen.
    fn screenshot(&self, session: &SessionRef) -> impl Future<Output = Result<Screen>> + Send;
    /// The bytes of the file at `path` on the session's host (`babysit
    /// cat`, babysit 0.26.0): `~` is that host's home directory and a
    /// relative path starts at the session's working directory. The file
    /// is complete only when [`StreamGuard::finish`] succeeds; an older
    /// babysit fails there with a usage error ([`ProcessFailed`]).
    fn read_file(&self, session: &SessionRef, path: &str) -> Result<LogStream> {
        let _ = path;
        bail!("no files on {}", session.host)
    }
    /// The size in bytes of the file [`Self::read_file`] reads (`babysit
    /// cat --size`). An older babysit without `--size` fails with a usage
    /// error.
    fn file_size(
        &self,
        session: &SessionRef,
        path: &str,
    ) -> impl Future<Output = Result<u64>> + Send {
        let host = session.host.clone();
        let _ = path;
        async move { bail!("no files on {host}") }
    }
    /// A whole small file of `host`, of no session (`babysit cat`): `path`
    /// is absolute or starts with `~/`.
    fn host_file(&self, host: &str, path: &str) -> impl Future<Output = Result<Vec<u8>>> + Send {
        let host = host.to_owned();
        let _ = path;
        async move { bail!("no files on {host}") }
    }
    /// The SHA-256 (hex) and the size of that file (`babysit digest`).
    fn host_digest(
        &self,
        host: &str,
        path: &str,
    ) -> impl Future<Output = Result<(String, u64)>> + Send {
        let host = host.to_owned();
        let _ = path;
        async move { bail!("no files on {host}") }
    }
    /// Runs `command` on `host` with `stdin`, at most `limit` long, and
    /// returns what it printed (`babysit run`). Failing is an error.
    fn host_run(
        &self,
        host: &str,
        command: &[String],
        stdin: Vec<u8>,
        limit: std::time::Duration,
    ) -> impl Future<Output = Result<Vec<u8>>> + Send {
        let host = host.to_owned();
        let _ = (command, stdin, limit);
        async move { bail!("no commands on {host}") }
    }
    /// Writes what `data` reads to a new file named `name` (a plain file
    /// name) for the session on its host (`babysit put`, babysit 0.27.0)
    /// and returns the absolute path written there:
    /// `~/.babysit/uploads/<session id>/<name>`, or `<name> 2.<ext>` and so
    /// on when that is taken. Failing to read `data` fails the upload: it
    /// never passes for a complete, shorter file. The host's babysit
    /// failing is a [`ProcessFailed`]; an older babysit fails with a usage
    /// error.
    fn write_file(
        &self,
        session: &SessionRef,
        name: &str,
        data: BoxReader,
    ) -> impl Future<Output = Result<String>> + Send {
        let host = session.host.clone();
        let _ = (name, data);
        async move { bail!("no files on {host}") }
    }
    /// `babysit events` of `host`, for the sessions in `scope`: `hello`, a
    /// snapshot of its sessions, then their changes, as JSON lines (see
    /// [`crate::watch`]). A transport without events fails here with
    /// [`Unsupported`], and a host whose babysit rejects the command line
    /// fails with a usage error ([`ProcessFailed`]) from
    /// [`StreamGuard::finish`]: it is asked for every session, or has its
    /// list polled with [`Self::list`] instead. Any other failure (here,
    /// such as a babysit that cannot be started, or at the end) is a
    /// disconnect.
    fn events(&self, host: &str, scope: SessionScope) -> Result<LogStream> {
        let _ = scope;
        Err(Unsupported(format!("no session events on {host}")).into())
    }
    /// The sessions of `host` in `scope`, every one (rows have `host`
    /// set). A babysit that rejects the command line fails with a usage
    /// error ([`ProcessFailed`]).
    fn list(
        &self,
        host: &str,
        scope: SessionScope,
    ) -> impl Future<Output = Result<Vec<SessionInfo>>> + Send;
    /// The hosts this transport always reaches, before and whatever
    /// [`Self::hosts`] says: `local` for one that runs babysit on this
    /// machine, none for one that cannot (such as `TailnetTransport`,
    /// whose hosts the user adds).
    fn base_hosts(&self) -> Vec<String> {
        vec!["local".to_owned()]
    }
    /// Remote hosts, as `--host` values (`local` is not included), each
    /// with whether babysit reports it online. `known` are the hosts
    /// known so far, which a transport that cannot list hosts on its own
    /// asks (and includes).
    fn hosts(&self, known: &[String]) -> impl Future<Output = Result<Vec<RemoteHost>>> + Send;
    /// This machine as other machines name it, `ts://<name>` (the form
    /// [`Self::hosts`] lists), when its `babysit serve` is on the tailnet.
    /// `None` when it has no tailnet identity (or the transport cannot
    /// tell).
    fn self_host(&self) -> impl Future<Output = Result<Option<String>>> + Send {
        async { Ok(None) }
    }
    fn run(&self, spec: &RunSpec) -> impl Future<Output = Result<SessionRef>> + Send;
    fn kill(&self, session: &SessionRef) -> impl Future<Output = Result<()>> + Send;
    /// Writes `text` and a newline to the session's stdin at most once per
    /// `key` (`babysit send --key --json`): a repeat of the key writes
    /// nothing and reports the first send's outcome. An error when babysit
    /// could not tell the outcome (no answer; the same key may be sent
    /// again) or its CLI predates `--key` (a usage error, see
    /// [`is_usage_error`]). A transport without keyed sends (the default)
    /// answers [`KeyedSend::Unsupported`].
    fn send_keyed(
        &self,
        session: &SessionRef,
        key: &str,
        text: &str,
    ) -> impl Future<Output = Result<KeyedSend>> + Send {
        let error = format!("no keyed send on {}", session.host);
        let _ = (key, text);
        async move { Ok(KeyedSend::Unsupported { error }) }
    }
    /// Sets the session's title (`babysit title`), or removes it with
    /// `None`. Transports without titles fail, and so does a babysit older
    /// than 0.22.0.
    fn set_title(
        &self,
        session: &SessionRef,
        title: Option<&str>,
    ) -> impl Future<Output = Result<()>> + Send {
        let host = session.host.clone();
        let _ = title;
        async move { bail!("no session titles on {host}") }
    }
    /// Reads, sets or clears `host`'s label (`babysit host-label --json`,
    /// babysit 0.40.0): the human-readable name the host keeps for itself.
    /// Answers the label it has afterwards (`None`: none). Transports
    /// without labels fail, and so does an older babysit.
    fn host_label(
        &self,
        host: &str,
        change: LabelChange,
    ) -> impl Future<Output = Result<Option<String>>> + Send {
        let host = host.to_owned();
        let _ = change;
        async move { bail!("no host labels on {host}") }
    }
}

/// The transport has no such operation at all (as the defaults of
/// [`Transport::events`] answer), unlike a host or a babysit that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsupported(pub String);

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unsupported {}

/// Whether `e` says the transport has no such operation ([`Unsupported`]).
pub(crate) fn is_unsupported(e: &anyhow::Error) -> bool {
    e.is::<Unsupported>()
}

/// What [`Transport::host_label`] does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LabelChange {
    /// Only read it.
    Read,
    /// Set it.
    Set(String),
    /// Remove it.
    Clear,
}

/// Parses `babysit host-label --json` (`{"label": …}`).
pub fn parse_host_label(json: &[u8]) -> Result<Option<String>> {
    let v: Value = serde_json::from_slice(json).context("host-label JSON")?;
    Ok(v.get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned))
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// Object-safe form of [`Transport`], implemented for every transport.
trait DynTransport: Send + Sync + 'static {
    fn dyn_status<'a>(&'a self, session: &'a SessionRef) -> BoxFuture<'a, SessionStatus>;
    fn dyn_attach(&self, session: &SessionRef, since: u64) -> Result<Attachment>;
    fn dyn_log(&self, session: &SessionRef, since: u64, follow: bool) -> Result<LogStream>;
    fn dyn_log_with(
        &self,
        session: &SessionRef,
        since: u64,
        follow: bool,
        filter: &LogFilter,
    ) -> Result<LogStream>;
    fn dyn_log_flags(&self, host: &str) -> LogFlags;
    fn dyn_set_log_flags(&self, host: &str, flags: LogFlags);
    fn dyn_reset_log_flags(&self, host: &str);
    fn dyn_read_file(&self, session: &SessionRef, path: &str) -> Result<LogStream>;
    fn dyn_file_size<'a>(&'a self, session: &'a SessionRef, path: &'a str) -> BoxFuture<'a, u64>;
    fn dyn_host_file<'a>(&'a self, host: &'a str, path: &'a str) -> BoxFuture<'a, Vec<u8>>;
    fn dyn_host_digest<'a>(&'a self, host: &'a str, path: &'a str) -> BoxFuture<'a, (String, u64)>;
    fn dyn_host_run<'a>(
        &'a self,
        host: &'a str,
        command: &'a [String],
        stdin: Vec<u8>,
        limit: std::time::Duration,
    ) -> BoxFuture<'a, Vec<u8>>;
    fn dyn_write_file<'a>(
        &'a self,
        session: &'a SessionRef,
        name: &'a str,
        data: BoxReader,
    ) -> BoxFuture<'a, String>;
    fn dyn_events(&self, host: &str, scope: SessionScope) -> Result<LogStream>;
    fn dyn_screenshot<'a>(&'a self, session: &'a SessionRef) -> BoxFuture<'a, Screen>;
    fn dyn_list<'a>(
        &'a self,
        host: &'a str,
        scope: SessionScope,
    ) -> BoxFuture<'a, Vec<SessionInfo>>;
    fn dyn_base_hosts(&self) -> Vec<String>;
    fn dyn_hosts<'a>(&'a self, known: &'a [String]) -> BoxFuture<'a, Vec<RemoteHost>>;
    fn dyn_self_host(&self) -> BoxFuture<'_, Option<String>>;
    fn dyn_run<'a>(&'a self, spec: &'a RunSpec) -> BoxFuture<'a, SessionRef>;
    fn dyn_kill<'a>(&'a self, session: &'a SessionRef) -> BoxFuture<'a, ()>;
    fn dyn_send_keyed<'a>(
        &'a self,
        session: &'a SessionRef,
        key: &'a str,
        text: &'a str,
    ) -> BoxFuture<'a, KeyedSend>;
    fn dyn_set_title<'a>(
        &'a self,
        session: &'a SessionRef,
        title: Option<&'a str>,
    ) -> BoxFuture<'a, ()>;
    fn dyn_host_label<'a>(
        &'a self,
        host: &'a str,
        change: LabelChange,
    ) -> BoxFuture<'a, Option<String>>;
}

impl<T: Transport> DynTransport for T {
    fn dyn_status<'a>(&'a self, session: &'a SessionRef) -> BoxFuture<'a, SessionStatus> {
        Box::pin(self.status(session))
    }
    fn dyn_attach(&self, session: &SessionRef, since: u64) -> Result<Attachment> {
        self.attach(session, since)
    }
    fn dyn_log(&self, session: &SessionRef, since: u64, follow: bool) -> Result<LogStream> {
        self.log(session, since, follow)
    }
    fn dyn_log_with(
        &self,
        session: &SessionRef,
        since: u64,
        follow: bool,
        filter: &LogFilter,
    ) -> Result<LogStream> {
        self.log_with(session, since, follow, filter)
    }
    fn dyn_log_flags(&self, host: &str) -> LogFlags {
        self.log_flags(host)
    }
    fn dyn_set_log_flags(&self, host: &str, flags: LogFlags) {
        self.set_log_flags(host, flags)
    }
    fn dyn_reset_log_flags(&self, host: &str) {
        self.reset_log_flags(host)
    }
    fn dyn_read_file(&self, session: &SessionRef, path: &str) -> Result<LogStream> {
        self.read_file(session, path)
    }
    fn dyn_file_size<'a>(&'a self, session: &'a SessionRef, path: &'a str) -> BoxFuture<'a, u64> {
        Box::pin(self.file_size(session, path))
    }
    fn dyn_host_file<'a>(&'a self, host: &'a str, path: &'a str) -> BoxFuture<'a, Vec<u8>> {
        Box::pin(self.host_file(host, path))
    }
    fn dyn_host_digest<'a>(&'a self, host: &'a str, path: &'a str) -> BoxFuture<'a, (String, u64)> {
        Box::pin(self.host_digest(host, path))
    }
    fn dyn_host_run<'a>(
        &'a self,
        host: &'a str,
        command: &'a [String],
        stdin: Vec<u8>,
        limit: std::time::Duration,
    ) -> BoxFuture<'a, Vec<u8>> {
        Box::pin(self.host_run(host, command, stdin, limit))
    }
    fn dyn_write_file<'a>(
        &'a self,
        session: &'a SessionRef,
        name: &'a str,
        data: BoxReader,
    ) -> BoxFuture<'a, String> {
        Box::pin(self.write_file(session, name, data))
    }
    fn dyn_events(&self, host: &str, scope: SessionScope) -> Result<LogStream> {
        self.events(host, scope)
    }
    fn dyn_screenshot<'a>(&'a self, session: &'a SessionRef) -> BoxFuture<'a, Screen> {
        Box::pin(self.screenshot(session))
    }
    fn dyn_base_hosts(&self) -> Vec<String> {
        self.base_hosts()
    }
    fn dyn_list<'a>(
        &'a self,
        host: &'a str,
        scope: SessionScope,
    ) -> BoxFuture<'a, Vec<SessionInfo>> {
        Box::pin(self.list(host, scope))
    }
    fn dyn_hosts<'a>(&'a self, known: &'a [String]) -> BoxFuture<'a, Vec<RemoteHost>> {
        Box::pin(self.hosts(known))
    }
    fn dyn_self_host(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(self.self_host())
    }
    fn dyn_run<'a>(&'a self, spec: &'a RunSpec) -> BoxFuture<'a, SessionRef> {
        Box::pin(self.run(spec))
    }
    fn dyn_kill<'a>(&'a self, session: &'a SessionRef) -> BoxFuture<'a, ()> {
        Box::pin(self.kill(session))
    }
    fn dyn_send_keyed<'a>(
        &'a self,
        session: &'a SessionRef,
        key: &'a str,
        text: &'a str,
    ) -> BoxFuture<'a, KeyedSend> {
        Box::pin(self.send_keyed(session, key, text))
    }
    fn dyn_set_title<'a>(
        &'a self,
        session: &'a SessionRef,
        title: Option<&'a str>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(self.set_title(session, title))
    }
    fn dyn_host_label<'a>(
        &'a self,
        host: &'a str,
        change: LabelChange,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(self.host_label(host, change))
    }
}

/// A cloneable, type-erased [`Transport`].
#[derive(Clone)]
pub struct SharedTransport(Arc<dyn DynTransport>);

impl SharedTransport {
    pub fn new(transport: impl Transport) -> Self {
        Self(Arc::new(transport))
    }
}

impl std::fmt::Debug for SharedTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedTransport")
    }
}

impl Transport for SharedTransport {
    async fn status(&self, session: &SessionRef) -> Result<SessionStatus> {
        self.0.dyn_status(session).await
    }
    fn attach(&self, session: &SessionRef, since: u64) -> Result<Attachment> {
        self.0.dyn_attach(session, since)
    }
    fn log(&self, session: &SessionRef, since: u64, follow: bool) -> Result<LogStream> {
        self.0.dyn_log(session, since, follow)
    }
    fn log_with(
        &self,
        session: &SessionRef,
        since: u64,
        follow: bool,
        filter: &LogFilter,
    ) -> Result<LogStream> {
        self.0.dyn_log_with(session, since, follow, filter)
    }
    fn log_flags(&self, host: &str) -> LogFlags {
        self.0.dyn_log_flags(host)
    }
    fn set_log_flags(&self, host: &str, flags: LogFlags) {
        self.0.dyn_set_log_flags(host, flags)
    }
    fn reset_log_flags(&self, host: &str) {
        self.0.dyn_reset_log_flags(host)
    }
    fn read_file(&self, session: &SessionRef, path: &str) -> Result<LogStream> {
        self.0.dyn_read_file(session, path)
    }
    async fn file_size(&self, session: &SessionRef, path: &str) -> Result<u64> {
        self.0.dyn_file_size(session, path).await
    }
    async fn host_file(&self, host: &str, path: &str) -> Result<Vec<u8>> {
        self.0.dyn_host_file(host, path).await
    }
    async fn host_digest(&self, host: &str, path: &str) -> Result<(String, u64)> {
        self.0.dyn_host_digest(host, path).await
    }
    async fn host_run(
        &self,
        host: &str,
        command: &[String],
        stdin: Vec<u8>,
        limit: std::time::Duration,
    ) -> Result<Vec<u8>> {
        self.0.dyn_host_run(host, command, stdin, limit).await
    }
    async fn write_file(
        &self,
        session: &SessionRef,
        name: &str,
        data: BoxReader,
    ) -> Result<String> {
        self.0.dyn_write_file(session, name, data).await
    }
    fn events(&self, host: &str, scope: SessionScope) -> Result<LogStream> {
        self.0.dyn_events(host, scope)
    }
    async fn screenshot(&self, session: &SessionRef) -> Result<Screen> {
        self.0.dyn_screenshot(session).await
    }
    async fn list(&self, host: &str, scope: SessionScope) -> Result<Vec<SessionInfo>> {
        self.0.dyn_list(host, scope).await
    }
    fn base_hosts(&self) -> Vec<String> {
        self.0.dyn_base_hosts()
    }
    async fn hosts(&self, known: &[String]) -> Result<Vec<RemoteHost>> {
        self.0.dyn_hosts(known).await
    }
    async fn self_host(&self) -> Result<Option<String>> {
        self.0.dyn_self_host().await
    }
    async fn run(&self, spec: &RunSpec) -> Result<SessionRef> {
        self.0.dyn_run(spec).await
    }
    async fn kill(&self, session: &SessionRef) -> Result<()> {
        self.0.dyn_kill(session).await
    }
    async fn send_keyed(&self, session: &SessionRef, key: &str, text: &str) -> Result<KeyedSend> {
        self.0.dyn_send_keyed(session, key, text).await
    }
    async fn set_title(&self, session: &SessionRef, title: Option<&str>) -> Result<()> {
        self.0.dyn_set_title(session, title).await
    }
    async fn host_label(&self, host: &str, change: LabelChange) -> Result<Option<String>> {
        self.0.dyn_host_label(host, change).await
    }
}

/// Runs the `babysit` CLI. The binary comes from `$PATH`, or from
/// `BABYSIT_APP_BABYSIT` when set.
///
/// Short calls (`status`, `list`, ...) are killed after [`CALL_TIMEOUT`]:
/// babysit 0.20.0 can intermittently wait forever on its own exited
/// `__tailnet-exec` helper. Clones share the set of live attach, log and
/// events processes, so [`CliTransport::kill_attached`] can stop them when
/// the app quits.
///
/// Every babysit process runs in its own process group, and is stopped
/// with that group (see [`stop_group`]): for a `ts://` host babysit starts
/// a helper (`babysit __tailnet-exec`) that outlives a babysit killed on
/// its own, holding the stream's pipes and its remote command open.
#[derive(Debug, Clone)]
pub struct CliTransport {
    program: String,
    attached: Registry,
    /// Hosts whose babysit rejected [`Transport::log_with`]'s flags.
    filterless: FilterlessHosts,
}

/// How long a host's rejected [`LogFlags`] are remembered (since its
/// last rejection) before the newest are tried again: its babysit may have
/// been upgraded meanwhile, and a host whose event stream says `hello`
/// again forgets them at once ([`Transport::reset_log_flags`]). (Short in
/// tests.)
pub const LOG_FLAGS_RETRY: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(10 * 60)
};

/// The [`LogFlags`] of the hosts of a transport (and its clones) whose
/// babysit rejected some of [`Transport::log_with`]'s flags, each with
/// when it last did (see [`LOG_FLAGS_RETRY`]).
#[derive(Debug, Clone, Default)]
pub(crate) struct FilterlessHosts(
    Arc<Mutex<std::collections::HashMap<String, (LogFlags, Instant)>>>,
);

impl FilterlessHosts {
    /// The flags `host` takes: the newest unless it rejected some within
    /// [`LOG_FLAGS_RETRY`].
    pub(crate) fn get(&self, host: &str) -> LogFlags {
        let Ok(mut h) = self.0.lock() else {
            return LogFlags::NEWEST;
        };
        match h.get(host) {
            Some((flags, at)) if at.elapsed() < LOG_FLAGS_RETRY => *flags,
            Some(_) => {
                h.remove(host);
                LogFlags::NEWEST
            }
            None => LogFlags::NEWEST,
        }
    }

    /// Remembers that `host` takes only `flags` (from now on, for
    /// [`LOG_FLAGS_RETRY`]).
    pub(crate) fn set(&self, host: &str, flags: LogFlags) {
        if let Ok(mut h) = self.0.lock() {
            let now = Instant::now();
            let e = h.entry(host.to_owned()).or_insert((flags, now));
            if e.1.elapsed() >= LOG_FLAGS_RETRY {
                e.0 = flags;
            }
            *e = (e.0.min(flags), now);
        }
    }

    /// Forgets what `host` rejected: the newest flags are tried again.
    pub(crate) fn reset(&self, host: &str) {
        if let Ok(mut h) = self.0.lock() {
            h.remove(host);
        }
    }
}

/// The live stream processes of a [`CliTransport`] and its clones.
type Registry = Arc<Mutex<Vec<Arc<Mutex<GroupLeader>>>>>;

/// Upper bound for one short babysit call.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// How much of a stream process's stderr is kept for its error.
const STDERR_TAIL: usize = 4096;

/// How long a stream process that closed its output may take to exit
/// before [`StreamGuard::finish`] takes its end as clean: babysit 0.20.0
/// can wait forever for its own exited helper (see [`CALL_TIMEOUT`]).
const EXIT_WAIT: Duration = Duration::from_secs(5);

/// How long the processes of a stopped stream get to exit after SIGTERM
/// before SIGKILL.
const STOP_GRACE: Duration = Duration::from_millis(500);

/// The end of a babysit process's stderr. It is read whenever the
/// process's stdout is ([`StdoutReader`]), so a process that writes much to
/// stderr cannot fill that pipe and stall its stream.
struct StderrTail {
    pipe: Option<async_process::ChildStderr>,
    tail: Vec<u8>,
}

impl StderrTail {
    /// Reads what stderr holds now, keeping its last [`STDERR_TAIL`] bytes,
    /// and registers `cx` to be woken when there is more.
    fn poll_drain(&mut self, cx: &mut Context<'_>) {
        let Some(pipe) = &mut self.pipe else {
            return;
        };
        let mut buf = [0u8; 1024];
        loop {
            match Pin::new(&mut *pipe).poll_read(cx, &mut buf) {
                Poll::Ready(Ok(0)) | Poll::Ready(Err(_)) => {
                    self.pipe = None;
                    return;
                }
                Poll::Ready(Ok(n)) => {
                    self.tail.extend_from_slice(&buf[..n]);
                    let excess = self.tail.len().saturating_sub(STDERR_TAIL);
                    self.tail.drain(..excess);
                }
                Poll::Pending => return,
            }
        }
    }

    /// What stderr holds now, without waiting for more.
    fn drain_now(&mut self) -> String {
        self.poll_drain(&mut Context::from_waker(futures::task::noop_waker_ref()));
        String::from_utf8_lossy(&self.tail).trim().to_owned()
    }
}

/// A stream process's stdout; drains its stderr alongside.
struct StdoutReader {
    stdout: async_process::ChildStdout,
    stderr: Arc<Mutex<StderrTail>>,
}

impl AsyncRead for StdoutReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        if let Ok(mut e) = self.stderr.lock() {
            e.poll_drain(cx);
        }
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

/// A babysit stream process: stopped with its process group when dropped
/// ([`stop_group`]), and then no longer in the transport's registry.
struct ProcessGuard {
    /// The subcommand, such as `log`.
    subcommand: &'static str,
    child: Arc<Mutex<GroupLeader>>,
    registry: Registry,
    stderr: Arc<Mutex<StderrTail>>,
    /// Held open until the guard drops: `babysit events` ends when its
    /// stdin closes.
    _stdin: Option<async_process::ChildStdin>,
}

impl StreamGuard for ProcessGuard {
    fn finish(&mut self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async move {
            let Some(status) = self.child.lock().ok().map(|mut c| c.child.status()) else {
                return Ok(());
            };
            let timeout = async_io::Timer::after(EXIT_WAIT);
            futures::pin_mut!(status);
            let status = match select(status, timeout).await {
                Either::Left((Ok(s), _)) => {
                    // Reaped just now: whether a helper is left in its
                    // group decides whether dropping the guard signals it.
                    if let Ok(mut c) = self.child.lock() {
                        c.reaped();
                    }
                    s
                }
                Either::Left((Err(e), _)) => {
                    return Err(e)
                        .with_context(|| format!("waiting for babysit {}", self.subcommand));
                }
                // It closed its output but does not exit: nothing tells
                // that the output was incomplete.
                Either::Right(_) => return Ok(()),
            };
            if status.success() {
                return Ok(());
            }
            let stderr = self
                .stderr
                .lock()
                .map(|mut e| e.drain_now())
                .unwrap_or_default();
            Err(ProcessFailed {
                command: format!("babysit {}", self.subcommand),
                code: status.code(),
                stderr,
            }
            .into())
        })
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        stop_group(&self.child);
        if let Ok(mut r) = self.registry.lock() {
            r.retain(|c| !Arc::ptr_eq(c, &self.child));
        }
    }
}

/// A babysit process, which leads a process group of its own (see
/// [`babysit_command`]), and what was found of that group when the process
/// was reaped (see [`Self::may_signal`]).
#[derive(Debug)]
struct GroupLeader {
    child: async_process::Child,
    /// Once the process was found reaped (its exit status read): whether
    /// its group still had members then, a helper that outlived it (such
    /// as `__tailnet-exec`).
    helper_at_reap: Option<bool>,
}

impl GroupLeader {
    fn new(child: async_process::Child) -> Self {
        Self {
            child,
            helper_at_reap: None,
        }
    }

    fn id(&self) -> u32 {
        self.child.id()
    }

    /// Whether the process still runs; one that exited is reaped (see
    /// [`Self::reaped`]).
    fn running(&mut self) -> bool {
        match self.child.try_status() {
            Ok(None) => true,
            _ => {
                self.reaped();
                false
            }
        }
    }

    /// The process was reaped: notes whether its group still has members
    /// (once; call it as soon as the process is reaped, as its group may
    /// end, and its id be reused, at any time after).
    fn reaped(&mut self) {
        if self.helper_at_reap.is_none() {
            self.helper_at_reap = Some(group_exists(self.id()));
        }
    }

    /// Whether its group may be signalled without reaching another
    /// program's. Until the process is reaped, its pid, the group's id,
    /// stays taken. Once it is, the id is free for reuse as soon as the
    /// group has no members left: the group is signalled only when a
    /// helper was left in it at the reap (while one is, the id stays
    /// taken), never when none was.
    fn may_signal(&mut self) -> bool {
        self.running() || self.helper_at_reap == Some(true)
    }

    /// Sends `signal` to its group when [`Self::may_signal`]; false when
    /// it did not or the group is gone.
    #[cfg(unix)]
    fn signal(&mut self, signal: libc::c_int) -> bool {
        self.may_signal() && signal_group(self.id(), signal)
    }
}

/// Sends `signal` to the process group led by the babysit process `pid`
/// (each leads its own, see [`CliTransport::base_command`]); false when
/// the group is gone. See [`GroupLeader::signal`] for when that is safe.
#[cfg(unix)]
fn signal_group(pid: u32, signal: libc::c_int) -> bool {
    let Ok(pgid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // Never 0: killpg would signal the app's own group.
    if pgid <= 0 {
        return false;
    }
    // SAFETY: killpg only sends a signal to the group.
    unsafe { libc::killpg(pgid, signal) == 0 }
}

/// Whether the process group `pid` has members (signal 0 checks without
/// sending anything; a group of another user's processes exists too).
fn group_exists(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pgid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if pgid <= 0 {
            return false;
        }
        // SAFETY: signal 0 sends nothing; killpg only checks the group.
        let sent = unsafe { libc::killpg(pgid, 0) } == 0;
        sent || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Stops the babysit process `leader` and the processes it started, such
/// as its `__tailnet-exec` helper: SIGTERM to its process group now, so
/// babysit can clean up, and SIGKILL to whatever of the group is left after
/// [`STOP_GRACE`] (from a short-lived thread, as this runs in `drop`).
/// Neither goes to a group [`GroupLeader::may_signal`] rules out (babysit
/// was reaped and left no helper). Elsewhere than on Unix only babysit
/// itself is killed.
fn stop_group(leader: &Arc<Mutex<GroupLeader>>) {
    #[cfg(unix)]
    if leader.lock().is_ok_and(|mut l| l.signal(libc::SIGTERM)) {
        let leader = leader.clone();
        std::thread::spawn(move || {
            std::thread::sleep(STOP_GRACE);
            if let Ok(mut l) = leader.lock() {
                l.signal(libc::SIGKILL);
            }
        });
    }
    #[cfg(not(unix))]
    if let Ok(mut l) = leader.lock() {
        let _ = l.child.kill();
    }
}

impl Default for CliTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl CliTransport {
    pub const ENV_OVERRIDE: &'static str = "BABYSIT_APP_BABYSIT";

    pub fn new() -> Self {
        Self {
            program: std::env::var(Self::ENV_OVERRIDE).unwrap_or_else(|_| "babysit".to_owned()),
            attached: Arc::default(),
            filterless: FilterlessHosts::default(),
        }
    }

    pub fn with_program(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            attached: Arc::default(),
            filterless: FilterlessHosts::default(),
        }
    }

    /// Stops every attach, log and events process started through this
    /// transport (or a clone), with their process groups: SIGTERM, then
    /// SIGKILL to what is left after at most [`STOP_GRACE`] (neither to a
    /// group [`GroupLeader::may_signal`] rules out). Blocks for that long at
    /// most (it runs when the app quits). Sessions keep running.
    pub fn kill_attached(&self) {
        let children = self.attached.lock().map(|r| r.clone()).unwrap_or_default();
        #[cfg(unix)]
        {
            for c in &children {
                if let Ok(mut c) = c.lock() {
                    c.signal(libc::SIGTERM);
                }
            }
            let deadline = Instant::now() + STOP_GRACE;
            let running = |c: &Arc<Mutex<GroupLeader>>| c.lock().is_ok_and(|mut c| c.running());
            while Instant::now() < deadline && children.iter().any(running) {
                std::thread::sleep(Duration::from_millis(20));
            }
            for c in &children {
                if let Ok(mut c) = c.lock() {
                    c.signal(libc::SIGKILL);
                }
            }
        }
        #[cfg(not(unix))]
        for c in &children {
            if let Ok(mut c) = c.lock() {
                let _ = c.child.kill();
            }
        }
    }

    /// The process ids of the live attach, log and events processes (for
    /// diagnostics and tests).
    pub fn stream_pids(&self) -> Vec<u32> {
        self.attached
            .lock()
            .map(|r| {
                r.iter()
                    .filter_map(|c| c.lock().ok().map(|c| c.id()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `babysit` as the leader of its own process group, so it can be
    /// stopped with the processes it starts ([`stop_group`]), without the
    /// babysit session variables the app may have inherited
    /// ([`babysit_command`]).
    fn base_command(&self) -> async_process::Command {
        async_process::Command::from(babysit_command(&self.program))
    }

    fn command(&self, host: &str) -> async_process::Command {
        let mut c = self.base_command();
        c.arg("--host").arg(host);
        c
    }

    /// Starts a streaming babysit command: stdout is piped (and read with
    /// its stderr drained alongside), stdin is as `cmd` set it. Returns the
    /// reader, the stdin pipe if any, and the guard that stops the process.
    fn spawn_stream(
        &self,
        cmd: &mut async_process::Command,
        subcommand: &'static str,
    ) -> Result<(BoxReader, Option<async_process::ChildStdin>, ProcessGuard)> {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child =
            spawn_clean(cmd).with_context(|| format!("spawning {} {subcommand}", self.program))?;
        let stdout = child.stdout.take().expect("piped stdout");
        let stdin = child.stdin.take();
        let stderr = Arc::new(Mutex::new(StderrTail {
            pipe: child.stderr.take(),
            tail: Vec::new(),
        }));
        let child = Arc::new(Mutex::new(GroupLeader::new(child)));
        if let Ok(mut r) = self.attached.lock() {
            r.push(child.clone());
        }
        let reader = Box::pin(StdoutReader {
            stdout,
            stderr: stderr.clone(),
        });
        let guard = ProcessGuard {
            subcommand,
            child,
            registry: self.attached.clone(),
            stderr,
            _stdin: None,
        };
        Ok((reader, stdin, guard))
    }

    /// Runs the short call `babysit <subcommand> ...` and returns its
    /// stdout, failing with its stderr when it exits with a failure (see
    /// [`Self::output_status`]).
    async fn output(&self, cmd: async_process::Command, subcommand: &str) -> Result<Vec<u8>> {
        let out = self.output_status(cmd, subcommand).await?;
        if !out.status.success() {
            return Err(ProcessFailed {
                command: format!("babysit {subcommand}"),
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            }
            .into());
        }
        Ok(out.stdout)
    }

    /// Runs the short call `babysit <subcommand> ...` to its end, stopped
    /// with its process group after [`CALL_TIMEOUT`], and returns how it
    /// exited and what it printed. Errors name the subcommand.
    async fn output_status(
        &self,
        mut cmd: async_process::Command,
        subcommand: &str,
    ) -> Result<std::process::Output> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = spawn_clean(&mut cmd)
            .with_context(|| format!("spawning {} {subcommand}", self.program))?;
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let status = child.status();
        // Kept until its group is stopped (see `stop_group`).
        let leader = Arc::new(Mutex::new(GroupLeader::new(child)));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let finished = {
            let run = async {
                let (status, read_out, read_err) = futures::join!(
                    status,
                    stdout.read_to_end(&mut out),
                    stderr.read_to_end(&mut err)
                );
                read_out?;
                read_err?;
                status
            };
            let timeout = async_io::Timer::after(CALL_TIMEOUT);
            futures::pin_mut!(run);
            match select(run, timeout).await {
                Either::Left((status, _)) => Some(status),
                Either::Right(_) => None,
            }
        };
        let Some(status) = finished else {
            stop_group(&leader);
            bail!(
                "babysit {subcommand} timed out after {}s",
                CALL_TIMEOUT.as_secs()
            )
        };
        let status = status.with_context(|| format!("running {} {subcommand}", self.program))?;
        Ok(std::process::Output {
            status,
            stdout: out,
            stderr: err,
        })
    }
}

/// The variables babysit reads to tie what it starts to the session it
/// runs in: `BABYSIT_SESSION_ID` (the new session's `parent`) and
/// `BABYSIT_NAMESPACE` (its namespace).
const INHERITED_SESSION_ENV: [&str; 2] = ["BABYSIT_SESSION_ID", "BABYSIT_NAMESPACE"];

/// `program` (babysit) as the leader of its own process group, without
/// [`INHERITED_SESSION_ENV`]: the app is not a babysit session, but it may
/// have been started from one (and inherited its variables). Without them
/// the sessions it starts have no `parent`, so they are top-level agents
/// the app controls (see [`crate::agent::detect`]), and no namespace.
fn babysit_command(program: &str) -> std::process::Command {
    let mut c = std::process::Command::new(program);
    for var in INHERITED_SESSION_ENV {
        c.env_remove(var);
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut c, 0);
    c
}

/// Spawns `cmd` with an empty signal mask.
///
/// std's `posix_spawn` path keeps the calling thread's signal mask, and
/// GPUI's background executor threads (GCD workers on macOS) block most
/// signals. A babysit child inheriting that mask can wait forever for its
/// own `__tailnet-exec` helper and ignores SIGTERM, so the mask is cleared
/// for the duration of the spawn.
fn spawn_clean(cmd: &mut async_process::Command) -> std::io::Result<async_process::Child> {
    #[cfg(unix)]
    {
        // SAFETY: sigset_t is plain data initialized by sigemptyset;
        // pthread_sigmask only changes this thread's mask, restored below.
        unsafe {
            let mut empty: libc::sigset_t = std::mem::zeroed();
            let mut old: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut empty);
            libc::pthread_sigmask(libc::SIG_SETMASK, &empty, &mut old);
            let result = cmd.spawn();
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
            result
        }
    }
    #[cfg(not(unix))]
    {
        cmd.spawn()
    }
}

/// Stops the process group of the babysit process it holds when dropped
/// ([`stop_group`]), unless emptied first.
struct GroupGuard(Option<Arc<Mutex<GroupLeader>>>);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(leader) = &self.0 {
            stop_group(leader);
        }
    }
}

/// The path `babysit put` printed: one line.
pub(crate) fn parse_put(stdout: &[u8]) -> Result<String> {
    let text =
        std::str::from_utf8(stdout).context("babysit put printed a path that is not UTF-8")?;
    let path = text.strip_suffix('\n').unwrap_or(text);
    if path.is_empty() || path.contains('\n') {
        bail!("babysit put printed no path: {text:?}");
    }
    Ok(path.to_owned())
}

/// Parses `babysit status --json`.
pub fn parse_status(json: &[u8]) -> Result<SessionStatus> {
    let v: Value = serde_json::from_slice(json).context("status JSON")?;
    let s = v.get("status").unwrap_or(&v);
    let output_bytes = s
        .get("output_bytes")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("status without output_bytes: {v}"))?;
    let state = match s.get("state").and_then(Value::as_str) {
        Some(st) if is_live_state(st) => SessionState::Running,
        Some(other) => SessionState::Stopped(other.to_owned()),
        None => SessionState::Stopped("unknown".to_owned()),
    };
    Ok(SessionStatus {
        state,
        output_bytes,
        exit_code: s.get("exit_code").and_then(Value::as_i64),
    })
}

impl Transport for CliTransport {
    async fn status(&self, session: &SessionRef) -> Result<SessionStatus> {
        let mut c = self.command(&session.host);
        c.args(args::status(session));
        parse_status(&self.output(c, "status").await?)
    }

    fn attach(&self, session: &SessionRef, since: u64) -> Result<Attachment> {
        let mut c = self.command(&session.host);
        c.args(args::attach(session, since)).stdin(Stdio::piped());
        let (reader, stdin, guard) = self.spawn_stream(&mut c, "attach")?;
        Ok(Attachment {
            reader,
            writer: Box::pin(stdin.expect("piped stdin")),
            guard: Box::new(guard),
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
        let mut c = self.command(&session.host);
        c.args(args::log_with(session, since, follow, filter))
            // No stdin pipe at all: this connection cannot write to the
            // session.
            .stdin(Stdio::null());
        let (reader, _, guard) = self.spawn_stream(&mut c, "log")?;
        Ok(LogStream {
            reader,
            guard: Box::new(guard),
        })
    }

    fn log_flags(&self, host: &str) -> LogFlags {
        self.filterless.get(host)
    }

    fn set_log_flags(&self, host: &str, flags: LogFlags) {
        self.filterless.set(host, flags);
    }

    fn reset_log_flags(&self, host: &str) {
        self.filterless.reset(host);
    }

    fn read_file(&self, session: &SessionRef, path: &str) -> Result<LogStream> {
        let mut c = self.command(&session.host);
        c.args(args::cat(session, path)).stdin(Stdio::null());
        let (reader, _, guard) = self.spawn_stream(&mut c, "cat")?;
        Ok(LogStream {
            reader,
            guard: Box::new(guard),
        })
    }

    async fn file_size(&self, session: &SessionRef, path: &str) -> Result<u64> {
        let mut c = self.command(&session.host);
        c.args(args::cat_size(session, path));
        parse_size(&self.output(c, "cat --size").await?)
    }

    async fn host_file(&self, host: &str, path: &str) -> Result<Vec<u8>> {
        let mut c = self.command(host);
        c.args(args::host_cat(path));
        self.output(c, "cat").await
    }

    async fn host_digest(&self, host: &str, path: &str) -> Result<(String, u64)> {
        let mut c = self.command(host);
        c.args(args::host_digest(path));
        parse_digest(&self.output(c, "digest").await?)
    }

    async fn write_file(
        &self,
        session: &SessionRef,
        name: &str,
        mut data: BoxReader,
    ) -> Result<String> {
        let mut c = self.command(&session.host);
        c.args(args::put(session, name))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child =
            spawn_clean(&mut c).with_context(|| format!("spawning {} put", self.program))?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let status = child.status();
        let leader = Arc::new(Mutex::new(GroupLeader::new(child)));
        // babysit takes the end of its stdin for the end of the file: if
        // this upload is dropped or cannot read `data`, babysit is stopped
        // with its group before its stdin closes.
        let mut group = GroupGuard(Some(leader.clone()));
        let feed = async move {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = match data.read(&mut buf).await {
                    Ok(n) => n,
                    Err(e) => {
                        stop_group(&leader);
                        return Err(anyhow!(e).context("reading the file"));
                    }
                };
                if n == 0 {
                    break;
                }
                // babysit exited early (it rejected the command line, say):
                // its exit status says why.
                if stdin.write_all(&buf[..n]).await.is_err() {
                    return Ok(());
                }
            }
            let _ = stdin.flush().await;
            drop(stdin);
            anyhow::Ok(())
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (fed, _, _) = futures::join!(
            feed,
            stdout.read_to_end(&mut out),
            stderr.read_to_end(&mut err)
        );
        fed?;
        let timeout = async_io::Timer::after(EXIT_WAIT);
        futures::pin_mut!(status);
        let status = match select(status, timeout).await {
            Either::Left((s, _)) => s.context("waiting for babysit put")?,
            // It closed its output but does not exit: its output says
            // whether it wrote the file.
            Either::Right(_) => return parse_put(&out),
        };
        group.0 = None;
        if !status.success() {
            let tail = err.len().saturating_sub(STDERR_TAIL);
            return Err(ProcessFailed {
                command: "babysit put".to_owned(),
                code: status.code(),
                stderr: String::from_utf8_lossy(&err[tail..]).trim().to_owned(),
            }
            .into());
        }
        parse_put(&out)
    }

    fn events(&self, host: &str, scope: SessionScope) -> Result<LogStream> {
        let mut c = self.command(host);
        // `babysit events` ends when its stdin closes: keep a pipe open
        // (nothing is ever written to it).
        c.args(args::events(scope)).stdin(Stdio::piped());
        let (reader, stdin, mut guard) = self.spawn_stream(&mut c, "events")?;
        guard._stdin = stdin;
        Ok(LogStream {
            reader,
            guard: Box::new(guard),
        })
    }

    async fn screenshot(&self, session: &SessionRef) -> Result<Screen> {
        let mut c = self.command(&session.host);
        c.args(args::screenshot(session));
        parse_screenshot(&self.output(c, "screenshot").await?)
    }

    async fn list(&self, host: &str, scope: SessionScope) -> Result<Vec<SessionInfo>> {
        let mut c = self.command(host);
        c.args(args::list(scope));
        parse_host_list(&self.output(c, "list").await?, host)
    }

    /// `babysit hosts` of this machine, which lists them on its own.
    async fn hosts(&self, _known: &[String]) -> Result<Vec<RemoteHost>> {
        let mut c = self.base_command();
        c.args(args::hosts());
        parse_hosts(&self.output(c, "hosts").await?)
    }

    async fn self_host(&self) -> Result<Option<String>> {
        let mut c = self.base_command();
        c.args(args::tailnet_status());
        parse_tailnet_self(&self.output(c, "tailnet status").await?)
    }

    async fn run(&self, spec: &RunSpec) -> Result<SessionRef> {
        let mut c = self.command(&spec.host);
        let cwd = run_cwd(&spec.host, std::env::var("HOME").ok());
        c.args(args::run(spec, cwd.as_deref()));
        let v: Value = serde_json::from_slice(&self.output(c, "run").await?)?;
        let id = v
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("run without id: {v}"))?;
        Ok(SessionRef::new(spec.host.clone(), id))
    }

    async fn kill(&self, session: &SessionRef) -> Result<()> {
        let mut c = self.command(&session.host);
        c.args(args::kill(session));
        self.output(c, "kill").await.map(|_| ())
    }

    async fn send_keyed(&self, session: &SessionRef, key: &str, text: &str) -> Result<KeyedSend> {
        let mut c = self.command(&session.host);
        c.args(args::send_keyed(session, key, text));
        // Every failure babysit decides exits 1 with its outcome on stdout.
        let out = self.output_status(c, "send").await?;
        parse_keyed_send(
            "babysit send",
            out.status.code(),
            &out.stdout,
            &String::from_utf8_lossy(&out.stderr),
        )
    }

    async fn set_title(&self, session: &SessionRef, title: Option<&str>) -> Result<()> {
        let mut c = self.command(&session.host);
        c.args(args::title(session, title));
        self.output(c, "title").await.map(|_| ())
    }

    async fn host_label(&self, host: &str, change: LabelChange) -> Result<Option<String>> {
        let mut c = self.command(host);
        c.args(args::host_label(&change));
        parse_host_label(&self.output(c, "host-label").await?)
    }
}

/// Parses what `babysit cat --size` prints: a number of bytes.
fn parse_digest(json: &[u8]) -> Result<(String, u64)> {
    let v: Value = serde_json::from_slice(json).context("digest JSON")?;
    match (v["sha256"].as_str(), v["size"].as_u64()) {
        (Some(sha), Some(size)) => Ok((sha.to_owned(), size)),
        _ => bail!("babysit digest printed {v}"),
    }
}

fn parse_size(out: &[u8]) -> Result<u64> {
    let s = String::from_utf8_lossy(out);
    s.trim()
        .parse()
        .with_context(|| format!("babysit cat --size printed {s:?}"))
}

/// The `--cwd` of `babysit run` on `host`: the home folder `home` on
/// `local`. Without `--cwd`, babysit starts a local command in the
/// caller's working directory, which is `/` for an app opened from the
/// Finder; other hosts already start in the login home (SSH, and
/// `babysit serve` since babysit 0.29.1).
fn run_cwd(host: &str, home: Option<String>) -> Option<String> {
    match host {
        "local" => home.filter(|h| !h.is_empty()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_size_is_asked_for_and_read() {
        let s = SessionRef::new("ts://h", "s1");
        assert_eq!(
            args::cat_size(&s, "-a b.txt"),
            ["cat", "--size", "-s", "s1", "--", "-a b.txt"]
        );
        assert_eq!(parse_size(b"48000000\n").unwrap(), 48_000_000);
        assert!(parse_size(b"").is_err());
    }

    #[test]
    fn a_host_file_is_asked_for_without_a_session() {
        assert_eq!(args::host_cat("~/a b"), ["cat", "--", "~/a b"]);
        assert_eq!(args::host_digest("~/a"), ["digest", "--json", "--", "~/a"]);
        let printed = br#"{"path": "/h/a", "size": 3, "sha256": "ab"}"#;
        assert_eq!(parse_digest(printed).unwrap(), ("ab".to_owned(), 3));
        assert!(parse_digest(b"{}").is_err());
    }

    #[test]
    fn run_cwd_defaults_to_home_only_on_local() {
        let home = || Some("/Users/me".into());
        assert_eq!(run_cwd("local", home()), Some("/Users/me".into()));
        assert_eq!(run_cwd("local", None), None);
        assert_eq!(run_cwd("local", Some("".into())), None);
        assert_eq!(run_cwd("ts://h", home()), None);
        assert_eq!(run_cwd("user@h", home()), None);
    }

    /// `run` names the session's id when the spec does; `send --key` ends
    /// its options before the text.
    #[test]
    fn run_ids_and_keyed_sends_have_their_flags() {
        let mut spec = RunSpec {
            host: "ts://h".into(),
            id: Some("0a1b2c3d".into()),
            command: vec!["pi".into()],
        };
        let run = args::run(&spec, None);
        assert_eq!(
            run,
            [
                "run", "-d", "--no-tty", "--json", "--id", "0a1b2c3d", "--", "pi"
            ]
        );
        spec.id = None;
        assert!(!args::run(&spec, None).contains(&"--id".to_owned()));
        assert_eq!(
            args::send_keyed(&SessionRef::new("h", "s"), "k", "-x"),
            ["send", "-s", "s", "--key", "k", "--json", "--", "-x"]
        );
    }

    /// Every outcome babysit prints for `send --key --json`; no JSON is an
    /// error (a usage error stays one).
    #[test]
    fn parses_keyed_send_outcomes() {
        let parse = |code, out: &str, err: &str| {
            parse_keyed_send("babysit send", code, out.as_bytes(), err)
        };
        assert_eq!(
            parse(
                Some(0),
                r#"{"sent": 5, "offset": 12, "duplicate": false}"#,
                ""
            )
            .unwrap(),
            KeyedSend::Sent {
                offset: 12,
                duplicate: false
            }
        );
        assert_eq!(
            parse(
                Some(1),
                r#"{"error": "t", "written": "maybe", "duplicate": true}"#,
                ""
            )
            .unwrap(),
            KeyedSend::Maybe { error: "t".into() }
        );
        assert_eq!(
            parse(Some(1), r#"{"error": "closed", "written": "none"}"#, "").unwrap(),
            KeyedSend::Unwritten {
                error: "closed".into()
            }
        );
        assert_eq!(
            parse(
                Some(1),
                r#"{"error": "old", "written": "none", "unsupported": "key"}"#,
                ""
            )
            .unwrap(),
            KeyedSend::Unsupported {
                error: "old".into()
            }
        );
        let usage = parse(
            Some(2),
            "",
            "error: unexpected argument '--key'\n\nUsage: babysit",
        );
        assert!(is_usage_error(&usage.unwrap_err()));
        let lost = parse(Some(1), "", "babysit: connection to the worker lost").unwrap_err();
        assert!(!is_usage_error(&lost));
        assert!(parse(Some(255), "", "").is_err());
        assert!(parse(Some(0), "", "").is_err());
    }

    /// A log filter adds `--until` and one `--skip-json` per rule after
    /// the plain arguments, and nothing when empty.
    #[test]
    fn log_filters_add_their_flags() {
        let s = SessionRef::new("h", "id");
        assert_eq!(
            args::log_with(&s, 5, false, &LogFilter::default()),
            args::log(&s, 5, false)
        );
        assert_eq!(
            args::log(&s, 5, false),
            ["log", "-s", "id", "--raw", "--since", "5"]
        );
        let filter = LogFilter {
            until: Some(9),
            skip: &["type=a", "type=b,command=c"],
            skip_partial: false,
            last_kept: None,
        };
        assert!(!filter.is_empty());
        assert_eq!(
            args::log_with(&s, 5, true, &filter),
            [
                "log",
                "-s",
                "id",
                "--raw",
                "--follow",
                "--since",
                "5",
                "--until",
                "9",
                "--skip-json",
                "type=a",
                "--skip-json",
                "type=b,command=c"
            ]
        );
        let skip_only = LogFilter {
            until: None,
            skip: &["type=a"],
            skip_partial: false,
            last_kept: None,
        };
        assert_eq!(
            args::log_with(&s, 0, false, &skip_only)[4..],
            ["--since", "0", "--skip-json", "type=a"]
        );
        let partial = LogFilter {
            skip_partial: true,
            ..skip_only
        };
        assert_eq!(
            args::log_with(&s, 4, false, &partial)[4..],
            ["--since", "4", "--skip-json", "type=a", "--skip-partial"]
        );
        let last = LogFilter {
            until: Some(9),
            last_kept: Some(3),
            ..partial
        };
        assert_eq!(
            args::log_with(&s, 4, false, &last)[4..],
            [
                "--since",
                "4",
                "--until",
                "9",
                "--skip-json",
                "type=a",
                "--skip-partial",
                "--last-kept",
                "3"
            ]
        );
        // What a host is given at each level.
        assert_eq!(last.within(LogFlags::LastKept), last);
        assert_eq!(
            last.within(LogFlags::SkipPartial),
            LogFilter {
                until: Some(9),
                ..partial
            }
        );
        assert_eq!(partial.within(LogFlags::SkipPartial), partial);
        assert_eq!(partial.within(LogFlags::Filters), skip_only);
        assert!(partial.within(LogFlags::Plain).is_empty());
        assert_eq!(LogFlags::below(&last), LogFlags::SkipPartial);
        assert_eq!(LogFlags::below(&partial), LogFlags::Filters);
        assert_eq!(LogFlags::below(&skip_only), LogFlags::Plain);
    }

    #[test]
    fn parses_status_json() {
        let s = parse_status(
            br#"{"session":"a","status":{"child_pid":1,"exit_code":null,"output_bytes":538,"screen_seq":3,"state":"running"}}"#,
        )
        .unwrap();
        assert_eq!(s.output_bytes, 538);
        assert!(s.is_running());
        let s = parse_status(
            br#"{"session":"a","status":{"exit_code":129,"output_bytes":7,"state":"killed"}}"#,
        )
        .unwrap();
        assert_eq!(s.state, SessionState::Stopped("killed".into()));
        assert_eq!(s.exit_code, Some(129));
    }

    /// Recorded `babysit list --all-hosts --json --namespace pi-rpc` (0.20.0).
    const LIST_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/babysit-list-all-hosts.json");
    /// Recorded `babysit hosts --json` (0.20.0).
    const HOSTS_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/babysit-hosts.json");

    #[test]
    fn parses_recorded_list_across_hosts() {
        let rows = parse_list(LIST_FIXTURE).unwrap();
        let raw: Vec<Value> = serde_json::from_slice(LIST_FIXTURE).unwrap();
        assert_eq!(rows.len(), raw.len());
        let hosts: std::collections::BTreeSet<&str> =
            rows.iter().map(|r| r.host.as_str()).collect();
        assert!(hosts.len() >= 2, "fixture should span hosts: {hosts:?}");
        assert!(hosts.contains("local"), "{hosts:?}");
        assert!(rows.iter().any(|r| r.is_running()));
        assert!(rows.iter().any(|r| !r.is_running()));
        for (row, raw) in rows.iter().zip(&raw) {
            assert_eq!(row.id, raw["id"].as_str().unwrap());
            assert_eq!(row.parent, None);
            assert_eq!(row.cmd, ["pi", "--mode", "rpc"]);
            assert!(row.started_at.is_some());
            assert_eq!(&row.raw, raw);
        }
        let stopped = rows.iter().find(|r| r.state == "killed").unwrap();
        assert_eq!(stopped.alive, Some(false));
        assert!(stopped.exit_code.is_some());
    }

    /// `activity` from list and events rows alike: `busy` or `idle`;
    /// absent (older babysit), `null` (never set, cleared, or not running)
    /// and an unknown value are none. A change event replaces it.
    #[test]
    fn activity_from_list_and_events_rows() {
        use serde_json::json;
        let activity = |v: Value| SessionInfo::from_value(v).unwrap().activity;
        assert_eq!(
            activity(json!({"id": "x", "activity": "busy"})),
            Some(Activity::Busy)
        );
        assert_eq!(
            activity(json!({"id": "x", "activity": "idle"})),
            Some(Activity::Idle)
        );
        assert_eq!(activity(json!({"id": "x"})), None);
        assert_eq!(activity(json!({"id": "x", "activity": null})), None);
        assert_eq!(activity(json!({"id": "x", "activity": "later"})), None);
        assert_eq!(activity(json!({"id": "x", "activity": true})), None);
        let rows = parse_host_list(
            br#"[{"id": "a", "activity": "busy"}, {"id": "b"}]"#,
            "ts://h",
        )
        .unwrap();
        assert_eq!(rows[0].activity, Some(Activity::Busy));
        assert_eq!(rows[1].activity, None);
        // `babysit events`: a snapshot, then changes of `a`'s activity.
        use crate::watch::{HostEvent, HostSessions, parse_event};
        let mut sessions = HostSessions::default();
        let snapshot =
            br#"{"type": "snapshot", "sessions": [{"id": "a", "state": "running", "activity": "idle"}]}"#;
        let event = parse_event("ts://h", snapshot).expect("a snapshot");
        let HostEvent::Snapshot { rows, .. } = &event else {
            panic!("a snapshot");
        };
        assert_eq!(rows[0].activity, Some(Activity::Idle));
        assert!(sessions.apply("ts://h", event));
        let a = |s: &HostSessions| s.rows().iter().find(|r| r.id == "a").unwrap().activity;
        for (line, want) in [
            (
                &br#"{"type": "changed", "session": {"id": "a", "state": "running", "activity": "busy"}}"#[..],
                Some(Activity::Busy),
            ),
            (
                br#"{"type": "changed", "session": {"id": "a", "state": "running", "activity": "idle"}}"#,
                Some(Activity::Idle),
            ),
            (
                br#"{"type": "changed", "session": {"id": "a", "state": "running", "activity": null}}"#,
                None,
            ),
            (
                br#"{"type": "changed", "session": {"id": "a", "state": "running", "activity": "busy"}}"#,
                Some(Activity::Busy),
            ),
            (
                br#"{"type": "changed", "session": {"id": "a", "state": "running"}}"#,
                None,
            ),
        ] {
            let event = parse_event("ts://h", line).expect("a change");
            assert!(sessions.apply("ts://h", event), "a change applies");
            assert_eq!(a(&sessions), want);
        }
    }

    /// `parent` from list and events rows alike (one row format): an id,
    /// or none for `null`, an empty string or no `parent` (older babysit).
    #[test]
    fn rows_carry_their_parent() {
        let parent = |v: Value| SessionInfo::from_value(v).unwrap().parent;
        use serde_json::json;
        assert_eq!(
            parent(json!({"id": "x", "parent": "p1"})).as_deref(),
            Some("p1")
        );
        assert_eq!(parent(json!({"id": "x", "parent": null})), None);
        assert_eq!(parent(json!({"id": "x", "parent": ""})), None);
        assert_eq!(parent(json!({"id": "x", "namespace": "pi-rpc"})), None);
        let rows =
            parse_host_list(br#"[{"id": "a", "parent": "b"}, {"id": "b"}]"#, "ts://h").unwrap();
        assert_eq!(rows[0].parent.as_deref(), Some("b"));
        assert_eq!(rows[1].parent, None);
        // `babysit events` rows, of a snapshot and of a change.
        use crate::watch::{HostEvent, parse_event};
        let snapshot = br#"{"type": "snapshot", "sessions": [{"id": "a", "parent": "b"}]}"#;
        let Some(HostEvent::Snapshot { rows, .. }) = parse_event("ts://h", snapshot) else {
            panic!("a snapshot");
        };
        assert_eq!(rows[0].parent.as_deref(), Some("b"));
        let changed = br#"{"type": "changed", "session": {"id": "c", "parent": null}}"#;
        let Some(HostEvent::Changed(row)) = parse_event("ts://h", changed) else {
            panic!("a change");
        };
        assert_eq!(row.parent, None);
    }

    /// The babysit the app runs never inherits the session variables of a
    /// babysit session the app was started from: what it starts has no
    /// `parent` (and no namespace).
    #[test]
    fn babysit_runs_without_inherited_session_variables() {
        let c = babysit_command("babysit");
        let removed: Vec<_> = c
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert_eq!(removed, ["BABYSIT_NAMESPACE", "BABYSIT_SESSION_ID"]);
        assert!(c.get_envs().all(|(_, v)| v.is_none()), "nothing else set");
    }

    #[test]
    fn sessions_with_a_dead_owner_are_dead() {
        let row = |state: &str, alive: Value| {
            SessionInfo::from_value(serde_json::json!({"id": "x", "state": state, "alive": alive}))
                .unwrap()
        };
        for st in ["running", "starting"] {
            let r = row(st, Value::Bool(false));
            assert_eq!(r.state, "dead");
            assert!(!r.is_running());
        }
        assert_eq!(row("running", Value::Bool(true)).state, "running");
        assert_eq!(row("running", Value::Null).state, "running");
        assert_eq!(row("exited", Value::Bool(false)).state, "exited");
        // babysit's own `status` wins.
        let r = SessionInfo::from_value(
            serde_json::json!({"id": "x", "state": "running", "status": "dead"}),
        )
        .unwrap();
        assert_eq!(r.state, "dead");
    }

    /// A session being started is live, not ended: a deck session opened
    /// then is controlled.
    #[test]
    fn starting_sessions_are_running() {
        let r =
            SessionInfo::from_value(serde_json::json!({"id": "x", "status": "starting"})).unwrap();
        assert!(r.is_running());
        assert_eq!(r.ended_status(), None);
        let r = SessionInfo::from_value(
            serde_json::json!({"id": "x", "state": "starting", "alive": true}),
        )
        .unwrap();
        assert!(r.is_running());
        let s = parse_status(br#"{"status":{"output_bytes":0,"state":"starting"}}"#).unwrap();
        assert!(s.is_running());
    }

    #[test]
    fn host_lists_name_their_host_and_rows_tell_liveness() {
        let rows = parse_host_list(
            br#"[{"id":"a","state":"running","status":"dead","exit_code":null},
                 {"id":"b","state":"running","status":"running"}]"#,
            "ts://h",
        )
        .unwrap();
        assert!(
            rows.iter()
                .all(|r| r.host == "ts://h" && r.raw["host"] == "ts://h")
        );
        // `babysit status` would say running for `a`; its row says dead.
        assert_eq!(
            rows[0].ended_status(),
            Some(SessionStatus {
                state: SessionState::Stopped("dead".into()),
                output_bytes: 0,
                exit_code: None,
            })
        );
        assert_eq!(rows[1].ended_status(), None);
    }

    #[test]
    fn list_rows_without_host_are_local() {
        let rows = parse_list(br#"[{"id":"a","state":"running"},{"host":"ts://h"}]"#).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session_ref(), SessionRef::new("local", "a"));
        assert!(rows[0].is_running());
        assert!(parse_list(b"{}").is_err());
    }

    #[test]
    fn parses_recorded_hosts() {
        let hosts = parse_hosts(HOSTS_FIXTURE).unwrap();
        assert!(!hosts.is_empty());
        assert!(
            hosts.iter().all(|h| h.host.starts_with("ts://")),
            "{hosts:?}"
        );
        assert_eq!(
            parse_hosts(br#"["ts://a", {"name": "b"}]"#).unwrap(),
            [RemoteHost::new("ts://a"), RemoteHost::new("ts://b")]
        );
        // `online` as babysit 0.24 reports it; `null`, missing or not a
        // boolean: not known.
        let rows = br#"[
            {"host": "ts://up", "online": true},
            {"host": "ts://gone", "name": "gone", "online": false},
            {"name": "null", "online": null},
            {"name": "odd", "online": "yes"}
        ]"#;
        let online: Vec<(String, Option<bool>)> = parse_hosts(rows)
            .unwrap()
            .into_iter()
            .map(|h| (h.host, h.online))
            .collect();
        assert_eq!(
            online,
            [
                ("ts://up".to_owned(), Some(true)),
                ("ts://gone".to_owned(), Some(false)),
                ("ts://null".to_owned(), None),
                ("ts://odd".to_owned(), None),
            ]
        );
    }

    #[test]
    fn parses_the_tailnet_self_host() {
        // As babysit 0.24.6 prints it.
        assert_eq!(
            parse_tailnet_self(
                br#"{"node":"babysit-yusukes-m5-macbook-pro","version":"0.24.6","auth":"authorized","ipv4":"100.112.2.21","listening":true}"#
            )
            .unwrap()
            .as_deref(),
            Some("ts://yusukes-m5-macbook-pro")
        );
        // A `host` field is taken as it is.
        assert_eq!(
            parse_tailnet_self(br#"{"node":"babysit-a","host":"ts://b"}"#)
                .unwrap()
                .as_deref(),
            Some("ts://b")
        );
        // No babysit node name: no tailnet host.
        for json in [
            &br#"{}"#[..],
            br#"{"node":""}"#,
            br#"{"node":"babysit-"}"#,
            br#"{"node":"laptop"}"#,
            br#"{"node":null,"host":""}"#,
        ] {
            assert_eq!(parse_tailnet_self(json).unwrap(), None, "{json:?}");
        }
        assert!(parse_tailnet_self(b"not json").is_err());
    }

    /// The `babysit log` flags a host rejected are remembered until its
    /// event stream says `hello` again (reset), or for
    /// [`LOG_FLAGS_RETRY`] since its last rejection: then the newest are
    /// tried again.
    #[test]
    fn rejected_log_flags_are_forgotten_on_reset_and_after_a_while() {
        let f = FilterlessHosts::default();
        assert_eq!(f.get("h"), LogFlags::NEWEST);
        f.set("h", LogFlags::Filters);
        f.set("h", LogFlags::SkipPartial);
        assert_eq!(f.get("h"), LogFlags::Filters);
        assert_eq!(f.get("other"), LogFlags::NEWEST);
        f.reset("h");
        assert_eq!(f.get("h"), LogFlags::NEWEST);

        f.set("h", LogFlags::Plain);
        std::thread::sleep(LOG_FLAGS_RETRY);
        assert_eq!(f.get("h"), LogFlags::NEWEST);
        // A rejection after the while starts afresh, even above what was
        // remembered.
        f.set("h", LogFlags::Plain);
        std::thread::sleep(LOG_FLAGS_RETRY);
        f.set("h", LogFlags::SkipPartial);
        assert_eq!(f.get("h"), LogFlags::SkipPartial);
    }

    /// A transport without filters reads plain logs.
    #[test]
    fn the_default_log_flags_are_plain() {
        struct Plain;
        impl Transport for Plain {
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
            async fn list(&self, _: &str, _: SessionScope) -> Result<Vec<SessionInfo>> {
                bail!("none")
            }
            async fn hosts(&self, _: &[String]) -> Result<Vec<RemoteHost>> {
                bail!("none")
            }
            async fn run(&self, _: &RunSpec) -> Result<SessionRef> {
                bail!("none")
            }
            async fn kill(&self, _: &SessionRef) -> Result<()> {
                bail!("none")
            }
        }
        assert_eq!(Plain.log_flags("local"), LogFlags::Plain);
        let e = Plain.events("local", SessionScope::RECENT).err().unwrap();
        assert!(is_unsupported(&e), "{e:#}");
    }

    /// A babysit process `script` (`sh -c`), leading its own group.
    #[cfg(unix)]
    fn leader(script: &str) -> Arc<Mutex<GroupLeader>> {
        let mut c = async_process::Command::from(babysit_command("sh"));
        c.args(["-c", script]).stdout(Stdio::null());
        Arc::new(Mutex::new(GroupLeader::new(spawn_clean(&mut c).unwrap())))
    }

    /// Waits for `leader` to exit, reaping it.
    #[cfg(unix)]
    fn reap(leader: &Arc<Mutex<GroupLeader>>) {
        let status = leader.lock().unwrap().child.status();
        futures::executor::block_on(status).unwrap();
        leader.lock().unwrap().reaped();
    }

    /// A reaped babysit that left no helper in its group is never
    /// signalled again (its id may be another group's by then); one that
    /// left a helper has the helper stopped.
    #[cfg(unix)]
    #[test]
    fn a_reaped_babysit_is_signalled_only_for_its_helper() {
        let alone = leader("exit 0");
        reap(&alone);
        assert!(!alone.lock().unwrap().may_signal());
        assert!(!alone.lock().unwrap().signal(libc::SIGTERM));

        let helped = leader("sleep 30 & exit 0");
        let pid = helped.lock().unwrap().id();
        reap(&helped);
        assert!(helped.lock().unwrap().may_signal());
        assert!(group_exists(pid), "the helper is in the group");
        stop_group(&helped);
        let deadline = Instant::now() + Duration::from_secs(5);
        while group_exists(pid) {
            assert!(Instant::now() < deadline, "the helper outlived the stop");
            std::thread::sleep(Duration::from_millis(20));
        }

        // Not reaped yet: its group may be signalled.
        let running = leader("sleep 30");
        assert!(running.lock().unwrap().may_signal());
        stop_group(&running);
        reap(&running);
    }
}

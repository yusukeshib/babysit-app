//! The session list across hosts, session kinds and new-session specs.
//!
//! Pure: the engine keeps every host's rows current ([`crate::watch`]),
//! filters them ([`crate::filter`]) and turns them into the `$.sessions`
//! data model with [`sidebar_items`].

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::pi::reducer::one_line;
use crate::tags::Tags;
use crate::transport::{RunSpec, SessionInfo, SessionRef};
use crate::ui::data::const_str;

/// babysit namespace of the pi RPC sessions the app starts (and controls).
pub const NAMESPACE: &str = "pi-rpc";

/// What a session is, from its list row. Decides how the app opens it.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    /// `pi --mode rpc` in namespace `pi-rpc` (how the app starts sessions):
    /// full control while it runs.
    Deck,
    /// Another `pi --mode rpc`, one the app did not start (e.g. a
    /// subagent another program runs): read-only transcript.
    PiRpc,
    /// Anything else: read-only Log and Screen views.
    Process,
}

impl SessionKind {
    pub const ALL: [SessionKind; 3] = [SessionKind::Deck, SessionKind::PiRpc, SessionKind::Process];

    pub fn as_str(self) -> &'static str {
        match self {
            SessionKind::Deck => "deck",
            SessionKind::PiRpc => "pi_rpc",
            SessionKind::Process => "process",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// The app never writes to sessions of this kind.
    pub fn is_read_only(self) -> bool {
        self != SessionKind::Deck
    }
}

/// Whether a command line runs `pi --mode rpc`, however it is wrapped:
///
/// - an argument whose base name is `pi`, followed later by `--mode rpc`
///   (two arguments) or `--mode=rpc` (e.g. `pi --mode rpc`, or a wrapper
///   such as `sh -c '…exec "$0" "$@"' pi --mode rpc …`), or
/// - a shell's `-c` script (the shell itself possibly started through
///   `env`, `nohup`, `timeout`, `nice` or `exec`) with a simple command
///   that runs `pi` with `--mode rpc` (see `program_index` for what may
///   come before it, e.g. `sh -c 'cd x && exec pi --mode rpc'` or `if …;
///   then pi --mode rpc; fi`).
///
/// A script that only passes `pi --mode rpc` to another program (e.g.
/// `babysit run -- pi --mode rpc`) does not run pi itself, so it is not a
/// pi RPC session.
pub fn is_pi_rpc_command(cmd: &[String]) -> bool {
    let words: Vec<&str> = cmd.iter().map(String::as_str).collect();
    if runs_pi_rpc(&words, true) {
        return true;
    }
    shell_c(cmd).is_some_and(|(script, _)| {
        simple_commands(script).any(|c| {
            let words: Vec<&str> = c.iter().map(String::as_str).collect();
            runs_pi_rpc(&words, false)
        })
    })
}

/// A `pi` executable, by base name.
fn is_pi(word: &str) -> bool {
    word.rsplit('/').next() == Some("pi")
}

/// `--mode rpc` (two words) or `--mode=rpc` in `words`.
fn has_rpc_mode(words: &[&str]) -> bool {
    words.contains(&"--mode=rpc") || words.windows(2).any(|w| w[0] == "--mode" && w[1] == "rpc")
}

/// `pi` (by base name) followed by `--mode rpc` / `--mode=rpc`: anywhere
/// in `words` (`anywhere`), or as the program a simple shell command runs.
fn runs_pi_rpc(words: &[&str], anywhere: bool) -> bool {
    let pi = if anywhere {
        words.iter().position(|w| is_pi(w))
    } else {
        program_index(words).filter(|&i| is_pi(words[i]))
    };
    pi.is_some_and(|pi| has_rpc_mode(&words[pi + 1..]))
}

/// `pi … --mode rpc` itself, as the app starts it ([`pi_command`]): the
/// program is pi, not a wrapper or a shell that runs it.
fn is_direct_pi_rpc(cmd: &[String]) -> bool {
    let words: Vec<&str> = cmd.iter().map(String::as_str).collect();
    words.first().is_some_and(|w| is_pi(w)) && has_rpc_mode(&words[1..])
}

/// The index of the program a simple command runs: after variable
/// assignments, the reserved words that may start a command (`if`,
/// `then`, `do`, `!`, `{`, …), and the wrappers that run the rest
/// (`exec`, `command`, `nohup`, `env`, `timeout`, `nice` and `time`, with
/// their options). `None` when there is none.
fn program_index(words: &[&str]) -> Option<usize> {
    let mut i = 0;
    while let Some(&w) = words.get(i) {
        if is_assignment(w) {
            i += 1;
            continue;
        }
        // Wrappers by base name (`/usr/bin/env`).
        i = match w.rsplit('/').next().unwrap_or(w) {
            "if" | "then" | "elif" | "else" | "while" | "until" | "do" | "!" | "{" | "exec"
            | "command" | "nohup" => i + 1,
            "time" => skip_options(words, i + 1, &[]),
            "env" => skip_options(words, i + 1, &["-u", "--unset", "-C", "--chdir"]),
            "nice" => skip_options(words, i + 1, &["-n", "--adjustment"]),
            // Then the duration.
            "timeout" => skip_options(words, i + 1, &["-s", "--signal", "-k", "--kill-after"]) + 1,
            _ => return Some(i),
        };
    }
    None
}

/// The index after the options of a wrapper starting at `i` (`with_arg`:
/// the options that take the next word as their value), and after `--`.
fn skip_options(words: &[&str], mut i: usize, with_arg: &[&str]) -> usize {
    while let Some(&w) = words.get(i) {
        if w == "--" {
            return i + 1;
        }
        if !w.starts_with('-') {
            break;
        }
        i += if with_arg.contains(&w) { 2 } else { 1 };
    }
    i
}

/// `NAME=value`.
fn is_assignment(w: &str) -> bool {
    w.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// A shell's `-c` script and the arguments after it (`$0`, `$1`, …), when
/// the command line runs a shell (possibly through a wrapper, see
/// [`program_index`]) with a `-c` flag (`-c`, `-lc`, …). The one rule for
/// both finding pi in the script and showing a command line.
fn shell_c(cmd: &[String]) -> Option<(&str, &[String])> {
    let words: Vec<&str> = cmd.iter().map(String::as_str).collect();
    let start = program_index(&words)?;
    let shell = matches!(
        words[start].rsplit('/').next(),
        Some("sh" | "bash" | "zsh" | "dash" | "ksh" | "fish")
    );
    if !shell {
        return None;
    }
    let flag = (start + 1..cmd.len()).find(|&i| {
        let w = words[i];
        w.starts_with('-') && !w.starts_with("--") && w.ends_with('c')
    })?;
    let script = cmd.get(flag + 1)?;
    Some((script.as_str(), &cmd[flag + 2..]))
}

/// The simple commands of a shell script as words: split at `;`, `&`,
/// `|` and newlines, words at blanks, with quotes removed. Enough to find
/// the program a command runs; not a full shell parser.
fn simple_commands(script: &str) -> impl Iterator<Item = Vec<String>> {
    let mut commands = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for c in script.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => word.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                in_word = true;
            }
            (None, ';' | '&' | '|' | '\n' | '(' | ')') => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
                if !words.is_empty() {
                    commands.push(std::mem::take(&mut words));
                }
            }
            (None, c) if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            (None, c) => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(word);
    }
    if !words.is_empty() {
        commands.push(words);
    }
    commands.into_iter()
}

/// The kind of a list row: `deck` needs both the `pi-rpc` namespace and
/// pi itself as the program (`pi --mode rpc`, as the app starts it), so
/// the app never writes RPC commands to something else that runs in that
/// namespace, nor to a wrapper whose stdin is not pi's (`xargs pi …`, a
/// pipeline in a shell script).
pub fn classify(s: &SessionInfo) -> SessionKind {
    if !is_pi_rpc_command(&s.cmd) {
        SessionKind::Process
    } else if s.namespace.as_deref() == Some(NAMESPACE) && is_direct_pi_rpc(&s.cmd) {
        SessionKind::Deck
    } else {
        SessionKind::PiRpc
    }
}

/// The command line as one string. An exec wrapper
/// (`sh -c '…"$@"' prog args…`) is shown as `prog args…`.
pub fn command_text(cmd: &[String]) -> String {
    match shell_c(cmd) {
        Some((script, rest)) if !rest.is_empty() && script.contains("\"$@\"") => rest.join(" "),
        _ => cmd.join(" "),
    }
}

/// How often a host without `babysit events` has its list polled (see
/// [`crate::watch`]), and how soon `babysit hosts` is read again after a
/// call that failed (also after earlier ones succeeded).
pub const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// The command a new session runs.
pub fn pi_command() -> Vec<String> {
    vec!["pi".into(), "--mode".into(), "rpc".into()]
}

/// `babysit --host HOST run -d --no-tty --namespace pi-rpc --json --id ID -- pi --mode rpc`,
/// in the home folder of `host` (see [`crate::transport::RunSpec`]), with
/// an id of the app's own ([`new_session_id`]), so a `run` whose answer
/// was lost can be repeated without starting a second session.
pub fn new_session_spec(host: &str) -> RunSpec {
    RunSpec {
        host: host.to_owned(),
        id: Some(new_session_id()),
        namespace: NAMESPACE.to_owned(),
        command: pi_command(),
    }
}

/// A new random session id, as babysit makes them (8 hex digits).
pub fn new_session_id() -> String {
    use std::hash::{BuildHasher as _, Hasher as _};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    h.write_u128(now);
    h.write_u32(std::process::id());
    format!("{:08x}", h.finish() as u32)
}

/// `2026-12-10T19:08:16.078Z` → `2026-12-10 19:08` (UTC, as babysit prints it).
pub fn short_time(rfc3339: &str) -> String {
    match rfc3339.get(..16) {
        Some(s) if s.as_bytes().get(10) == Some(&b'T') => s.replacen('T', " ", 1),
        _ => rfc3339.to_owned(),
    }
}

const_str!(HostRowKind = "host");
const_str!(SessionRowKind = "session");

/// A row of `$.sessions`; `kind` picks the template.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum SidebarItem<'a> {
    Host(HostRow<'a>),
    Session(SessionRow<'a>),
}

/// The heading of a host's section.
#[derive(Debug, Serialize, JsonSchema)]
pub struct HostRow<'a> {
    /// `host:<host>`.
    key: String,
    kind: HostRowKind,
    host: &'a str,
    /// The host as the sidebar names it (`This Mac`, node name, ...).
    label: String,
    /// The host is `local`.
    local: bool,
    /// The section is closed (its sessions are left out).
    collapsed: bool,
    /// The host's sessions that pass the filter, and whether there
    /// are none.
    count: usize,
    empty: bool,
    /// The host's list is not followed now (its watch failed: the host
    /// is asleep, off the tailnet, or its babysit failed), and why.
    offline: bool,
    error: Option<&'a str>,
}

/// A session.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SessionRow<'a> {
    /// `host/id`.
    key: String,
    kind: SessionRowKind,
    /// deck (namespace pi-rpc), pi_rpc (another `pi --mode rpc`, one
    /// the app did not start) or process (anything else).
    session_kind: SessionKind,
    /// One flag per kind.
    deck: bool,
    pi_rpc: bool,
    process: bool,
    /// The app only reads this session (not deck).
    read_only: bool,
    host: &'a str,
    id: &'a str,
    /// Human-readable title (babysit 0.22.0 `run --title` / `babysit
    /// title`), null without one.
    title: Option<&'a str>,
    /// The title, else the id.
    label: &'a str,
    namespace: Option<&'a str>,
    /// The command line on one line (an exec wrapper is left out).
    command: String,
    /// Working directory, when babysit reports one (0.20.0 does not).
    cwd: Option<&'a str>,
    /// babysit state: running, exited, killed, ...
    state: &'a str,
    running: bool,
    /// Ended on its own with a non-zero exit code (not killed).
    failed: bool,
    /// Stop applies (running, no confirmation pending).
    can_stop: bool,
    /// Stop was clicked once for this session; the next Stop kills it.
    stop_pending: bool,
    exit_code: Option<i64>,
    /// RFC 3339 start time.
    started_at: Option<&'a str>,
    /// Start time as `YYYY-MM-DD HH:MM` (UTC).
    started: Option<String>,
    /// This is the open session.
    selected: bool,
    /// An extension dialog in it waits for the user's answer: in the open
    /// session while it is connected (`$.session.needs_attention`), or in
    /// a running session that was left with one waiting, until it times
    /// out or, opened again, the session shows its dialogs. The session
    /// list does not say
    /// whether a session waits, so a dialog asked in a session the app has
    /// not opened since, or answered by another client, does not show.
    needs_attention: bool,
    /// Color tag (red, orange, yellow, green, blue, purple, gray), null
    /// without one; kept by the app in state.json.
    tag: Option<&'static str>,
    /// The session as another host names it, as one line of JSON to
    /// hand to an agent there: `{"host": …, "id": …, "title": …}`
    /// (`title` only when it has one). `local` is this machine's tailnet
    /// host (`ts://<name>`); null for a local session until babysit has
    /// told that name (no serve, or not on the tailnet). An SSH
    /// destination stays as this machine names it.
    info: Option<String>,
    /// The babysit list row as is. Only when the definition reads it
    /// (see ui-definition.md).
    #[serde(skip_serializing_if = "Option::is_none")]
    raw: Option<&'a Value>,
}

/// A session row's `info` (see [`SessionRow`]): `None` for a `local`
/// session while `this_host` is not known.
fn session_info(s: &SessionInfo, this_host: Option<&str>) -> Option<String> {
    #[derive(Serialize)]
    struct Info<'a> {
        host: &'a str,
        id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<&'a str>,
    }
    let host = if s.host == "local" {
        this_host?
    } else {
        &s.host
    };
    let info = Info {
        host,
        id: &s.id,
        title: s.title.as_deref(),
    };
    Some(serde_json::to_string(&info).expect("strings serialize"))
}

/// Which rows are marked: the open session (`selected`), the one whose
/// Stop waits for its confirmation (`stop_pending`), and those that
/// `needs_attention`; and this machine's tailnet host (`this_host`,
/// `ts://<name>`), which names `local` in a row's `info`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RowMarks<'r> {
    pub selected: Option<&'r SessionRef>,
    pub stop_pending: Option<&'r SessionRef>,
    pub attention: &'r [SessionRef],
    pub this_host: Option<&'r str>,
}

/// The `$.sessions` rows: agents (deck) first, then subagents (pi_rpc),
/// then processes, each group newest first. `selected` marks the open
/// session, `stop_pending` the session whose Stop waits for its
/// confirmation, `attention` those that `needs_attention`, `tags` gives
/// each row's color `tag`, and
/// with `with_raw` each row has `raw` (the babysit row; large, so only
/// when a definition reads it, see [`crate::ui::DataUses`]).
pub fn session_rows<'a>(
    list: impl IntoIterator<Item = &'a SessionInfo>,
    marks: RowMarks<'_>,
    tags: &Tags,
    with_raw: bool,
) -> Vec<SessionRow<'a>> {
    let RowMarks {
        selected,
        stop_pending,
        attention,
        this_host,
    } = marks;
    sorted(list)
        .into_iter()
        .map(|(kind, s)| {
            let is = |r: Option<&SessionRef>| r.is_some_and(|r| r.host == s.host && r.id == s.id);
            let is_selected = is(selected);
            let pending = is(stop_pending);
            SessionRow {
                key: format!("{}/{}", s.host, s.id),
                kind: SessionRowKind,
                session_kind: kind,
                deck: kind == SessionKind::Deck,
                pi_rpc: kind == SessionKind::PiRpc,
                process: kind == SessionKind::Process,
                read_only: kind.is_read_only(),
                host: &s.host,
                id: &s.id,
                title: s.title.as_deref(),
                label: s.title.as_deref().unwrap_or(&s.id),
                namespace: s.namespace.as_deref(),
                command: one_line(&command_text(&s.cmd), 60),
                cwd: s.cwd.as_deref(),
                state: &s.state,
                running: s.is_running(),
                // Ended on its own with a non-zero status (not stopped by
                // someone).
                failed: !s.is_running()
                    && s.state != "killed"
                    && s.exit_code.is_some_and(|c| c != 0),
                can_stop: s.is_running() && !pending,
                stop_pending: pending,
                exit_code: s.exit_code,
                started_at: s.started_at.as_deref(),
                started: s.started_at.as_deref().map(short_time),
                selected: is_selected,
                needs_attention: s.is_running() && attention.iter().any(|a| is(Some(a))),
                tag: tags.get(&s.host, &s.id).map(|c| c.as_str()),
                info: session_info(s, this_host),
                raw: with_raw.then_some(&s.raw),
            }
        })
        .collect()
}

/// `list` in the order of the sidebar's rows, with each row's kind: agents
/// (deck) first, then subagents (pi_rpc), then processes, each group newest
/// first.
fn sorted<'a>(
    list: impl IntoIterator<Item = &'a SessionInfo>,
) -> Vec<(SessionKind, &'a SessionInfo)> {
    let mut rows: Vec<(SessionKind, &SessionInfo)> =
        list.into_iter().map(|s| (classify(s), s)).collect();
    // Kinds in their order (deck, pi_rpc, process); then RFC 3339 UTC
    // timestamps sort as strings, and rows without one go last.
    rows.sort_by(|(ka, a), (kb, b)| {
        ka.cmp(kb)
            .then_with(|| b.started_at.cmp(&a.started_at))
            .then_with(|| a.host.cmp(&b.host))
            .then_with(|| a.id.cmp(&b.id))
    });
    rows
}

/// The sessions of the sidebar's rows, in its order (see
/// [`sidebar_items`]): those of `shown` on each of `hosts` that is not in
/// `collapsed`.
pub fn sidebar_sessions(
    shown: &[&SessionInfo],
    hosts: &[String],
    collapsed: &[String],
) -> Vec<SessionRef> {
    hosts
        .iter()
        .filter(|h| !collapsed.contains(h))
        .flat_map(|host| sorted(shown.iter().copied().filter(|s| &s.host == host)))
        .map(|(_, s)| SessionRef::new(s.host.clone(), s.id.clone()))
        .collect()
}

/// A step through the sidebar's rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// The row above.
    Previous,
    /// The row below.
    Next,
}

/// The session of the row next to `current`'s in `rows` in `direction`:
/// none past either end. When `current` is none of `rows` (nothing is
/// selected), the first row going down and the last going up.
pub fn adjacent<'a>(
    rows: &'a [SessionRef],
    current: Option<&SessionRef>,
    direction: Direction,
) -> Option<&'a SessionRef> {
    let at = current.and_then(|c| rows.iter().position(|r| r == c));
    let i = match (at, direction) {
        (None, Direction::Next) => 0,
        (None, Direction::Previous) => rows.len().checked_sub(1)?,
        (Some(i), Direction::Next) => i + 1,
        (Some(i), Direction::Previous) => i.checked_sub(1)?,
    };
    rows.get(i)
}

/// A row of `$.children`: a running session started from the open one.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChildRow<'a> {
    /// `host/id`.
    key: String,
    host: &'a str,
    id: &'a str,
    /// The id as pi-babysit names the session in its tool links: without
    /// the `-xxxxxx` suffix it adds to a name (see [`short_id`]).
    short_id: &'a str,
    /// The `babysit://open` link to the session (a link node opens it).
    url: String,
    /// deck, pi_rpc (a subagent) or process.
    session_kind: SessionKind,
    /// One flag per kind.
    deck: bool,
    pi_rpc: bool,
    process: bool,
    /// The title (pi-babysit sets the tool call's description), else the
    /// command on one line.
    label: String,
    /// The host as the sidebar names it, only when it is not the open
    /// session's host.
    host_label: Option<String>,
    /// RFC 3339 start time.
    started_at: Option<&'a str>,
    /// How long it has run: `45s`, `3m 05s`, `2h 07m` (empty without a
    /// start time).
    duration: String,
}

/// `id` as pi-babysit names the session: pi-babysit makes a session's
/// babysit id from its name and a random suffix, `<name>-<6 hex digits>`,
/// and its tool links show the name. Other ids are kept whole.
pub fn short_id(id: &str) -> &str {
    match id.rsplit_once('-') {
        Some((name, suffix))
            if !name.is_empty()
                && suffix.len() == 6
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) =>
        {
            name
        }
        _ => id,
    }
}

/// `$.children_summary`: the running children of `open` in `list` by kind,
/// e.g. `4 agents, 1 process running` (agents: decks and pi RPC sessions;
/// a kind with none is left out). Empty without children.
pub fn children_summary<'a>(
    list: impl IntoIterator<Item = &'a SessionInfo>,
    open: &SessionRef,
) -> String {
    let (mut agents, mut processes) = (0usize, 0usize);
    for s in list.into_iter().filter(|s| is_running_child(s, open)) {
        match classify(s) {
            SessionKind::Process => processes += 1,
            _ => agents += 1,
        }
    }
    summary_text(agents, processes)
}

fn summary_text(agents: usize, processes: usize) -> String {
    let part = |n: usize, one: &str, many: &str| match n {
        0 => None,
        1 => Some(format!("1 {one}")),
        n => Some(format!("{n} {many}")),
    };
    let parts: Vec<String> = [
        part(agents, "agent", "agents"),
        part(processes, "process", "processes"),
    ]
    .into_iter()
    .flatten()
    .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!("{} running", parts.join(", "))
    }
}

#[cfg(test)]
#[test]
fn children_summary_wording() {
    assert_eq!(summary_text(0, 0), "");
    assert_eq!(summary_text(1, 0), "1 agent running");
    assert_eq!(summary_text(2, 0), "2 agents running");
    assert_eq!(summary_text(0, 1), "1 process running");
    assert_eq!(summary_text(0, 2), "2 processes running");
    assert_eq!(summary_text(4, 1), "4 agents, 1 process running");
    assert_eq!(summary_text(1, 3), "1 agent, 3 processes running");
}

/// The `$.children` rows: the running sessions in `list` whose `parent` is
/// `open`'s id (on any host; ids are global), oldest first. `now`: seconds
/// since the epoch.
pub fn child_rows<'a>(
    list: impl IntoIterator<Item = &'a SessionInfo>,
    open: &SessionRef,
    now: u64,
) -> Vec<ChildRow<'a>> {
    let mut rows: Vec<&SessionInfo> = list
        .into_iter()
        .filter(|s| is_running_child(s, open))
        .collect();
    rows.sort_by(|a, b| {
        a.started_at
            .cmp(&b.started_at)
            .then_with(|| a.host.cmp(&b.host))
            .then_with(|| a.id.cmp(&b.id))
    });
    rows.into_iter()
        .map(|s| {
            let kind = classify(s);
            ChildRow {
                key: format!("{}/{}", s.host, s.id),
                host: &s.host,
                id: &s.id,
                short_id: short_id(&s.id),
                url: crate::link::open_url(&SessionRef::new(s.host.as_str(), s.id.as_str())),
                session_kind: kind,
                deck: kind == SessionKind::Deck,
                pi_rpc: kind == SessionKind::PiRpc,
                process: kind == SessionKind::Process,
                label: match &s.title {
                    Some(t) => one_line(t, 120),
                    None => one_line(&command_text(&s.cmd), 120),
                },
                host_label: (s.host != open.host).then(|| host_label(&s.host)),
                started_at: s.started_at.as_deref(),
                duration: s
                    .started_at
                    .as_deref()
                    .and_then(epoch_secs)
                    .map(|t| duration_text(now.saturating_sub(t)))
                    .unwrap_or_default(),
            }
        })
        .collect()
}

/// `s` runs and was started from `open` (its `parent` is `open`'s id).
pub fn is_running_child(s: &SessionInfo, open: &SessionRef) -> bool {
    s.is_running()
        && s.parent.as_deref() == Some(open.id.as_str())
        && !(s.host == open.host && s.id == open.id)
}

/// `secs` as `45s`, `3m 05s` or `2h 07m`.
pub fn duration_text(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

/// An RFC 3339 timestamp (`2026-12-10T19:08:16.078Z`, or with a `±HH:MM`
/// offset) as seconds since the epoch.
pub fn epoch_secs(t: &str) -> Option<u64> {
    let b = t.as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let s = t.get(r)?;
        if s.bytes().all(|c| c.is_ascii_digit()) {
            s.parse().ok()
        } else {
            None
        }
    };
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, s) = (num(11..13)?, num(14..16)?, num(17..19)?);
    // Fractional seconds, then the offset.
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    let offset = match b.get(i)? {
        b'Z' | b'z' if i + 1 == b.len() => 0,
        sign @ (b'+' | b'-') if i + 6 == b.len() && b[i + 3] == b':' => {
            let o = num(i + 1..i + 3)? * 3600 + num(i + 4..i + 6)? * 60;
            if *sign == b'+' { o } else { -o }
        }
        _ => return None,
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + mi * 60 + s - offset).ok()
}

/// How a host is named in the sidebar: `This Mac` for `local`, the node
/// name for `ts://<name>`, else the SSH destination.
pub fn host_label(host: &str) -> String {
    match host {
        "local" => "This Mac".to_owned(),
        h => h.strip_prefix("ts://").unwrap_or(h).to_owned(),
    }
}

/// The sidebar (`$.sessions`): one `host` item per host in `hosts` order,
/// each followed by its sessions from `shown` (newest first) unless the host
/// is in `collapsed`.
///
/// Session items are the rows of [`session_rows`].
pub fn sidebar_items<'a>(
    shown: &[&'a SessionInfo],
    hosts: &'a [String],
    collapsed: &[String],
    errors: &'a BTreeMap<String, String>,
    marks: RowMarks<'_>,
    tags: &Tags,
    with_raw: bool,
) -> Vec<SidebarItem<'a>> {
    let mut out = Vec::new();
    for host in hosts {
        let rows = session_rows(
            shown.iter().copied().filter(|s| &s.host == host),
            marks,
            tags,
            with_raw,
        );
        let is_collapsed = collapsed.contains(host);
        out.push(SidebarItem::Host(HostRow {
            key: format!("host:{host}"),
            kind: HostRowKind,
            host,
            label: host_label(host),
            local: host == "local",
            collapsed: is_collapsed,
            count: rows.len(),
            empty: rows.is_empty(),
            offline: errors.contains_key(host),
            error: errors.get(host).map(String::as_str),
        }));
        if !is_collapsed {
            out.extend(rows.into_iter().map(SidebarItem::Session));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::parse_list;
    use serde_json::json;

    fn values<T: Serialize>(rows: Vec<T>) -> Vec<Value> {
        rows.iter()
            .map(|r| serde_json::to_value(r).unwrap())
            .collect()
    }

    #[test]
    fn sidebar_groups_sessions_by_host() {
        let list = parse_list(
            br#"[
            {"id":"a1","host":"ts://a","state":"running","started_at":"2026-12-10T18:00:00Z"},
            {"id":"l1","host":"local","state":"running","started_at":"2026-12-10T17:00:00Z"},
            {"id":"a2","host":"ts://a","state":"running","started_at":"2026-12-10T19:00:00Z"}
        ]"#,
        )
        .unwrap();
        let shown: Vec<&SessionInfo> = list.iter().collect();
        let hosts = vec!["local".to_owned(), "ts://a".to_owned(), "ts://b".to_owned()];
        let errors = BTreeMap::from([("ts://b".to_owned(), "event stream ended".to_owned())]);
        let items = values(sidebar_items(
            &shown,
            &hosts,
            &[],
            &errors,
            RowMarks::default(),
            &Tags::default(),
            true,
        ));
        let keys: Vec<&str> = items.iter().map(|i| i["key"].as_str().unwrap()).collect();
        assert_eq!(
            keys,
            [
                "host:local",
                "local/l1",
                "host:ts://a",
                "ts://a/a2",
                "ts://a/a1",
                "host:ts://b"
            ]
        );
        assert_eq!(items[0]["label"], "This Mac");
        assert_eq!(items[2]["label"], "a");
        assert_eq!(items[2]["count"], 2);
        assert_eq!(items[5]["empty"], true);
        // A host whose list is not followed says so on its header.
        assert_eq!(items[0]["offline"], false);
        assert_eq!(items[5]["offline"], true);
        assert_eq!(items[5]["error"], "event stream ended");

        let errors = BTreeMap::from([("ts://b".to_owned(), "event stream ended".to_owned())]);
        let items = values(sidebar_items(
            &shown,
            &hosts,
            &["ts://a".to_owned()],
            &errors,
            RowMarks::default(),
            &Tags::default(),
            true,
        ));
        let keys: Vec<&str> = items.iter().map(|i| i["key"].as_str().unwrap()).collect();
        assert_eq!(
            keys,
            ["host:local", "local/l1", "host:ts://a", "host:ts://b"]
        );
        assert_eq!(items[2]["collapsed"], true);
        assert_eq!(items[2]["count"], 2);

        // The sessions of the rows, in the same order; none of a collapsed
        // host.
        let ids = |collapsed: &[String]| -> Vec<String> {
            sidebar_sessions(&shown, &hosts, collapsed)
                .into_iter()
                .map(|s| format!("{}/{}", s.host, s.id))
                .collect()
        };
        assert_eq!(ids(&[]), ["local/l1", "ts://a/a2", "ts://a/a1"]);
        assert_eq!(ids(&["ts://a".to_owned()]), ["local/l1"]);
        assert_eq!(ids(&["local".to_owned()]), ["ts://a/a2", "ts://a/a1"]);
    }

    #[test]
    fn durations_and_timestamps() {
        assert_eq!(duration_text(0), "0s");
        assert_eq!(duration_text(45), "45s");
        assert_eq!(duration_text(185), "3m 05s");
        assert_eq!(duration_text(2 * 3600 + 7 * 60 + 59), "2h 07m");
        assert_eq!(epoch_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(epoch_secs("2026-12-10T19:08:16.078Z"), Some(1_796_929_696));
        assert_eq!(epoch_secs("2026-12-10T20:08:16+01:00"), Some(1_796_929_696));
        assert_eq!(epoch_secs("2000-02-29T00:00:00Z"), Some(951_782_400));
        assert_eq!(epoch_secs("2026-12-10 19:08"), None);
        assert_eq!(epoch_secs("2026-12-10T19:08:16"), None);
    }

    #[test]
    fn adjacent_rows_stop_at_the_ends() {
        let rows: Vec<SessionRef> = ["a", "b", "c"]
            .iter()
            .map(|id| SessionRef::new("local", *id))
            .collect();
        let step = |current: Option<&str>, direction| {
            let current = current.map(|id| SessionRef::new("local", id));
            adjacent(&rows, current.as_ref(), direction).map(|s| s.id.clone())
        };
        use Direction::{Next, Previous};
        assert_eq!(step(Some("a"), Next).as_deref(), Some("b"));
        assert_eq!(step(Some("b"), Next).as_deref(), Some("c"));
        assert_eq!(step(Some("c"), Next), None);
        assert_eq!(step(Some("c"), Previous).as_deref(), Some("b"));
        assert_eq!(step(Some("a"), Previous), None);
        // Nothing selected (or a session no row shows): the first row going
        // down, the last going up.
        assert_eq!(step(None, Next).as_deref(), Some("a"));
        assert_eq!(step(None, Previous).as_deref(), Some("c"));
        assert_eq!(step(Some("hidden"), Next).as_deref(), Some("a"));
        assert_eq!(adjacent(&[], None, Next), None);
        assert_eq!(adjacent(&[], None, Previous), None);
    }

    #[test]
    fn rows_are_sorted_and_marked() {
        let list = parse_list(
            br#"[
            {"id":"old","host":"ts://a","state":"killed","started_at":"2026-12-10T18:00:00Z","alive":false,"exit_code":129},
            {"id":"new","host":"local","state":"running","started_at":"2026-12-10T19:00:00.5Z","alive":true,"title":"Fix the build"},
            {"id":"nostamp","host":"ts://b","state":"exited"}
        ]"#,
        )
        .unwrap();
        let sel = SessionRef::new("ts://a", "old");
        let pending = SessionRef::new("local", "new");
        let mut tags = Tags::default();
        tags.set("local", "new", crate::tags::TagColor::Purple, 0);
        let rows = values(session_rows(
            &list,
            RowMarks {
                selected: Some(&sel),
                stop_pending: Some(&pending),
                attention: &[sel.clone(), pending.clone()],
                this_host: Some("ts://mac"),
            },
            &tags,
            true,
        ));
        assert_eq!(rows[0]["tag"], "purple");
        // `info` names the session for another host: `local` as this
        // machine's tailnet host, a title only when it has one.
        let info = |id: &str| {
            let r = rows.iter().find(|r| r["id"] == id).unwrap();
            r["info"].as_str().unwrap().to_owned()
        };
        assert_eq!(
            info("new"),
            r#"{"host":"ts://mac","id":"new","title":"Fix the build"}"#
        );
        assert_eq!(info("old"), r#"{"host":"ts://a","id":"old"}"#);
        // Without the tailnet host, a local session has none.
        let unnamed = values(session_rows(&list, RowMarks::default(), &tags, false));
        let local = unnamed.iter().find(|r| r["id"] == "new").unwrap();
        assert_eq!(local["info"], Value::Null);
        // Only a running session needs attention.
        assert_eq!(rows[0]["needs_attention"], true);
        assert_eq!(rows[1]["needs_attention"], false);
        assert_eq!(rows[2]["needs_attention"], false);
        assert_eq!(rows[1]["tag"], Value::Null);
        assert!(
            values(session_rows(&list, RowMarks::default(), &tags, false))[0]
                .get("raw")
                .is_none()
        );
        let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["new", "old", "nostamp"]);
        assert_eq!(rows[0]["key"], "local/new");
        assert_eq!(rows[0]["title"], "Fix the build");
        assert_eq!(rows[0]["label"], "Fix the build");
        assert_eq!(rows[1]["title"], Value::Null);
        assert_eq!(rows[1]["label"], "old");
        assert_eq!(rows[0]["kind"], "session");
        assert_eq!(rows[0]["running"], true);
        assert_eq!(rows[0]["selected"], false);
        assert_eq!(rows[0]["stop_pending"], true);
        assert_eq!(rows[0]["can_stop"], false);
        assert_eq!(rows[1]["stop_pending"], false);
        assert_eq!(rows[1]["can_stop"], false);
        assert_eq!(rows[0]["started"], "2026-12-10 19:00");
        assert_eq!(rows[1]["selected"], true);
        assert_eq!(rows[1]["state"], "killed");
        assert_eq!(rows[1]["exit_code"], 129);
        assert_eq!(rows[1]["raw"]["alive"], false);
        assert_eq!(rows[2]["started"], Value::Null);
        assert_eq!(rows[2]["cwd"], Value::Null);
    }

    #[test]
    fn rows_are_grouped_by_kind_then_newest_first() {
        let pi = r#""cmd":["pi","--mode","rpc"]"#;
        let list = parse_list(
            format!(
                r#"[
            {{"id":"proc-new","host":"local","state":"running","started_at":"2026-12-10T20:00:00Z","cmd":["sleep","9"]}},
            {{"id":"sub-old","host":"local","state":"running","started_at":"2026-12-10T17:00:00Z","namespace":"pi/p",{pi}}},
            {{"id":"deck-old","host":"local","state":"running","started_at":"2026-12-10T16:00:00Z","namespace":"pi-rpc",{pi}}},
            {{"id":"sub-new","host":"local","state":"running","started_at":"2026-12-10T19:00:00Z","namespace":"pi/p",{pi}}},
            {{"id":"deck-new","host":"local","state":"running","started_at":"2026-12-10T18:00:00Z","namespace":"pi-rpc",{pi}}},
            {{"id":"proc-old","host":"local","state":"running","started_at":"2026-12-10T15:00:00Z","cmd":["sleep","1"]}}
        ]"#
            )
            .as_bytes(),
        )
        .unwrap();
        let shown: Vec<&SessionInfo> = list.iter().collect();
        let hosts = ["local".to_owned()];
        let errors = BTreeMap::from([("ts://b".to_owned(), "event stream ended".to_owned())]);
        let items = values(sidebar_items(
            &shown,
            &hosts,
            &[],
            &errors,
            RowMarks::default(),
            &Tags::default(),
            false,
        ));
        let ids: Vec<&str> = items[1..]
            .iter()
            .map(|i| i["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "deck-new", "deck-old", "sub-new", "sub-old", "proc-new", "proc-old"
            ]
        );
    }

    fn cmd(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    fn info(namespace: Option<&str>, args: &[&str]) -> SessionInfo {
        SessionInfo::from_value(json!({"id": "x", "namespace": namespace, "cmd": args})).unwrap()
    }

    #[test]
    fn classifies_deck_subagent_and_process_rows() {
        let wrap = "stty -icanon -echo 2>/dev/null; exec \"$0\" \"$@\"";
        // Deck: namespace pi-rpc and a pi RPC command line.
        assert_eq!(
            classify(&info(Some("pi-rpc"), &["pi", "--mode", "rpc"])),
            SessionKind::Deck
        );
        assert_eq!(
            classify(&info(Some("pi-rpc"), &["/usr/local/bin/pi", "--mode=rpc"])),
            SessionKind::Deck
        );
        // Anything else in that namespace is not controlled.
        assert_eq!(
            classify(&info(Some("pi-rpc"), &["sleep", "1"])),
            SessionKind::Process
        );
        // pi behind a wrapper in that namespace is read-only: the
        // wrapper's stdin is not pi's.
        for args in [
            &["xargs", "pi", "--mode", "rpc"][..],
            &["ssh", "h", "pi", "--mode", "rpc"],
            &["sh", "-c", "cat in | pi --mode rpc"],
            &["env", "pi", "--mode", "rpc"],
        ] {
            assert_eq!(
                classify(&info(Some("pi-rpc"), args)),
                SessionKind::PiRpc,
                "{args:?}"
            );
        }
        assert_eq!(
            classify(&info(Some("pi-rpc"), &["pi", "--mode", "json"])),
            SessionKind::Process
        );
        // pi as the arguments of an exec wrapper, in another namespace.
        let sub = [
            "sh",
            "-c",
            wrap,
            "pi",
            "--mode",
            "rpc",
            "--model",
            "m",
            "--append-system-prompt",
            "x",
        ];
        assert_eq!(
            classify(&info(Some("pi/01a2-parent"), &sub)),
            SessionKind::PiRpc
        );
        assert_eq!(
            command_text(&cmd(&sub)),
            "pi --mode rpc --model m --append-system-prompt x"
        );
        // The same shells and flags as finding pi in a script.
        for shell in [
            &["/bin/bash", "-lc"][..],
            &["dash", "-c"],
            &["env", "zsh", "-c"],
        ] {
            let mut args = shell.to_vec();
            args.extend([wrap, "pi", "--mode", "rpc"]);
            assert_eq!(command_text(&cmd(&args)), "pi --mode rpc", "{args:?}");
        }
        assert_eq!(
            command_text(&cmd(&["bash", "-lc", "exec pi --mode rpc"])),
            "bash -lc exec pi --mode rpc"
        );
        // Other spellings of pi in RPC mode.
        for args in [
            &["pi", "--mode", "rpc"][..],
            &["pi", "--mode", "rpc", "--no-session"],
            &["/usr/local/bin/pi", "--model", "m", "--mode", "rpc"],
            &["pi", "--mode=rpc"],
            &["sh", "-c", "exec pi --mode rpc"],
            &[
                "/bin/bash",
                "-lc",
                "cd /w && FOO=1 exec /opt/bin/pi --mode rpc --no-session",
            ],
            &["zsh", "-c", "env A=b 'pi' --mode=rpc"],
            // A shell started through a wrapper.
            &["/usr/bin/env", "bash", "-lc", "exec pi --mode rpc"],
            &["nohup", "sh", "-c", "pi --mode rpc"],
            &["timeout", "3600", "sh", "-c", "pi --mode rpc"],
            &[
                "nice",
                "-n",
                "5",
                "env",
                "-i",
                "A=1",
                "dash",
                "-c",
                "pi --mode=rpc",
            ],
            // pi after reserved words and wrapper options in a script.
            &["sh", "-c", "if x; then pi --mode rpc; fi"],
            &["sh", "-c", "while true; do exec pi --mode rpc; done"],
            &["sh", "-c", "if pi --mode rpc; then :; fi"],
            &["sh", "-c", "! pi --mode rpc"],
            &["bash", "-c", "time pi --mode rpc"],
            &["sh", "-c", "{ pi --mode rpc; }"],
            &["sh", "-c", "env -i pi --mode rpc"],
            &["sh", "-c", "env -u HOME pi --mode rpc"],
        ] {
            assert!(is_pi_rpc_command(&cmd(args)), "{args:?}");
            assert_eq!(classify(&info(None, args)), SessionKind::PiRpc, "{args:?}");
        }
        // Plain processes, including scripts that only mention pi --mode rpc.
        for args in [
            &["sleep", "600"][..],
            &["/bin/zsh", "-c", "babysit run -d -- pi --mode rpc"],
            &["sh", "-c", "babysit run -- pi --mode rpc"],
            &["env", "bash", "-lc", "babysit run -- pi --mode rpc"],
            &["timeout", "60", "sh", "-c", "echo pi --mode rpc"],
            &["sh", "-c", "echo pi --mode rpc; pi --mode json"],
            &["python3", "-c", "pi --mode rpc"],
            &["pi", "--mode", "json"],
            &["pi"],
            &["pip", "--mode", "rpc"],
            &["--mode", "rpc", "pi"],
            &[],
        ] {
            assert!(!is_pi_rpc_command(&cmd(args)), "{args:?}");
            assert_eq!(
                classify(&info(Some("pi/p"), args)),
                SessionKind::Process,
                "{args:?}"
            );
        }
        // A plain shell -c is shown in full.
        assert_eq!(
            command_text(&cmd(&["/bin/zsh", "-c", "make test"])),
            "/bin/zsh -c make test"
        );
        assert_eq!(SessionKind::parse("pi_rpc"), Some(SessionKind::PiRpc));
        assert_eq!(SessionKind::parse("other"), None);
        assert!(!SessionKind::Deck.is_read_only());
        assert!(SessionKind::PiRpc.is_read_only() && SessionKind::Process.is_read_only());
    }

    /// Recorded `babysit list --all-hosts --json` (0.20.0), trimmed; commands
    /// of other sessions replaced with neutral ones.
    const ALL_KINDS: &[u8] = include_bytes!("../tests/fixtures/babysit-list-all-kinds.json");

    #[test]
    fn recorded_list_has_every_kind() {
        let list = parse_list(ALL_KINDS).unwrap();
        let rows = values(session_rows(
            &list,
            RowMarks::default(),
            &Tags::default(),
            true,
        ));
        let kind_of =
            |id: &str| rows.iter().find(|r| r["id"] == id).unwrap()["session_kind"].clone();
        assert_eq!(kind_of("d632eb0a"), "deck");
        assert_eq!(kind_of("worker-2-f477e8"), "pi_rpc");
        assert_eq!(kind_of("12b9-5a135d"), "process");
        let sub = rows.iter().find(|r| r["id"] == "worker-2-f477e8").unwrap();
        assert_eq!(sub["read_only"], true);
        assert_eq!(sub["pi_rpc"], true);
        assert!(sub["namespace"].as_str().unwrap().starts_with("pi/"));
        assert!(
            sub["command"]
                .as_str()
                .unwrap()
                .starts_with("pi --mode rpc")
        );
        for k in SessionKind::ALL {
            assert!(
                rows.iter().any(|r| r["session_kind"] == k.as_str()),
                "{k:?}"
            );
        }
    }

    #[test]
    fn new_session_spec_runs_pi_in_rpc_mode() {
        let s = new_session_spec("ts://h");
        assert_eq!(s.host, "ts://h");
        let id = s.id.expect("an id of the app's own");
        assert!(
            id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "{id}"
        );
        assert_ne!(new_session_spec("ts://h").id.unwrap(), id);
        assert_eq!(s.namespace, "pi-rpc");
        assert_eq!(s.command, ["pi", "--mode", "rpc"]);
    }
}

#[cfg(test)]
mod short_id_tests {
    use super::short_id;

    #[test]
    fn short_ids_drop_pi_babysits_suffix_only() {
        assert_eq!(
            short_id("merge-babysit-app-79-80-53bfaa"),
            "merge-babysit-app-79-80"
        );
        assert_eq!(short_id("f33c-dc9b1d"), "f33c");
        // babysit's own ids and other shapes stay whole.
        assert_eq!(short_id("g7yx7wo5hymn"), "g7yx7wo5hymn");
        assert_eq!(short_id("build-final"), "build-final");
        assert_eq!(short_id("x-ABCDEF"), "x-ABCDEF");
        assert_eq!(short_id("-abcdef"), "-abcdef");
    }
}

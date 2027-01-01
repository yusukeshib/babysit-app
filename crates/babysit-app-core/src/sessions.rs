//! The session list across hosts, session kinds and new-session specs.
//!
//! Pure: the engine keeps every host's rows current ([`crate::watch`]),
//! filters them ([`crate::filter`]) and turns them into the `$.sessions`
//! data model with [`sidebar_items`], in sections by host or by type
//! ([`GroupBy`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::SessionClass;
use crate::agent::detect::shell_c;
use crate::host_labels::HostLabels;
use crate::transcript::one_line;
use crate::transport::{Activity, RunSpec, SessionInfo, SessionRef};
use crate::ui::data::const_str;

/// What a session is, from its list row: its role, the public and
/// persisted name of its class ([`SessionClass`], which decides how the
/// app opens it). A kind tells neither which agent a session runs (pi or
/// Claude: [`SessionClass::agent`], `$.session.kind_label`) nor who may
/// write to it (the class does).
///
/// Earlier versions named kinds after the agent: `deck` (a top-level pi
/// agent), `pi_rpc` (a pi agent with a parent) and `claude` (any Claude
/// session). They are still read, as [`SessionKind::parse_names`] maps
/// them.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    /// An agent's session without a parent session (pi or Claude; how the
    /// app starts sessions).
    #[serde(alias = "deck")]
    Agent,
    /// An agent's session with a parent session (e.g. a subagent
    /// pi-babysit or claude-babysit runs).
    #[serde(alias = "pi_rpc")]
    Subagent,
    /// Anything else: read-only Log and Screen views.
    Process,
}

impl SessionKind {
    pub const ALL: [SessionKind; 3] = [
        SessionKind::Agent,
        SessionKind::Subagent,
        SessionKind::Process,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            SessionKind::Agent => "agent",
            SessionKind::Subagent => "subagent",
            SessionKind::Process => "process",
        }
    }

    /// The kind named `s` (a current name only).
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// The kinds name `s` stands for: a current name, or one of earlier
    /// versions (`deck`: agent, `pi_rpc`: subagent, `claude`: agent and
    /// subagent, as a Claude session was either).
    pub fn parse_names(s: &str) -> Option<&'static [SessionKind]> {
        Some(match s {
            "agent" | "deck" => &[SessionKind::Agent],
            "subagent" | "pi_rpc" => &[SessionKind::Subagent],
            "claude" => &[SessionKind::Agent, SessionKind::Subagent],
            "process" => &[SessionKind::Process],
            _ => return None,
        })
    }
}

/// The public name of a class: an agent's session without a parent is
/// `agent`, one with a parent `subagent`, whichever agent it runs and
/// whoever may write to it.
impl From<SessionClass> for SessionKind {
    fn from(class: SessionClass) -> Self {
        match class {
            SessionClass::Agent { child: false, .. } => SessionKind::Agent,
            SessionClass::Agent { child: true, .. } => SessionKind::Subagent,
            SessionClass::Process => SessionKind::Process,
        }
    }
}

/// The kind of a list row: its class ([`crate::agent::detect`]) by its
/// public name.
pub fn classify(s: &SessionInfo) -> SessionKind {
    SessionKind::from(crate::agent::detect(s))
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

/// `babysit --host HOST run -d --no-tty --json --id ID -- pi --mode rpc`
/// (or `agent`'s command, see [`crate::agent::new_session_command`]),
/// in the home folder of `host` (see [`crate::transport::RunSpec`]), with
/// an id of the app's own ([`new_session_id`]), so a `run` whose answer
/// was lost can be repeated without starting a second session. It has no
/// parent (the app is not a babysit session, and its babysit calls drop
/// the variables of one it may have been started from), so it is a
/// top-level agent the app controls.
pub fn new_session_spec(host: &str, agent: crate::agent::AgentId) -> RunSpec {
    RunSpec {
        host: host.to_owned(),
        id: Some(new_session_id()),
        command: crate::agent::new_session_command(agent),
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

/// How the sidebar is divided into sections: one per host (the default),
/// one per type of session ([`SessionGroup`]), or none, each session under
/// its parent's row. A view setting, not a
/// filter criterion: saved beside the filter, and Reset Filter keeps it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GroupBy {
    /// A section per host, its sessions by kind, each kind newest first.
    #[default]
    Host,
    /// A section per type of session ([`SessionGroup`]), its sessions of
    /// every host newest first.
    Kind,
    /// No sections: the sessions of every host by kind, each kind newest
    /// first, each session under its parent's row on any host.
    Parent,
}

impl GroupBy {
    pub fn as_str(self) -> &'static str {
        match self {
            GroupBy::Host => "host",
            GroupBy::Kind => "kind",
            GroupBy::Parent => "parent",
        }
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// How the rows of a sidebar section are ordered: newest first (the
/// default) or by label (title, else id) alphabetically. In a host's
/// section the kinds keep their order (agents, subagents, Claude
/// sessions, processes) and the order applies within each. A view
/// setting like [`GroupBy`]: saved beside the filter, and Reset Filter
/// keeps it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SortBy {
    /// Newest first, by start time.
    #[default]
    Recent,
    /// By label (title, else id), case-insensitively A to Z.
    Label,
}

impl SortBy {
    pub fn as_str(self) -> &'static str {
        match self {
            SortBy::Recent => "recent",
            SortBy::Label => "label",
        }
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// A section of the sidebar under a `group` heading, grouped by type
/// ([`GroupBy::Kind`]): the kinds of session it holds.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SessionGroup {
    /// Agents without a parent session (agent).
    Agents,
    /// Agents with a parent session (subagent).
    Subagents,
    /// Anything else (process).
    Processes,
}

impl SessionGroup {
    /// The types of session, in the sidebar's order (grouped by type).
    pub const KINDS: [SessionGroup; 3] = [
        SessionGroup::Agents,
        SessionGroup::Subagents,
        SessionGroup::Processes,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            SessionGroup::Agents => "agents",
            SessionGroup::Subagents => "subagents",
            SessionGroup::Processes => "processes",
        }
    }

    /// Every group's name, for messages.
    pub const NAMES: &str = "agents, subagents, processes";

    pub fn parse(s: &str) -> Option<Self> {
        Self::KINDS.into_iter().find(|g| g.as_str() == s)
    }

    /// The section's heading.
    pub fn label(self) -> &'static str {
        match self {
            SessionGroup::Agents => "Agents",
            SessionGroup::Subagents => "Subagents",
            SessionGroup::Processes => "Processes",
        }
    }

    /// The section a session of `kind` is in.
    pub fn of(kind: SessionKind) -> Self {
        match kind {
            SessionKind::Agent => SessionGroup::Agents,
            SessionKind::Subagent => SessionGroup::Subagents,
            SessionKind::Process => SessionGroup::Processes,
        }
    }
}

const_str!(HostRowKind = "host");
const_str!(GroupRowKind = "group");
const_str!(SessionRowKind = "session");
const_str!(SpaceRowKind = "space");

/// A row of `$.sessions`; `kind` picks the component.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum SidebarItem<'a> {
    Host(HostRow<'a>),
    Group(GroupRow<'a>),
    Session(SessionRow<'a>),
    Space(SpaceRow),
}

/// A section of chosen sessions at the top of the list, as the window's
/// plugins name them (`SessionGroups` of the UI). It has a heading also
/// without sessions. A session is in the first group that names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListGroup {
    /// Unique among the groups.
    pub id: String,
    pub title: String,
    /// Whether it is closed; `None`: as `toggle_group` left it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapsed: Option<bool>,
    /// Its sessions, also those babysit does not list now. They show
    /// whatever the filter shows.
    pub sessions: Vec<SessionRef>,
    /// The sessions that its sessions started, of those the filter shows,
    /// come with them, each under its parent, unless a group names them too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nested: bool,
}

/// A group ([`ListGroup`]) and the rows of its sessions babysit lists.
#[derive(Debug, Clone)]
pub struct GroupRows<'a> {
    pub group: &'a ListGroup,
    pub rows: Vec<&'a SessionInfo>,
}

/// How far up [`placed`] looks for a parent that a group names (parents
/// can make a loop).
const MAX_ANCESTORS: usize = 64;

/// The index in `groups` of the group each session of `list` is in (`None`:
/// in none): the first one that names it, else that of its nearest parent
/// that one names, when that is `nested`.
pub(crate) fn placed<'a>(
    list: impl IntoIterator<Item = &'a SessionInfo>,
    groups: &[ListGroup],
) -> Vec<Option<usize>> {
    let list: Vec<&SessionInfo> = list.into_iter().collect();
    let mut named: HashMap<(&str, &str), usize> = HashMap::new();
    for (i, g) in groups.iter().enumerate() {
        for s in &g.sessions {
            named.entry((&s.host, &s.id)).or_insert(i);
        }
    }
    if named.is_empty() {
        return vec![None; list.len()];
    }
    let mut on_host: HashMap<(&str, &str), usize> = HashMap::new();
    let mut by_id: HashMap<&str, usize> = HashMap::new();
    if groups.iter().any(|g| g.nested) {
        for (i, s) in list.iter().enumerate() {
            on_host.insert((&s.host, &s.id), i);
            by_id.entry(&s.id).or_insert(i);
        }
    }
    let of = |s: &SessionInfo| named.get(&(s.host.as_str(), s.id.as_str())).copied();
    list.iter()
        .map(|s| {
            if let Some(i) = of(s) {
                return Some(i);
            }
            let mut up = *s;
            for _ in 0..MAX_ANCESTORS {
                let parent = up.parent.as_deref()?;
                let at = on_host
                    .get(&(up.host.as_str(), parent))
                    .or_else(|| by_id.get(parent))?;
                up = list[*at];
                if let Some(i) = of(up) {
                    return groups[i].nested.then_some(i);
                }
            }
            None
        })
        .collect()
}

/// The gap above a section without a heading (grouped by parent, below
/// the plugins' groups), where a heading would leave one.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SpaceRow {
    /// `space:<n>`, `n` counting the sidebar's items before it.
    key: String,
    kind: SpaceRowKind,
}

/// The heading of a section of sessions of one type, when the sidebar is
/// grouped by type ([`GroupBy::Kind`]), or of a group plugins made.
#[derive(Debug, Serialize, JsonSchema)]
pub struct GroupRow<'a> {
    /// `group:<group>`.
    key: String,
    kind: GroupRowKind,
    /// agents (agent), subagents (subagent) or processes (process), or the
    /// id of a group of `SessionGroups` or `SessionGroup`.
    group: &'a str,
    /// `Agents`, `Subagents` or `Processes`, or the group's title.
    label: &'a str,
    /// The first section of the list (no section above it).
    first: bool,
    /// The section is closed (its sessions are left out).
    collapsed: bool,
    /// The section's sessions that pass the filter, and whether there
    /// are none.
    count: usize,
    empty: bool,
}

/// The heading of a host's section.
#[derive(Debug, Serialize, JsonSchema)]
pub struct HostRow<'a> {
    /// `host:<host>`.
    key: String,
    kind: HostRowKind,
    host: &'a str,
    /// How the app names the host: `custom_label`, else `name`.
    label: String,
    /// The host's own name (`This Mac`, node name, ...).
    name: String,
    /// The host's label (`babysit host-label`), null without one.
    custom_label: Option<String>,
    /// The host is `local`.
    local: bool,
    /// The first section of the list (no section above it).
    first: bool,
    /// The section is closed (its sessions are left out).
    collapsed: bool,
    /// The host's sessions that pass the filter, and whether there
    /// are none.
    count: usize,
    empty: bool,
    /// The host's list is followed now (its stream works).
    connected: bool,
    /// Neither followed nor failed: its stream is being made (at start,
    /// or again after it ended, until it has been down long enough to
    /// count as failed).
    connecting: bool,
    /// The host's list is not followed now (its watch failed: the host
    /// is asleep, off the tailnet, or its babysit failed), and why
    /// (`offline` when `babysit hosts` reports it offline: it is not
    /// dialed then).
    offline: bool,
    error: Option<&'a str>,
    /// The host is hidden (`hide_host`, Hide While Offline): its section
    /// shows only while its list is followed (`show_host` shows it
    /// again).
    hidden: bool,
    /// `hide_host` applies: the host is not `local` and not hidden.
    can_hide: bool,
}

/// What each host's section header shows of it: its names and the state
/// of its list.
#[derive(Debug, Clone, Copy)]
pub struct HostStates<'a> {
    /// The hosts' labels.
    pub labels: &'a HostLabels,
    /// Why each host whose list is not followed failed.
    pub errors: &'a BTreeMap<String, String>,
    /// The hosts whose list is followed now.
    pub connected: &'a std::collections::BTreeSet<String>,
    /// The hidden hosts (`hide_host`).
    pub hidden: &'a [String],
}

/// A session.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SessionRow<'a> {
    /// `host/id`.
    key: String,
    kind: SessionRowKind,
    /// Nesting under parent rows when grouped by parent; zero at the top
    /// level and when grouped by host or type.
    depth: usize,
    /// agent (an agent's session without a parent), subagent (one with a
    /// parent) or process (anything else).
    session_kind: SessionKind,
    /// One flag per kind.
    agent: bool,
    subagent: bool,
    process: bool,
    /// The app only reads this session (it controls neither a session of
    /// an agent behind a wrapper nor one it cannot write to).
    read_only: bool,
    host: &'a str,
    /// The host as the app names it (see `$.host_items`).
    host_label: String,
    id: &'a str,
    /// Human-readable title (babysit 0.22.0 `run --title` / `babysit
    /// title`), null without one.
    title: Option<&'a str>,
    /// The title, else the id.
    label: &'a str,
    /// The command line on one line (an exec wrapper is left out).
    command: String,
    /// Working directory, when babysit reports one (0.20.0 does not).
    cwd: Option<&'a str>,
    /// babysit state: running, exited, killed, ...
    state: &'a str,
    running: bool,
    /// What the session's own program last reported it is doing (babysit's
    /// `activity`: pi-babysit sets it for pi, any program can): busy or
    /// idle, null when it never reported one, cleared it, or the babysit
    /// does not have it.
    activity: Option<Activity>,
    /// The session runs and its activity is busy.
    busy: bool,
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
    /// The id of the group of `SessionGroups` or `SessionGroup` it is
    /// listed in (the `group` of that heading's item), null in none.
    group: Option<&'a str>,
    /// The row's section holds sessions of more than one host (grouped
    /// by type or by parent, and a group of `SessionGroups`): the row names its host
    /// (`host_label`).
    mixed_hosts: bool,
    /// An extension dialog in it waits for the user's answer: in the open
    /// session while it is connected (`$.session.needs_attention`), or in
    /// a running session that was left with one waiting, until it times
    /// out or, opened again, the session shows its dialogs. The session
    /// list does not say
    /// whether a session waits, so a dialog asked in a session the app has
    /// not opened since, or answered by another client, does not show.
    needs_attention: bool,
    /// The session as another host names it, as one line of JSON to
    /// hand to an agent there: `{"host": …, "id": …, "title": …}`
    /// (`title` only when it has one). `local` is this machine's tailnet
    /// host (`ts://<name>`); null for a local session until babysit has
    /// told that name (no serve, or not on the tailnet). An SSH
    /// destination stays as this machine names it.
    info: Option<String>,
    /// The babysit list row as is. Only when the UI reads it
    /// (see plugins.md).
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
/// `needs_attention`; and this machine's tailnet host (`this_host`, `ts://<name>`), which
/// names `local` in a row's `info`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RowMarks<'r> {
    pub selected: Option<&'r SessionRef>,
    pub stop_pending: Option<&'r SessionRef>,
    pub attention: &'r [SessionRef],
    pub this_host: Option<&'r str>,
}

/// The `$.sessions` rows of `list`: agents first, then subagents, then
/// processes, each group newest first. `selected` marks the open session, `stop_pending` the session
/// whose Stop waits for its confirmation, `attention` those that
/// `needs_attention`; `labels` names their hosts, and with `with_raw`
/// each row has `raw` (the babysit row; large, so only when a plugin
/// reads it, see [`crate::ui::DataUses`]).
pub fn session_rows<'a>(
    list: impl IntoIterator<Item = &'a SessionInfo>,
    marks: RowMarks<'a>,
    labels: &HostLabels,
    with_raw: bool,
) -> Vec<SessionRow<'a>> {
    sorted(list, GroupBy::Host, SortBy::Recent)
        .into_iter()
        .map(|(class, s)| session_row(class, s, 0, false, None, marks, labels, with_raw))
        .collect()
}

/// A row of `$.all_sessions`: every session babysit lists.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AnySessionRow<'a> {
    #[serde(flatten)]
    row: SessionRow<'a>,
    /// It passes the filter (`$.filter`).
    shown: bool,
}

/// The `$.all_sessions` rows of `list`, in the order chosen; `shown` are
/// those that pass the filter, `group` the group each is in.
pub fn all_rows<'a>(
    list: impl IntoIterator<Item = &'a SessionInfo>,
    shown: &[&SessionInfo],
    group: impl Fn(&SessionInfo) -> Option<&'a str>,
    layout: Sections<'_>,
    marks: RowMarks<'a>,
    labels: &HostLabels,
    with_raw: bool,
) -> Vec<AnySessionRow<'a>> {
    let shown: std::collections::HashSet<(&str, &str)> = shown
        .iter()
        .map(|s| (s.host.as_str(), s.id.as_str()))
        .collect();
    sorted(list, layout.group_by, layout.sort_by)
        .into_iter()
        .map(|(class, s)| {
            let shown = shown.contains(&(s.host.as_str(), s.id.as_str()));
            all_row(class, s, shown, group(s), marks, labels, with_raw)
        })
        .collect()
}

/// One row of [`all_rows`].
pub(crate) fn all_row<'a>(
    class: SessionClass,
    s: &'a SessionInfo,
    shown: bool,
    group: Option<&'a str>,
    marks: RowMarks<'a>,
    labels: &HostLabels,
    with_raw: bool,
) -> AnySessionRow<'a> {
    AnySessionRow {
        shown,
        row: session_row(class, s, 0, true, group, marks, labels, with_raw),
    }
}

/// The row of `s` (of class `class`, nested `depth` levels, in a section
/// of sessions of more than one host when `mixed_hosts`, which is `group`'s
/// when a plugin made it); see [`session_rows`].
#[allow(clippy::too_many_arguments)]
fn session_row<'a>(
    class: SessionClass,
    s: &'a SessionInfo,
    depth: usize,
    mixed_hosts: bool,
    group: Option<&'a str>,
    marks: RowMarks<'a>,
    labels: &HostLabels,
    with_raw: bool,
) -> SessionRow<'a> {
    let RowMarks {
        selected,
        stop_pending,
        attention,
        this_host,
    } = marks;
    let kind = SessionKind::from(class);
    let is = |r: Option<&SessionRef>| r.is_some_and(|r| r.host == s.host && r.id == s.id);
    let is_selected = is(selected);
    let pending = is(stop_pending);
    SessionRow {
        key: format!("{}/{}", s.host, s.id),
        kind: SessionRowKind,
        depth,
        session_kind: kind,
        agent: kind == SessionKind::Agent,
        subagent: kind == SessionKind::Subagent,
        process: kind == SessionKind::Process,
        read_only: !class.controlled(),
        host: &s.host,
        host_label: labels.label(&s.host),
        id: &s.id,
        title: s.title.as_deref(),
        label: s.title.as_deref().unwrap_or(&s.id),
        command: one_line(&command_text(&s.cmd), 60),
        cwd: s.cwd.as_deref(),
        state: &s.state,
        running: s.is_running(),
        activity: s.activity,
        busy: s.is_running() && s.activity == Some(Activity::Busy),
        // Ended on its own with a non-zero status (not stopped by
        // someone).
        failed: !s.is_running() && s.state != "killed" && s.exit_code.is_some_and(|c| c != 0),
        can_stop: s.is_running() && !pending,
        stop_pending: pending,
        exit_code: s.exit_code,
        started_at: s.started_at.as_deref(),
        started: s.started_at.as_deref().map(short_time),
        selected: is_selected,
        group,
        mixed_hosts,
        needs_attention: s.is_running() && attention.iter().any(|a| is(Some(a))),
        info: session_info(s, this_host),
        raw: with_raw.then_some(&s.raw),
    }
}

/// `list` in the order of a section's rows, with each row's class. In a
/// host's section ([`GroupBy::Host`]) and grouped by parent
/// ([`GroupBy::Parent`]): agents first, then subagents,
/// then processes, each group in `sort_by` order. In a type's ([`GroupBy::Kind`]): in `sort_by`
/// order, whatever their kind and host.
fn sorted<'a>(
    list: impl IntoIterator<Item = &'a SessionInfo>,
    group_by: GroupBy,
    sort_by: SortBy,
) -> Vec<(SessionClass, &'a SessionInfo)> {
    let mut rows: Vec<OrderedRow<&SessionInfo>> = list
        .into_iter()
        .map(|s| OrderedRow::new(s, sort_by))
        .collect();
    rows.sort_by(|a, b| a.order(b, group_by));
    rows.into_iter().map(|r| (r.class, r.session)).collect()
}

/// A session with what its place in the list comes from.
#[derive(Debug)]
pub(crate) struct OrderedRow<S> {
    pub(crate) class: SessionClass,
    /// What it is sorted by first, when that is its label.
    label: Option<String>,
    pub(crate) session: S,
}

impl<S: std::ops::Deref<Target = SessionInfo>> OrderedRow<S> {
    fn new(session: S, sort_by: SortBy) -> Self {
        let label = || session.title.as_deref().unwrap_or(&session.id);
        Self {
            class: crate::agent::detect(&session),
            label: (sort_by == SortBy::Label).then(|| label().to_lowercase()),
            session,
        }
    }

    /// Kinds in their order (agent, subagent, process) in a host's section;
    /// then by label (case-insensitively) when so sorted; then RFC 3339 UTC
    /// timestamps sort as strings, and rows without one go last.
    fn order(&self, other: &Self, group_by: GroupBy) -> std::cmp::Ordering {
        let by_kind = match group_by {
            GroupBy::Host | GroupBy::Parent => {
                SessionKind::from(self.class).cmp(&SessionKind::from(other.class))
            }
            GroupBy::Kind => std::cmp::Ordering::Equal,
        };
        let (a, b) = (&*self.session, &*other.session);
        by_kind
            .then_with(|| self.label.cmp(&other.label))
            .then_with(|| b.started_at.cmp(&a.started_at))
            .then_with(|| a.host.cmp(&b.host))
            .then_with(|| a.id.cmp(&b.id))
    }
}

/// Every session in the order of `$.all_sessions`, kept as the list
/// changes: only new rows are classified and find their place.
#[derive(Debug, Default)]
pub(crate) struct AllOrder {
    /// The list's revision and how it is sorted.
    of: Option<(u64, GroupBy, SortBy)>,
    rows: Vec<OrderedRow<Arc<SessionInfo>>>,
    /// How many rows were classified so far.
    #[cfg(test)]
    pub(crate) classified: usize,
}

impl AllOrder {
    /// Makes it that of `list`, at its revision `rev`. Returns the rows
    /// that left: until they are dropped, no new row has their address.
    pub(crate) fn update(
        &mut self,
        list: &[Arc<SessionInfo>],
        rev: u64,
        group_by: GroupBy,
        sort_by: SortBy,
    ) -> Vec<Arc<SessionInfo>> {
        let of = Some((rev, group_by, sort_by));
        if self.of == of {
            return Vec::new();
        }
        if self
            .of
            .is_some_and(|(_, g, s)| (g, s) != (group_by, sort_by))
        {
            self.rows.clear();
        }
        self.of = of;
        let listed: HashSet<*const SessionInfo> = list.iter().map(Arc::as_ptr).collect();
        let known: HashSet<*const SessionInfo> =
            self.rows.iter().map(|r| Arc::as_ptr(&r.session)).collect();
        let (stay, gone) = std::mem::take(&mut self.rows)
            .into_iter()
            .partition::<Vec<_>, _>(|r| listed.contains(&Arc::as_ptr(&r.session)));
        self.rows = stay;
        let sorted = self.rows.len();
        self.rows.extend(
            list.iter()
                .filter(|s| !known.contains(&Arc::as_ptr(s)))
                .map(|s| OrderedRow::new(s.clone(), sort_by)),
        );
        #[cfg(test)]
        {
            self.classified += self.rows.len() - sorted;
        }
        if self.rows.len() > sorted {
            // The rows that stayed are one sorted run.
            self.rows.sort_by(|a, b| a.order(b, group_by));
        }
        gone.into_iter().map(|r| r.session).collect()
    }

    pub(crate) fn rows(&self) -> &[OrderedRow<Arc<SessionInfo>>] {
        &self.rows
    }
}

/// What plugins say of a session of the list (`SessionFilter`,
/// `SessionOrder` and `SessionGroup` of the UI), instead of the filter and
/// the order chosen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Eq)]
#[serde(deny_unknown_fields)]
pub struct SessionRule {
    pub host: String,
    pub id: String,
    /// Whether the list shows it.
    pub shown: bool,
    /// Its place among the sessions of its section; those without one come
    /// after, in the order chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<u32>,
    /// The id of its group of [`ListRules::groups`]; without one it is in
    /// the section the grouping chosen puts it in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

/// A section plugins made.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Eq)]
#[serde(deny_unknown_fields)]
pub struct RuleGroup {
    pub id: String,
    pub title: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, Eq)]
#[serde(deny_unknown_fields)]
pub struct ListRules {
    pub sessions: Vec<SessionRule>,
    /// In the order they show, below those of [`ListGroup`].
    pub groups: Vec<RuleGroup>,
    #[serde(skip)]
    by_session: HashMap<SessionRef, usize>,
}

impl ListRules {
    pub fn new(sessions: Vec<SessionRule>, groups: Vec<RuleGroup>) -> Self {
        let mut this = Self {
            sessions,
            groups,
            by_session: HashMap::new(),
        };
        this.index();
        this
    }

    /// Makes [`Self::rule`] find the rules (they came as JSON).
    pub fn index(&mut self) {
        let all = self.sessions.iter().enumerate();
        self.by_session = all
            .map(|(i, r)| (SessionRef::new(r.host.clone(), r.id.clone()), i))
            .collect();
    }

    pub fn rule(&self, s: &SessionInfo) -> Option<&SessionRule> {
        let of = SessionRef::new(s.host.clone(), s.id.clone());
        self.by_session.get(&of).map(|i| &self.sessions[*i])
    }

    pub(crate) fn group(&self, s: &SessionInfo) -> Option<&str> {
        let id = self.rule(s)?.group.as_deref()?;
        self.groups.iter().any(|g| g.id == id).then_some(id)
    }
}

/// How the sidebar is divided into sections, below the groups the plugins
/// name (see [`sidebar_items`]).
#[derive(Debug, Clone, Copy)]
pub struct Sections<'s> {
    /// A section per host, or per type of session.
    pub group_by: GroupBy,
    /// How each section's rows are ordered.
    pub sort_by: SortBy,
    /// The hosts whose section is closed ([`GroupBy::Host`]).
    pub collapsed_hosts: &'s [String],
    /// The types whose section is closed ([`GroupBy::Kind`]), by
    /// [`SessionGroup::as_str`].
    pub collapsed_groups: &'s [String],
    /// The kinds the filter shows: a type's section shows when it holds
    /// one of them ([`GroupBy::Kind`]).
    pub kinds: &'s [SessionKind],
    /// What the window's plugins say of the sessions.
    pub rules: Option<&'s ListRules>,
}

/// What a section is of.
enum Heading<'a> {
    Host(&'a String),
    Group(SessionGroup),
    /// One the plugins made: its id and title, and whether it names its
    /// sessions ([`ListGroup`]).
    Own(&'a str, &'a str, bool),
}

/// A section of the sidebar: its heading (none grouped by parent),
/// whether it is closed, and its rows in order (also those of a closed
/// section, which it counts).
struct Section<'a> {
    heading: Option<Heading<'a>>,
    collapsed: bool,
    rows: Vec<Entry<'a>>,
}

/// A row of a [`Section`]: a session of class `class`, nested `depth`
/// levels.
struct Entry<'a> {
    class: SessionClass,
    session: &'a SessionInfo,
    depth: usize,
}

impl<'a> Entry<'a> {
    /// A session's row at the top level.
    fn top((class, session): (SessionClass, &'a SessionInfo)) -> Self {
        Entry {
            class,
            session,
            depth: 0,
        }
    }

    /// `rows`, each under its parent ([`by_parent`]).
    fn nested(rows: Vec<(SessionClass, &'a SessionInfo)>) -> Vec<Self> {
        by_parent(rows)
            .into_iter()
            .map(|(class, session, depth)| Entry {
                class,
                session,
                depth,
            })
            .collect()
    }
}

/// `rows` (in [`sorted`] order) with each session under the row of its
/// parent, one level deeper, and a row's children in that order too. The
/// parent is the row with the session's `parent` id on its own host, else
/// the first such row on another host. A session whose parent is no row
/// here is top-level.
fn by_parent(rows: Vec<(SessionClass, &SessionInfo)>) -> Vec<(SessionClass, &SessionInfo, usize)> {
    let mut on_host = HashMap::new();
    let mut by_id = HashMap::new();
    for (i, (_, s)) in rows.iter().enumerate() {
        on_host.insert((s.host.as_str(), s.id.as_str()), i);
        by_id.entry(s.id.as_str()).or_insert(i);
    }
    let mut children: HashMap<usize, Vec<usize>> =
        (0..rows.len()).map(|i| (i, Vec::new())).collect();
    let mut stack = Vec::with_capacity(rows.len());
    // Push roots and siblings in reverse so the stack yields them in sorted order.
    for (i, (_, s)) in rows.iter().enumerate().rev() {
        let parent = s
            .parent
            .as_deref()
            .and_then(|p| on_host.get(&(s.host.as_str(), p)).or_else(|| by_id.get(p)));
        match parent.and_then(|p| children.get_mut(p)) {
            Some(siblings) => siblings.push(i),
            None => stack.push((i, 0)),
        }
    }
    let mut out = Vec::with_capacity(rows.len());
    while let Some((i, depth)) = stack.pop() {
        let (class, s) = rows[i];
        out.push((class, s, depth));
        if let Some(indices) = children.remove(&i) {
            stack.extend(indices.into_iter().map(|child| (child, depth + 1)));
        }
    }
    // A parent cycle has no root. Show it and its descendants as flat rows.
    if !children.is_empty() {
        out.extend(
            rows.into_iter()
                .enumerate()
                .filter(|(i, _)| children.contains_key(i))
                .map(|(_, (class, s))| (class, s, 0)),
        );
    }
    out
}

/// The sidebar's sections, in order: the groups of `named`, each with its
/// sessions (whatever the filter shows, in `sort_by` order, under their
/// parents when it is `nested`), also those with none; then those plugins
/// made by rule ([`ListRules::groups`]); then one per host of `hosts` with
/// its sessions of `shown`, one per type of session
/// ([`SessionGroup::KINDS`] order) that holds a kind the filter shows,
/// with its sessions of `shown` on `hosts`, or one without a heading with
/// the sessions of `shown` on `hosts`, each under its parent's row
/// ([`by_parent`]). A session is in the first of these that has it: one
/// that `named` has is not in a group by rule, and one that either has is
/// not in its own section. A rule that gives the id of a group of `named`
/// puts the session there.
fn sections<'a>(
    shown: &[&'a SessionInfo],
    named: &[GroupRows<'a>],
    hosts: &'a [String],
    sections: Sections<'a>,
) -> Vec<Section<'a>> {
    let rules = sections.rules;
    let sorted = |list: Vec<&'a SessionInfo>, group_by| {
        let mut rows = sorted(list, group_by, sections.sort_by);
        if let Some(rules) = rules {
            // Stable: the others stay in the order chosen.
            rows.sort_by_cached_key(|(_, s)| {
                rules.rule(s).and_then(|r| r.order).unwrap_or(u32::MAX)
            });
        }
        rows
    };
    let closed = |id: &str| sections.collapsed_groups.iter().any(|c| c == id);
    let taken: HashSet<(&str, &str)> = named
        .iter()
        .flat_map(|g| &g.rows)
        .map(|s| (s.host.as_str(), s.id.as_str()))
        .collect();
    let left = shown
        .iter()
        .copied()
        .filter(|s| !taken.contains(&(s.host.as_str(), s.id.as_str())));
    // The sessions of each group by rule, and the rest.
    let mut by_rule: HashMap<&str, Vec<&SessionInfo>> = HashMap::new();
    let mut shown: Vec<&SessionInfo> = Vec::new();
    for s in left {
        match rules.and_then(|r| r.group(s)) {
            Some(id) => by_rule.entry(id).or_default().push(s),
            None => shown.push(s),
        }
    }
    let mut own: Vec<Section<'a>> = Vec::new();
    for g in named {
        let mut rows = g.rows.clone();
        rows.extend(by_rule.remove(g.group.id.as_str()).unwrap_or_default());
        let rows = sorted(rows, GroupBy::Kind);
        own.push(Section {
            heading: Some(Heading::Own(&g.group.id, &g.group.title, true)),
            collapsed: g.group.collapsed.unwrap_or_else(|| closed(&g.group.id)),
            rows: if g.group.nested {
                Entry::nested(rows)
            } else {
                rows.into_iter().map(Entry::top).collect()
            },
        });
    }
    for group in rules.map_or(&[][..], |r| &r.groups[..]) {
        if named.iter().any(|g| g.group.id == group.id) {
            continue;
        }
        let rows = by_rule.remove(group.id.as_str()).unwrap_or_default();
        own.push(Section {
            heading: Some(Heading::Own(&group.id, &group.title, false)),
            collapsed: closed(&group.id),
            rows: sorted(rows, GroupBy::Kind)
                .into_iter()
                .map(Entry::top)
                .collect(),
        });
    }
    let rest = match sections.group_by {
        GroupBy::Host => hosts
            .iter()
            .map(|host| Section {
                heading: Some(Heading::Host(host)),
                collapsed: sections.collapsed_hosts.contains(host),
                rows: sorted(
                    shown.iter().copied().filter(|s| &s.host == host).collect(),
                    GroupBy::Host,
                )
                .into_iter()
                .map(Entry::top)
                .collect(),
            })
            .collect(),
        GroupBy::Kind => {
            let on_hosts: Vec<(SessionClass, &SessionInfo)> = sorted(
                shown
                    .iter()
                    .copied()
                    .filter(|s| hosts.contains(&s.host))
                    .collect(),
                GroupBy::Kind,
            );
            SessionGroup::KINDS
                .into_iter()
                .filter(|g| sections.kinds.iter().any(|k| SessionGroup::of(*k) == *g))
                .map(|group| Section {
                    heading: Some(Heading::Group(group)),
                    collapsed: sections
                        .collapsed_groups
                        .iter()
                        .any(|c| c == group.as_str()),
                    rows: on_hosts
                        .iter()
                        .filter(|(class, _)| SessionGroup::of(SessionKind::from(*class)) == group)
                        .map(|&row| Entry::top(row))
                        .collect(),
                })
                .collect()
        }
        GroupBy::Parent => vec![Section {
            heading: None,
            collapsed: false,
            rows: Entry::nested(sorted(
                shown
                    .iter()
                    .copied()
                    .filter(|s| hosts.contains(&s.host))
                    .collect(),
                GroupBy::Parent,
            )),
        }],
    };
    own.into_iter().chain(rest).collect()
}

/// The sessions of the sidebar's rows, in its order (see
/// [`sidebar_items`]): those of the sections of `shown` on `hosts` and of
/// `named` that are not closed.
pub fn sidebar_sessions(
    shown: &[&SessionInfo],
    named: &[GroupRows<'_>],
    hosts: &[String],
    layout: Sections<'_>,
) -> Vec<SessionRef> {
    sections(shown, named, hosts, layout)
        .into_iter()
        .filter(|s| !s.collapsed)
        .flat_map(|s| s.rows)
        .map(|r| SessionRef::new(r.session.host.clone(), r.session.id.clone()))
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
    /// agent, subagent or process.
    session_kind: SessionKind,
    /// One flag per kind.
    agent: bool,
    subagent: bool,
    process: bool,
    /// The title (pi-babysit sets the tool call's description), else the
    /// command on one line.
    label: String,
    /// The host as the app names it (see `$.host_items`), only when it is
    /// not the open session's host.
    host_label: Option<String>,
    /// RFC 3339 start time.
    started_at: Option<&'a str>,
    /// How long it has run: `45s`, `3m 05s`, `2h 07m` (empty without a
    /// start time).
    duration: String,
    /// `duration` in seconds; null without a start time.
    duration_secs: Option<u64>,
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

/// The `$.children` rows: the running sessions in `list` whose `parent` is
/// `open`'s id (on any host; ids are global), oldest first, their hosts
/// named as `labels` says. `now`: seconds since the epoch.
pub fn child_rows<'a>(
    list: impl IntoIterator<Item = &'a SessionInfo>,
    open: &SessionRef,
    labels: &HostLabels,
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
            let secs = s
                .started_at
                .as_deref()
                .and_then(epoch_secs)
                .map(|t| now.saturating_sub(t));
            ChildRow {
                key: format!("{}/{}", s.host, s.id),
                host: &s.host,
                id: &s.id,
                short_id: short_id(&s.id),
                session_kind: kind,
                agent: kind == SessionKind::Agent,
                subagent: kind == SessionKind::Subagent,
                process: kind == SessionKind::Process,
                label: match &s.title {
                    Some(t) => one_line(t, 120),
                    None => one_line(&command_text(&s.cmd), 120),
                },
                host_label: (s.host != open.host).then(|| labels.label(&s.host)),
                started_at: s.started_at.as_deref(),
                duration: secs.map(duration_text).unwrap_or_default(),
                duration_secs: secs,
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

/// A host's own name: `This Mac` for `local`, the node name for
/// `ts://<name>`, else the SSH destination. The app shows the host's label
/// instead, when it has one ([`HostLabels::label`]); messages about what
/// failed on a host name it by its own name.
pub fn host_name(host: &str) -> String {
    match host {
        "local" => "This Mac".to_owned(),
        h => h.strip_prefix("ts://").unwrap_or(h).to_owned(),
    }
}

/// The sidebar (`$.sessions`): its sections in order (see [`Sections`]),
/// each a heading followed by its sessions unless it is closed.
///
/// Grouped by host, a `host` item per host in `hosts` order (named as
/// `states.labels` says), then its sessions of `shown`. Grouped by type, a
/// `group` item per type of session that holds a kind the filter shows
/// (`layout.kinds`; it shows also while it has no session), then its
/// sessions of `shown` on `hosts`, newest first. Grouped by parent, no
/// heading, and the sessions of `shown` on `hosts`, each under its
/// parent's row with its `depth` ([`by_parent`]); below other sections, a
/// `space` item first.
///
/// Above them all, a `group` item per group of `named` (also an empty one)
/// followed by its sessions, whatever the filter shows, then one per group
/// plugins made by rule (`layout.rules`): a session in either is not in
/// its own section.
///
/// Session items are the rows of [`session_rows`].
pub fn sidebar_items<'a>(
    shown: &[&'a SessionInfo],
    named: &[GroupRows<'a>],
    hosts: &'a [String],
    layout: Sections<'a>,
    states: HostStates<'a>,
    marks: RowMarks<'a>,
    with_raw: bool,
) -> Vec<SidebarItem<'a>> {
    let mut out = Vec::new();
    for section in sections(shown, named, hosts, layout) {
        let Section {
            heading,
            collapsed,
            rows,
        } = section;
        let count = rows.len();
        let first = out.is_empty();
        let (group, any_host) = match heading {
            Some(Heading::Own(id, _, named)) => (Some(id), named),
            _ => (None, false),
        };
        if heading.is_none() && !first && !rows.is_empty() {
            out.push(SidebarItem::Space(SpaceRow {
                key: format!("space:{}", out.len()),
                kind: SpaceRowKind,
            }));
        }
        let group_row = |group: &'a str, label: &'a str| {
            SidebarItem::Group(GroupRow {
                key: format!("group:{group}"),
                kind: GroupRowKind,
                group,
                label,
                first,
                collapsed,
                count,
                empty: count == 0,
            })
        };
        out.extend(heading.map(|heading| match heading {
            Heading::Host(host) => {
                let names = states.labels.item(host);
                SidebarItem::Host(HostRow {
                    key: format!("host:{host}"),
                    kind: HostRowKind,
                    host,
                    label: names.label,
                    name: names.name,
                    custom_label: names.custom_label,
                    local: host == "local",
                    first,
                    collapsed,
                    count,
                    empty: count == 0,
                    connected: states.connected.contains(host),
                    connecting: !states.connected.contains(host)
                        && !states.errors.contains_key(host),
                    offline: states.errors.contains_key(host),
                    error: states.errors.get(host).map(String::as_str),
                    hidden: states.hidden.contains(host),
                    can_hide: host != "local" && !states.hidden.contains(host),
                })
            }
            Heading::Group(group) => group_row(group.as_str(), group.label()),
            Heading::Own(id, title, _) => group_row(id, title),
        }));
        if !collapsed {
            out.extend(rows.into_iter().map(|r| {
                let mixed_hosts = any_host || layout.group_by != GroupBy::Host;
                SidebarItem::Session(session_row(
                    r.class,
                    r.session,
                    r.depth,
                    mixed_hosts,
                    group,
                    marks,
                    states.labels,
                    with_raw,
                ))
            }));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Access, AgentId};
    use crate::pi::detect::is_pi_rpc_command;
    use crate::transport::parse_list;
    use serde_json::json;

    /// Sections by host, those of `collapsed` closed.
    fn by_host(collapsed: &[String]) -> Sections<'_> {
        Sections {
            group_by: GroupBy::Host,
            sort_by: SortBy::Recent,
            collapsed_hosts: collapsed,
            collapsed_groups: &[],
            kinds: &SessionKind::ALL,
            rules: None,
        }
    }

    /// A nested group `id` (titled `Name <id>`) naming `rows`.
    fn group(id: &str, rows: &[&SessionInfo]) -> ListGroup {
        ListGroup {
            id: id.to_owned(),
            title: format!("Name {id}"),
            collapsed: None,
            sessions: rows
                .iter()
                .map(|s| SessionRef::new(s.host.clone(), s.id.clone()))
                .collect(),
            nested: true,
        }
    }

    /// The rows of `list` that each group has.
    fn group_rows<'a>(list: &[&'a SessionInfo], groups: &'a [ListGroup]) -> Vec<GroupRows<'a>> {
        let of = placed(list.iter().copied(), groups);
        let rows = |i| {
            let all = list.iter().zip(&of);
            all.filter(move |(_, g)| **g == Some(i)).map(|(s, _)| *s)
        };
        let groups = groups.iter().enumerate();
        groups
            .map(|(i, group)| GroupRows {
                group,
                rows: rows(i).collect(),
            })
            .collect()
    }

    fn values<T: Serialize>(rows: Vec<T>) -> Vec<Value> {
        rows.iter()
            .map(|r| serde_json::to_value(r).unwrap())
            .collect()
    }

    #[test]
    fn rules_order_and_group_the_rows() {
        let list = parse_list(
            br#"[
            {"id":"a","host":"local","state":"running","started_at":"2026-12-10T18:00:00Z"},
            {"id":"b","host":"local","state":"running","started_at":"2026-12-10T17:00:00Z"},
            {"id":"c","host":"local","state":"running","started_at":"2026-12-10T19:00:00Z"}
        ]"#,
        )
        .unwrap();
        let shown: Vec<&SessionInfo> = list.iter().collect();
        let hosts = vec!["local".to_owned()];
        let rule = |id: &str, order, group: Option<&str>| SessionRule {
            host: "local".into(),
            id: id.into(),
            shown: true,
            order,
            group: group.map(Into::into),
        };
        let group = RuleGroup {
            id: "g".into(),
            title: "Mine".into(),
        };
        let rules = ListRules::new(
            vec![
                rule("a", None, None),
                rule("b", Some(0), None),
                rule("c", None, Some("g")),
            ],
            vec![group],
        );
        for (closed, want) in [
            (
                vec![],
                vec!["group:g", "local/c", "host:local", "local/b", "local/a"],
            ),
            (
                vec!["g".to_owned()],
                vec!["group:g", "host:local", "local/b", "local/a"],
            ),
        ] {
            let layout = Sections {
                rules: Some(&rules),
                collapsed_groups: &closed,
                ..by_host(&[])
            };
            let items = values(sidebar_items(
                &shown,
                &[],
                &hosts,
                layout,
                HostStates {
                    labels: &HostLabels::default(),
                    errors: &BTreeMap::new(),
                    connected: &Default::default(),
                    hidden: &[],
                },
                RowMarks::default(),
                false,
            ));
            let keys: Vec<&str> = items.iter().map(|i| i["key"].as_str().unwrap()).collect();
            assert_eq!(keys, want);
            assert_eq!(items[0]["label"], "Mine");
        }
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
        let connected = std::collections::BTreeSet::from(["local".to_owned()]);
        let mut labels = HostLabels::default();
        labels.set("ts://b", Some("Build box"));
        let hidden = ["ts://a".to_owned()];
        let states = HostStates {
            labels: &labels,
            errors: &errors,
            connected: &connected,
            hidden: &hidden,
        };
        let items = values(sidebar_items(
            &shown,
            &[],
            &hosts,
            by_host(&[]),
            states,
            RowMarks::default(),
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
        assert_eq!(items[2]["name"], "a");
        assert_eq!(items[2]["custom_label"], Value::Null);
        // A host the user named shows that name, and keeps its own.
        assert_eq!(items[5]["label"], "Build box");
        assert_eq!(items[5]["name"], "b");
        assert_eq!(items[5]["custom_label"], "Build box");
        assert_eq!(items[2]["count"], 2);
        assert_eq!(items[5]["empty"], true);
        // Each header says whether its host's list is followed, being
        // connected, or failed (and why).
        let state = |i: usize| {
            ["connected", "connecting", "offline"].map(|k| items[i][k].as_bool().unwrap())
        };
        assert_eq!(state(0), [true, false, false]);
        assert_eq!(state(2), [false, true, false]);
        assert_eq!(state(5), [false, false, true]);
        assert_eq!(items[5]["error"], "event stream ended");
        // A hidden host's header says so (for its menu).
        let hiding = |i: usize| ["hidden", "can_hide"].map(|k| items[i][k].as_bool().unwrap());
        assert_eq!(hiding(0), [false, false], "local cannot be hidden");
        assert_eq!(hiding(2), [true, false]);
        assert_eq!(hiding(5), [false, true]);

        let items = values(sidebar_items(
            &shown,
            &[],
            &hosts,
            by_host(&["ts://a".to_owned()]),
            states,
            RowMarks::default(),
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
            sidebar_sessions(&shown, &[], &hosts, by_host(collapsed))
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
    fn sections_sort_by_recent_or_label() {
        let list = parse_list(
            br#"[
            {"id":"b","host":"local","state":"running","started_at":"2026-12-10T19:00:00Z","title":"beta"},
            {"id":"zz","host":"local","state":"running","started_at":"2026-12-10T18:00:00Z","title":"Alpha"},
            {"id":"c","host":"local","state":"running","started_at":"2026-12-10T20:00:00Z"}
        ]"#,
        )
        .unwrap();
        let shown: Vec<&SessionInfo> = list.iter().collect();
        let hosts = vec!["local".to_owned()];
        let ids = |sort_by, group_by| -> Vec<String> {
            let layout = Sections {
                group_by,
                sort_by,
                collapsed_hosts: &[],
                collapsed_groups: &[],
                kinds: &SessionKind::ALL,
                rules: None,
            };
            sidebar_sessions(&shown, &[], &hosts, layout)
                .into_iter()
                .map(|r| r.id)
                .collect()
        };
        for group_by in [GroupBy::Host, GroupBy::Kind] {
            assert_eq!(ids(SortBy::Recent, group_by), ["c", "b", "zz"]);
            // By title, else id, whatever the case.
            assert_eq!(ids(SortBy::Label, group_by), ["zz", "b", "c"]);
        }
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
        let mut labels = HostLabels::default();
        labels.set("ts://a", Some("Build box"));
        let rows = values(session_rows(
            &list,
            RowMarks {
                selected: Some(&sel),
                stop_pending: Some(&pending),
                attention: &[sel.clone(), pending.clone()],
                this_host: Some("ts://mac"),
            },
            &labels,
            true,
        ));
        // Each row names its host as the app does.
        let host_label =
            |id: &str| rows.iter().find(|r| r["id"] == id).unwrap()["host_label"].clone();
        assert_eq!(host_label("new"), "This Mac");
        assert_eq!(host_label("old"), "Build box");
        assert_eq!(host_label("nostamp"), "b");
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
        let unnamed = values(session_rows(
            &list,
            RowMarks::default(),
            &HostLabels::default(),
            false,
        ));
        let local = unnamed.iter().find(|r| r["id"] == "new").unwrap();
        assert_eq!(local["info"], Value::Null);
        // Only a running session needs attention.
        assert_eq!(rows[0]["needs_attention"], true);
        assert_eq!(rows[1]["needs_attention"], false);
        assert_eq!(rows[2]["needs_attention"], false);
        assert!(
            values(session_rows(
                &list,
                RowMarks::default(),
                &HostLabels::default(),
                false
            ))[0]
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

    /// A row's `activity` is babysit's, for any kind of session; `busy`
    /// only while it runs. Absent, null and unknown values are no activity
    /// (older babysit sends none).
    #[test]
    fn rows_carry_the_reported_activity() {
        let list = parse_list(
            br#"[
            {"id":"p","state":"running","alive":true,"started_at":"2026-12-10T19:00:06Z","activity":"busy","cmd":["pi","--mode","rpc"]},
            {"id":"q","state":"running","alive":true,"started_at":"2026-12-10T19:00:05Z","activity":"busy","cmd":["make","test"]},
            {"id":"i","state":"running","alive":true,"started_at":"2026-12-10T19:00:04Z","activity":"idle","cmd":["make"]},
            {"id":"a","state":"running","alive":true,"started_at":"2026-12-10T19:00:03Z","cmd":["make"]},
            {"id":"n","state":"running","alive":true,"started_at":"2026-12-10T19:00:02Z","activity":null,"cmd":["make"]},
            {"id":"u","state":"running","alive":true,"started_at":"2026-12-10T19:00:01Z","activity":"thinking","cmd":["make"]},
            {"id":"x","state":"exited","exit_code":0,"activity":"busy","cmd":["make"]}
        ]"#,
        )
        .unwrap();
        let rows = values(session_rows(
            &list,
            RowMarks::default(),
            &HostLabels::default(),
            false,
        ));
        let row = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap();
        let activity = |id: &str| (row(id)["activity"].clone(), row(id)["busy"].clone());
        assert_eq!(activity("p"), (json!("busy"), json!(true)));
        assert_eq!(activity("q"), (json!("busy"), json!(true)));
        assert_eq!(activity("i"), (json!("idle"), json!(false)));
        assert_eq!(activity("a"), (Value::Null, json!(false)));
        assert_eq!(activity("n"), (Value::Null, json!(false)));
        assert_eq!(activity("u"), (Value::Null, json!(false)));
        // An ended session is never busy, whatever its row says.
        assert_eq!(activity("x"), (json!("busy"), json!(false)));
    }

    #[test]
    fn rows_are_grouped_by_kind_then_newest_first() {
        let pi = r#""cmd":["pi","--mode","rpc"]"#;
        let list = parse_list(
            format!(
                r#"[
            {{"id":"proc-new","host":"local","state":"running","started_at":"2026-12-10T20:00:00Z","cmd":["sleep","9"]}},
            {{"id":"sub-old","host":"local","state":"running","started_at":"2026-12-10T17:00:00Z","parent":"deck-old",{pi}}},
            {{"id":"deck-old","host":"local","state":"running","started_at":"2026-12-10T16:00:00Z","parent":null,{pi}}},
            {{"id":"sub-new","host":"local","state":"running","started_at":"2026-12-10T19:00:00Z","parent":"deck-new",{pi}}},
            {{"id":"deck-new","host":"local","state":"running","started_at":"2026-12-10T18:00:00Z",{pi}}},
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
            &[],
            &hosts,
            by_host(&[]),
            HostStates {
                labels: &HostLabels::default(),
                errors: &errors,
                connected: &Default::default(),
                hidden: &[],
            },
            RowMarks::default(),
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

    /// Grouped by type, a section per type of session the filter shows,
    /// in order (agents, subagents, processes), each with the sessions of
    /// the hosts given, newest first across hosts and kinds.
    #[test]
    fn sidebar_groups_sessions_by_type() {
        let pi = r#""cmd":["pi","--mode","rpc"]"#;
        let claude = r#""cmd":["claude","-p","--input-format","stream-json","--output-format","stream-json"]"#;
        let list = parse_list(
            format!(
                r#"[
            {{"id":"d-l","host":"local","state":"running","started_at":"2026-12-10T18:00:00Z",{pi}}},
            {{"id":"c-a","host":"ts://a","state":"running","started_at":"2026-12-10T19:00:00Z",{claude}}},
            {{"id":"d-a","host":"ts://a","state":"running","started_at":"2026-12-10T17:00:00Z",{pi}}},
            {{"id":"s-l","host":"local","state":"running","started_at":"2026-12-10T16:00:00Z","parent":"d-l",{pi}}},
            {{"id":"p-a","host":"ts://a","state":"running","started_at":"2026-12-10T20:00:00Z","cmd":["sleep","9"]}},
            {{"id":"d-b","host":"ts://b","state":"running","started_at":"2026-12-10T21:00:00Z",{pi}}}
        ]"#
            )
            .as_bytes(),
        )
        .unwrap();
        let shown: Vec<&SessionInfo> = list.iter().collect();
        // ts://b is not a sidebar host (hidden, or left out by the
        // filter): its sessions are not shown.
        let hosts = ["local".to_owned(), "ts://a".to_owned()];
        let mut labels = HostLabels::default();
        labels.set("ts://a", Some("Build box"));
        let states = HostStates {
            labels: &labels,
            errors: &BTreeMap::new(),
            connected: &Default::default(),
            hidden: &[],
        };
        fn by_kind<'s>(kinds: &'s [SessionKind], collapsed: &'s [String]) -> Sections<'s> {
            Sections {
                group_by: GroupBy::Kind,
                sort_by: SortBy::Recent,
                collapsed_hosts: &[],
                collapsed_groups: collapsed,
                kinds,
                rules: None,
            }
        }
        let items = |shown: &[&SessionInfo], layout| {
            values(sidebar_items(
                shown,
                &[],
                &hosts,
                layout,
                states,
                RowMarks::default(),
                false,
            ))
        };
        let keys = |items: &[Value]| -> Vec<String> {
            items
                .iter()
                .map(|i| i["key"].as_str().unwrap().to_owned())
                .collect()
        };
        let all = items(&shown, by_kind(&SessionKind::ALL, &[]));
        assert_eq!(
            keys(&all),
            [
                "group:agents",
                "ts://a/c-a",
                "local/d-l",
                "ts://a/d-a",
                "group:subagents",
                "local/s-l",
                "group:processes",
                "ts://a/p-a",
            ]
        );
        assert_eq!(
            all[0],
            json!({"key": "group:agents", "kind": "group", "group": "agents",
                "label": "Agents", "first": true, "collapsed": false, "count": 3,
                "empty": false})
        );
        assert_eq!(all[4]["label"], "Subagents");
        assert_eq!(all[4]["first"], false);
        assert_eq!(all[6]["label"], "Processes");
        // Rows name their host.
        assert_eq!(all[1]["host_label"], "Build box");
        assert_eq!(all[2]["host_label"], "This Mac");

        // Only the types of the kinds the filter shows have a section,
        // also while it has no session.
        let agents = items(&shown, by_kind(&[SessionKind::Agent], &[]));
        assert_eq!(keys(&agents)[0], "group:agents");
        assert!(
            !keys(&agents)
                .iter()
                .any(|k| k.starts_with("group:") && k != "group:agents")
        );
        let none = items(&[], by_kind(&[SessionKind::Subagent], &[]));
        assert_eq!(keys(&none), ["group:subagents"]);
        assert_eq!(none[0]["empty"], true);
        assert_eq!(none[0]["count"], 0);
        assert_eq!(none[0]["first"], true);

        // A closed section keeps its heading and count.
        let subagents = ["subagents".to_owned()];
        let closed = items(&shown, by_kind(&SessionKind::ALL, &subagents));
        assert_eq!(
            keys(&closed),
            [
                "group:agents",
                "ts://a/c-a",
                "local/d-l",
                "ts://a/d-a",
                "group:subagents",
                "group:processes",
                "ts://a/p-a",
            ]
        );
        assert_eq!(closed[4]["collapsed"], true);
        assert_eq!(closed[4]["count"], 1);
        // Host sections closed do not close type sections.
        let host_closed = Sections {
            collapsed_hosts: &hosts,
            ..by_kind(&SessionKind::ALL, &[])
        };
        assert_eq!(keys(&items(&shown, host_closed)), keys(&all));

        // The keyboard goes through the rows shown, in their order.
        let ids = |layout| -> Vec<String> {
            sidebar_sessions(&shown, &[], &hosts, layout)
                .into_iter()
                .map(|s| format!("{}/{}", s.host, s.id))
                .collect()
        };
        assert_eq!(
            ids(by_kind(&SessionKind::ALL, &[])),
            [
                "ts://a/c-a",
                "local/d-l",
                "ts://a/d-a",
                "local/s-l",
                "ts://a/p-a"
            ]
        );
        let rows = sidebar_sessions(&shown, &[], &hosts, by_kind(&SessionKind::ALL, &subagents));
        let ids_closed: Vec<String> = rows
            .iter()
            .map(|s| format!("{}/{}", s.host, s.id))
            .collect();
        assert_eq!(
            ids_closed,
            ["ts://a/c-a", "local/d-l", "ts://a/d-a", "ts://a/p-a"]
        );
        let from = SessionRef::new("ts://a", "d-a");
        assert_eq!(
            adjacent(&rows, Some(&from), Direction::Next),
            Some(&SessionRef::new("ts://a", "p-a")),
            "a closed section is skipped"
        );
    }

    /// Grouped by parent, a session follows its parent's row on any host,
    /// one level deeper, as deep as they go; siblings keep the host order
    /// (kind, then newest first). A session whose parent is not shown is
    /// top-level. Grouped by host or type, every row is top-level.
    #[test]
    fn sidebar_nests_sessions_under_their_parents_across_hosts() {
        let row = |id: &str, host: &str, hour: u32, parent: Option<&str>, cmd: &[&str]| {
            SessionInfo::from_value(json!({
                "id": id, "host": host, "state": "running", "parent": parent, "cmd": cmd,
                "started_at": format!("2026-12-10T{hour:02}:00:00Z")
            }))
            .unwrap()
        };
        let pi = &["pi", "--mode", "rpc"];
        let sh = &["sleep", "9"];
        let t4 = "ts://joyce-t4";
        let list = [
            row("other", "local", 15, None, pi),
            row("lead", "local", 10, None, pi),
            row("sub1", t4, 11, Some("lead"), pi),
            row("sub2", t4, 12, Some("lead"), pi),
            row("p1", t4, 13, Some("sub1"), sh),
            row("p2", "local", 9, Some("lead"), sh),
            row("orphan", "local", 14, Some("gone"), sh),
            row("hidden", "ts://other", 16, None, pi),
            row("under-hidden", "local", 17, Some("hidden"), pi),
        ];
        let shown: Vec<&SessionInfo> = list.iter().collect();
        let hosts = ["local".to_owned(), t4.to_owned()];
        let states = HostStates {
            labels: &HostLabels::default(),
            errors: &BTreeMap::new(),
            connected: &Default::default(),
            hidden: &[],
        };
        let items = |shown, layout| {
            sidebar_items(
                shown,
                &[],
                &hosts,
                layout,
                states,
                RowMarks::default(),
                false,
            )
        };
        let rows = |shown, layout| {
            items(shown, layout)
                .into_iter()
                .filter_map(|item| match item {
                    SidebarItem::Session(row) => Some((row.id, row.depth)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        fn parent_mode(collapsed: &[String]) -> Sections<'_> {
            Sections {
                group_by: GroupBy::Parent,
                ..by_host(collapsed)
            }
        }
        let nested = [
            ("other", 0),
            ("lead", 0),
            ("sub2", 1),
            ("sub1", 1),
            ("p1", 2),
            ("p2", 1),
            ("under-hidden", 0),
            ("orphan", 0),
        ];
        assert_eq!(rows(&shown, parent_mode(&[])), nested);
        // One list without headings, which closed host sections do not hide.
        assert_eq!(items(&shown, parent_mode(&[])).len(), nested.len());
        assert_eq!(rows(&shown, parent_mode(&hosts)), nested);
        let by_label = Sections {
            sort_by: SortBy::Label,
            ..parent_mode(&[])
        };
        assert_eq!(
            rows(&shown, by_label),
            [
                ("lead", 0),
                ("sub1", 1),
                ("p1", 2),
                ("sub2", 1),
                ("p2", 1),
                ("other", 0),
                ("under-hidden", 0),
                ("orphan", 0),
            ]
        );
        // A parent the filter leaves out leaves its children top-level.
        let without_sub1: Vec<&SessionInfo> =
            shown.iter().copied().filter(|s| s.id != "sub1").collect();
        assert_eq!(
            rows(&without_sub1, parent_mode(&[])),
            [
                ("other", 0),
                ("lead", 0),
                ("sub2", 1),
                ("p2", 1),
                ("under-hidden", 0),
                ("orphan", 0),
                ("p1", 0),
            ]
        );
        let keyboard = sidebar_sessions(&shown, &[], &hosts, parent_mode(&[]));
        let ids: Vec<_> = keyboard.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, nested.map(|(id, _)| id));
        assert_eq!(
            adjacent(&keyboard, Some(&SessionRef::new(t4, "p1")), Direction::Next),
            Some(&SessionRef::new("local", "p2"))
        );
        // Below a plugin's group, a space where a heading would be.
        let other = shown.iter().copied().find(|s| s.id == "other").unwrap();
        let named = [group("g", &[other])];
        let marked = sidebar_items(
            &shown,
            &group_rows(&shown, &named),
            &hosts,
            parent_mode(&[]),
            states,
            RowMarks::default(),
            false,
        );
        let kinds: Vec<_> = values(marked)
            .iter()
            .take(4)
            .map(|v| v["kind"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(kinds, ["group", "session", "space", "session"]);

        assert_eq!(
            rows(&shown, by_host(&[])),
            [
                ("other", 0),
                ("lead", 0),
                ("under-hidden", 0),
                ("orphan", 0),
                ("p2", 0),
                ("sub2", 0),
                ("sub1", 0),
                ("p1", 0),
            ]
        );
        let by_type = Sections {
            group_by: GroupBy::Kind,
            ..by_host(&[])
        };
        assert_eq!(
            rows(&shown, by_type),
            [
                ("other", 0),
                ("lead", 0),
                ("under-hidden", 0),
                ("sub2", 0),
                ("sub1", 0),
                ("orphan", 0),
                ("p1", 0),
                ("p2", 0),
            ]
        );
    }

    /// A group that names a session has it whatever the filter shows, and,
    /// when it is nested, those it started under it, at any depth and on any
    /// host; one that a group names itself is in that group. None is
    /// anywhere else, and the keyboard visits each once.
    #[test]
    fn groups_take_the_sessions_they_name_and_their_children() {
        let row = |host: &str, id: &str, hour: u32, parent: Option<&str>| {
            SessionInfo::from_value(json!({
                "id": id, "host": host, "state": "running", "parent": parent,
                "cmd": ["pi", "--mode", "rpc"],
                "started_at": format!("2026-12-10T{hour:02}:00:00Z")
            }))
            .unwrap()
        };
        let list = [
            row("local", "lead", 10, None),
            row("local", "sub1", 11, Some("lead")),
            row("ts://a", "p1", 12, Some("sub1")),
            row("local", "sub2", 13, Some("lead")),
            row("local", "alone", 14, None),
            row("local", "loop1", 8, Some("loop2")),
            row("local", "loop2", 9, Some("loop1")),
        ];
        let all: Vec<&SessionInfo> = list.iter().collect();
        let find = |id: &str| all.iter().copied().find(|s| s.id == id).unwrap();
        // The filter shows neither.
        let shown: Vec<&SessionInfo> = all
            .iter()
            .copied()
            .filter(|s| s.id != "sub2" && s.id != "lead")
            .collect();
        let hosts = ["local".to_owned(), "ts://a".to_owned()];
        let states = HostStates {
            labels: &HostLabels::default(),
            errors: &BTreeMap::new(),
            connected: &Default::default(),
            hidden: &[],
        };
        let rows = |groups: &[ListGroup], layout: Sections<'_>| -> Vec<(String, u64)> {
            let named = group_rows(&all, groups);
            let marks = RowMarks::default();
            let items = values(sidebar_items(
                &shown, &named, &hosts, layout, states, marks, false,
            ));
            for i in &items {
                if i["kind"] == "session" {
                    let of = groups.iter().zip(&named).find(|(_, g)| {
                        let id = i["id"].as_str().unwrap();
                        g.rows.iter().any(|s| s.id == id)
                    });
                    assert_eq!(i["group"], json!(of.map(|(g, _)| &g.id)), "{i}");
                }
            }
            let keys: Vec<(String, u64)> = items
                .iter()
                .map(|v| (v["key"].as_str().unwrap().to_owned(), &v["depth"]))
                .map(|(k, d)| (k, d.as_u64().unwrap_or(0)))
                .collect();
            let keyboard = sidebar_sessions(&shown, &named, &hosts, layout);
            let visited: Vec<String> = keyboard
                .iter()
                .map(|s| format!("{}/{}", s.host, s.id))
                .collect();
            let listed: Vec<&String> = keys
                .iter()
                .map(|(k, _)| k)
                .filter(|k| !k.contains(':') || k.starts_with("ts:"))
                .collect();
            assert_eq!(visited.iter().collect::<Vec<_>>(), listed);
            keys
        };
        let k = |key: &str, depth: u64| (key.to_owned(), depth);
        let parent_mode = Sections {
            group_by: GroupBy::Parent,
            ..by_host(&[])
        };
        let family = [
            k("group:a", 0),
            k("local/lead", 0),
            k("local/sub2", 1),
            k("local/sub1", 1),
            k("ts://a/p1", 2),
            k("group:b", 0),
        ];
        let rest = [
            k("local/alone", 0),
            // A loop of parents is listed flat.
            k("local/loop2", 0),
            k("local/loop1", 0),
        ];
        let groups = [group("a", &[find("lead")]), group("b", &[])];
        let all_of = rows(&groups, parent_mode);
        assert_eq!(all_of[..6], family);
        assert_eq!(all_of[6].0, "space:6");
        assert_eq!(all_of[7..], rest);
        let all_of = rows(&groups, by_host(&[]));
        assert_eq!(all_of[..6], family);
        assert_eq!(all_of[6], k("host:local", 0));
        assert_eq!(all_of[7..10], rest);
        assert_eq!(all_of[10..], [k("host:ts://a", 0)]);

        // One that another group names goes there, with its own children.
        let groups = [group("a", &[find("lead")]), group("b", &[find("sub1")])];
        assert_eq!(
            rows(&groups, parent_mode)[..6],
            [
                k("group:a", 0),
                k("local/lead", 0),
                k("local/sub2", 1),
                k("group:b", 0),
                k("local/sub1", 0),
                k("ts://a/p1", 1),
            ]
        );
        // Of two that name it, the first.
        let groups = [group("a", &[find("alone")]), group("b", &[find("alone")])];
        assert_eq!(
            rows(&groups, parent_mode)[..3],
            [k("group:a", 0), k("local/alone", 0), k("group:b", 0)]
        );
        // Not nested: the children are where they would be.
        let mut flat = group("a", &[find("lead")]);
        flat.nested = false;
        assert_eq!(
            rows(&[flat], parent_mode)[..5],
            [
                k("group:a", 0),
                k("local/lead", 0),
                k("space:2", 0),
                k("local/alone", 0),
                k("local/sub1", 0),
            ]
        );
        // Closed, as it says itself, else as `collapsed_groups` does.
        let closed = ["a".to_owned()];
        let layout = Sections {
            collapsed_groups: &closed,
            ..parent_mode
        };
        let mut a = group("a", &[find("lead")]);
        assert_eq!(rows(&[a.clone()], layout)[1], k("space:1", 0));
        a.collapsed = Some(false);
        assert_eq!(rows(&[a.clone()], layout)[1], k("local/lead", 0));
        a.collapsed = Some(true);
        assert_eq!(rows(&[a], parent_mode)[1], k("space:1", 0));
    }

    /// `cargo test --release -p babysit-app-core --lib groups_cost --
    /// --ignored --nocapture`
    #[test]
    #[ignore = "a measurement"]
    fn groups_cost() {
        for n in [216, 8390] {
            let rows: Vec<SessionInfo> = (0..n)
                .map(|i| {
                    SessionInfo::from_value(json!({
                        "id": format!("s{i}"), "host": format!("ts://h{}", i % 5),
                        "state": "running", "cmd": ["pi", "--mode", "rpc"],
                        "parent": (i % 3 > 0).then(|| format!("s{}", i - 1)),
                        "started_at": "2026-12-10T10:00:00Z"
                    }))
                    .unwrap()
                })
                .collect();
            let all: Vec<&SessionInfo> = rows.iter().collect();
            let groups: Vec<ListGroup> = (0..10)
                .map(|g| group(&g.to_string(), &all[g * 20..g * 20 + 10]))
                .collect();
            let mut times: Vec<_> = (0..200)
                .map(|_| {
                    let start = std::time::Instant::now();
                    std::hint::black_box(placed(all.iter().copied(), &groups));
                    start.elapsed()
                })
                .collect();
            times.sort();
            println!("{n} rows: p50 {:?}, p99 {:?}", times[100], times[198]);
        }
    }

    /// A session that a group names is there and not in the group a rule
    /// puts it in; a rule that gives the id of such a group puts it there.
    #[test]
    fn a_group_that_names_a_session_goes_over_a_rule() {
        let list = parse_list(
            br#"[
            {"id":"a","host":"local","state":"running","started_at":"2026-12-10T18:00:00Z"},
            {"id":"b","host":"local","state":"running","started_at":"2026-12-10T17:00:00Z"},
            {"id":"c","host":"local","state":"running","started_at":"2026-12-10T19:00:00Z"}
        ]"#,
        )
        .unwrap();
        let all: Vec<&SessionInfo> = list.iter().collect();
        let rule = |id: &str, group: &str| SessionRule {
            host: "local".into(),
            id: id.into(),
            shown: true,
            order: None,
            group: Some(group.into()),
        };
        let by_rule = |id: &str| RuleGroup {
            id: id.into(),
            title: id.to_uppercase(),
        };
        let rules = ListRules::new(
            vec![rule("a", "ruled"), rule("b", "ruled"), rule("c", "named")],
            vec![by_rule("named"), by_rule("ruled")],
        );
        let layout = Sections {
            rules: Some(&rules),
            ..by_host(&[])
        };
        let groups = [group("named", &[all[0]])];
        let hosts = ["local".to_owned()];
        let states = HostStates {
            labels: &HostLabels::default(),
            errors: &BTreeMap::new(),
            connected: &Default::default(),
            hidden: &[],
        };
        let named = group_rows(&all, &groups);
        let marks = RowMarks::default();
        let items = values(sidebar_items(
            &all, &named, &hosts, layout, states, marks, false,
        ));
        let keys: Vec<&str> = items.iter().map(|i| i["key"].as_str().unwrap()).collect();
        assert_eq!(
            keys,
            [
                "group:named",
                "local/c",
                "local/a",
                "group:ruled",
                "local/b",
                "host:local"
            ]
        );
        assert_eq!(items[0]["label"], "Name named");
        assert_eq!(items[4]["group"], "ruled");
    }

    /// A parent id on several hosts is the one on the child's own host.
    #[test]
    fn parents_on_the_childs_host_come_first() {
        let list = parse_list(
            br#"[
                {"id":"dup","host":"local","started_at":"2026-12-10T10:00:00Z"},
                {"id":"dup","host":"ts://a","started_at":"2026-12-10T11:00:00Z"},
                {"id":"child","host":"local","parent":"dup"}
            ]"#,
        )
        .unwrap();
        let rows = by_parent(sorted(&list, GroupBy::Parent, SortBy::Recent));
        let shown: Vec<_> = rows
            .iter()
            .map(|(_, s, d)| (format!("{}/{}", s.host, s.id), *d))
            .collect();
        assert_eq!(
            shown,
            [
                ("ts://a/dup".to_owned(), 0),
                ("local/dup".to_owned(), 0),
                ("local/child".to_owned(), 1),
            ]
        );
    }

    #[test]
    fn parent_cycles_do_not_hide_sessions() {
        let list = parse_list(
            br#"[
                {"id":"a","parent":"b"},
                {"id":"b","parent":"a"},
                {"id":"child","parent":"a"},
                {"id":"self","parent":"self"},
                {"id":"root"},
                {"id":"nested","parent":"root"}
            ]"#,
        )
        .unwrap();
        let rows = by_parent(sorted(&list, GroupBy::Host, SortBy::Recent));
        let shown: Vec<_> = rows.iter().map(|(_, s, d)| (s.id.as_str(), *d)).collect();
        assert_eq!(
            shown,
            [
                ("root", 0),
                ("nested", 1),
                ("a", 0),
                ("b", 0),
                ("child", 0),
                ("self", 0),
            ]
        );
    }

    fn cmd(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    /// A row running `args`, started from session `parent` (none: a
    /// top-level session).
    fn info(parent: Option<&str>, args: &[&str]) -> SessionInfo {
        SessionInfo::from_value(json!({"id": "x", "parent": parent, "cmd": args})).unwrap()
    }

    #[test]
    fn classifies_deck_subagent_and_process_rows() {
        let wrap = "stty -icanon -echo 2>/dev/null; exec \"$0\" \"$@\"";
        // Deck: a top-level pi RPC command line, whatever its namespace.
        assert_eq!(
            classify(&info(None, &["pi", "--mode", "rpc"])),
            SessionKind::Agent
        );
        assert_eq!(
            classify(&info(None, &["/usr/local/bin/pi", "--mode=rpc"])),
            SessionKind::Agent
        );
        for ns in ["pi-rpc", "pi/01a2-parent", "other"] {
            let row = json!({"id": "x", "namespace": ns, "cmd": ["pi", "--mode", "rpc"]});
            let row = SessionInfo::from_value(row).unwrap();
            assert_eq!(classify(&row), SessionKind::Agent, "{ns}");
        }
        // A child, in the app's old namespace too.
        assert_eq!(
            classify(&info(Some("lead"), &["pi", "--mode", "rpc"])),
            SessionKind::Subagent
        );
        let child = json!({"id": "x", "namespace": "pi-rpc", "parent": "lead",
            "cmd": ["pi", "--mode", "rpc"]});
        assert_eq!(
            classify(&SessionInfo::from_value(child).unwrap()),
            SessionKind::Subagent
        );
        // Anything else is a process.
        assert_eq!(classify(&info(None, &["sleep", "1"])), SessionKind::Process);
        // pi behind a wrapper is a top-level agent or a child by its
        // parent too (only read: the wrapper's stdin is not pi's).
        for args in [
            &["xargs", "pi", "--mode", "rpc"][..],
            &["ssh", "h", "pi", "--mode", "rpc"],
            &["sh", "-c", "cat in | pi --mode rpc"],
            &["env", "pi", "--mode", "rpc"],
        ] {
            assert_eq!(classify(&info(None, args)), SessionKind::Agent, "{args:?}");
            assert_eq!(
                classify(&info(Some("lead"), args)),
                SessionKind::Subagent,
                "{args:?}"
            );
        }
        assert_eq!(
            classify(&info(None, &["pi", "--mode", "json"])),
            SessionKind::Process
        );
        // pi as the arguments of an exec wrapper (a pi-babysit subagent).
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
        assert_eq!(classify(&info(Some("lead"), &sub)), SessionKind::Subagent);
        assert_eq!(classify(&info(None, &sub)), SessionKind::Agent);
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
            assert_eq!(
                classify(&info(Some("lead"), args)),
                SessionKind::Subagent,
                "{args:?}"
            );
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
                classify(&info(None, args)),
                SessionKind::Process,
                "{args:?}"
            );
        }
        // A plain shell -c is shown in full.
        assert_eq!(
            command_text(&cmd(&["/bin/zsh", "-c", "make test"])),
            "/bin/zsh -c make test"
        );
        assert_eq!(SessionKind::parse("subagent"), Some(SessionKind::Subagent));
        assert_eq!(SessionKind::parse("pi_rpc"), None);
        assert_eq!(SessionKind::parse("other"), None);
        // Earlier versions' names.
        assert_eq!(
            SessionKind::parse_names("deck"),
            Some(&[SessionKind::Agent][..])
        );
        assert_eq!(
            SessionKind::parse_names("pi_rpc"),
            Some(&[SessionKind::Subagent][..])
        );
        assert_eq!(
            SessionKind::parse_names("claude"),
            Some(&[SessionKind::Agent, SessionKind::Subagent][..])
        );
        assert_eq!(SessionKind::parse_names("other"), None);
        // The kind follows the parent, never the agent or who may write.
        let kind = |agent, access, child| {
            SessionKind::from(SessionClass::Agent {
                agent,
                access,
                child,
            })
        };
        for access in [Access::Control, Access::ReadOnly] {
            for agent in AgentId::ALL {
                assert_eq!(kind(agent, access, false), SessionKind::Agent);
                assert_eq!(kind(agent, access, true), SessionKind::Subagent);
            }
        }
        assert_eq!(
            SessionKind::from(SessionClass::Process),
            SessionKind::Process
        );
    }

    /// A Claude session's row is an `agent` (without a parent) whether the
    /// app controls it or only reads it; `read_only` tells which. Agents'
    /// rows are newest first whichever agent they run.
    #[test]
    fn claude_rows_say_whether_they_are_read_only() {
        let row = |id: &str, args: &[&str]| {
            SessionInfo::from_value(serde_json::json!({"id": id, "host": "local",
                "state": "running", "cmd": args}))
            .unwrap()
        };
        let list = [
            row("p", &["sleep", "1"]),
            row(
                "c",
                &[
                    "claude",
                    "-p",
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                ],
            ),
            row("r", &["claude", "-p", "hi", "--output-format=stream-json"]),
            row("d", &["pi", "--mode", "rpc"]),
        ];
        let rows = values(session_rows(
            &list,
            RowMarks::default(),
            &HostLabels::default(),
            false,
        ));
        let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
        // No start times: by host, then id.
        assert_eq!(ids, ["c", "d", "r", "p"]);
        for (id, read_only) in [("c", false), ("r", true)] {
            let r = rows.iter().find(|r| r["id"] == id).unwrap();
            assert_eq!(r["session_kind"], "agent");
            assert_eq!(r["agent"], true);
            assert_eq!(r["subagent"], false);
            assert_eq!(r["read_only"], read_only, "{id}");
        }
        let pi = rows.iter().find(|r| r["id"] == "d").unwrap();
        assert_eq!(pi["session_kind"], "agent");
    }

    /// Recorded `babysit list --all-hosts --json` (0.20.0), trimmed; commands
    /// of other sessions replaced with neutral ones. The recording predates
    /// babysit's parent links: its subagents (`worker-*`) were given the
    /// `parent` today's babysit records.
    const ALL_KINDS: &[u8] = include_bytes!("../tests/fixtures/babysit-list-all-kinds.json");

    #[test]
    fn recorded_list_has_every_kind() {
        let list = parse_list(ALL_KINDS).unwrap();
        let rows = values(session_rows(
            &list,
            RowMarks::default(),
            &HostLabels::default(),
            true,
        ));
        let kind_of =
            |id: &str| rows.iter().find(|r| r["id"] == id).unwrap()["session_kind"].clone();
        assert_eq!(kind_of("d632eb0a"), "agent");
        assert_eq!(kind_of("worker-2-f477e8"), "subagent");
        assert_eq!(kind_of("12b9-5a135d"), "process");
        // A subagent of the pi-babysit of that time: a wrapper runs pi, so
        // it is only read.
        let sub = rows.iter().find(|r| r["id"] == "worker-2-f477e8").unwrap();
        assert_eq!(sub["read_only"], true);
        assert_eq!(sub["subagent"], true);
        assert!(sub.get("namespace").is_none(), "namespaces are not shown");
        assert!(sub["raw"]["namespace"].as_str().unwrap().starts_with("pi/"));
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

    /// Claude Code runs in stream-json mode, directly: a session the app
    /// controls.
    #[test]
    fn new_session_spec_runs_claude_in_stream_json_mode() {
        let s = new_session_spec("local", crate::agent::AgentId::Claude);
        let info = SessionInfo::from_value(json!({"id": "x", "cmd": s.command})).unwrap();
        assert_eq!(
            crate::claude::detect::detect(&info),
            Some(crate::agent::Access::Control)
        );
        assert!(s.command.iter().any(|a| a == "--verbose"));
        assert!(s.command.iter().any(|a| a == "--replay-user-messages"));
        assert!(
            s.command
                .windows(2)
                .any(|w| w == ["--permission-mode", "bypassPermissions"])
        );
        assert!(
            s.command
                .windows(2)
                .any(|w| w == ["--disallowedTools", "Bash"])
        );
    }

    #[test]
    fn new_session_spec_runs_pi_in_rpc_mode() {
        let s = new_session_spec("ts://h", crate::agent::AgentId::Pi);
        assert_eq!(s.host, "ts://h");
        let id = s.id.clone().expect("an id of the app's own");
        assert!(
            id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "{id}"
        );
        assert_ne!(
            new_session_spec("ts://h", crate::agent::AgentId::Pi)
                .id
                .unwrap(),
            id
        );
        assert_eq!(s.command, ["pi", "--mode", "rpc"]);
        // No namespace: babysit runs it as the app asks.
        assert_eq!(
            crate::transport::args::run(&s, None),
            [
                "run",
                "-d",
                "--no-tty",
                "--json",
                "--id",
                id.as_str(),
                "--",
                "pi",
                "--mode",
                "rpc"
            ]
        );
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

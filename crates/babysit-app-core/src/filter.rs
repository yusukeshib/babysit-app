//! Session list filters and the state the app saves between runs.
//!
//! Pure functions: the app keeps one [`Filter`], changes it through the
//! definition's `set_filter` / `toggle_filter` / `reset_filter` actions,
//! shows it as `$.filter` ([`Filter::to_value`]) and persists it as
//! [`SavedState`] in `~/.config/babysit-app/state.json`.

use std::borrow::Borrow;
use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::host_labels::HostLabels;
use crate::sessions::{GroupBy, SessionKind, SortBy, classify, command_text};
use crate::transport::SessionInfo;

/// A criterion of the [`Filter`]: the `field` of `set_filter` /
/// `toggle_filter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FilterField {
    /// Text (search terms).
    Query,
    /// A comma-separated list of hosts (`all`: every host).
    Hosts,
    /// A comma-separated list of session kinds (agent, subagent, process).
    Kinds,
    /// true or false.
    RunningOnly,
    /// true or false.
    OnlineOnly,
    /// true or false.
    ActiveOnly,
}

impl FilterField {
    pub fn as_str(self) -> &'static str {
        match self {
            FilterField::Query => "query",
            FilterField::Hosts => "hosts",
            FilterField::Kinds => "kinds",
            FilterField::RunningOnly => "running_only",
            FilterField::OnlineOnly => "online_only",
            FilterField::ActiveOnly => "active_only",
        }
    }

    /// A text field, which `toggle_filter` cannot toggle.
    pub fn is_text(self) -> bool {
        matches!(self, FilterField::Query)
    }

    /// A list field, whose `toggle_filter` needs the `value` to toggle.
    pub fn is_list(self) -> bool {
        matches!(self, FilterField::Hosts | FilterField::Kinds)
    }
}

/// Host choice meaning "every host" (`hosts` is empty).
pub const ALL_HOSTS: &str = "all";

/// Which sessions the list shows. Every criterion must hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Filter {
    /// Whitespace-separated terms; each must occur (case-insensitively) in
    /// the id, the title or the command line. Empty: no restriction.
    pub query: String,
    /// Hosts to show (`local`, `ts://<name>`). Empty: every host.
    pub hosts: Vec<String>,
    /// Kinds to show. Empty: none.
    pub kinds: Vec<SessionKind>,
    /// Only running sessions.
    pub running_only: bool,
    /// Only hosts whose list has not failed (not offline: a host that is
    /// being connected still shows), e.g. to leave out hosts no longer
    /// used.
    pub online_only: bool,
    /// Only hosts with a running session of a kind the filter shows (see
    /// [`Filter::active_hosts`]), e.g. to leave out idle hosts.
    pub active_only: bool,
}

/// What the filter needs to know about a host besides its name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostState {
    /// Its list failed (its section header shows it offline).
    pub offline: bool,
    /// It has a running session of a kind the filter shows (see
    /// [`Filter::active_hosts`]).
    pub active: bool,
    /// It is hidden (Hide While Offline, [`SavedState::hidden_hosts`])
    /// and its list is not followed now: left out whatever the filter
    /// says.
    pub hidden: bool,
}

impl Default for Filter {
    /// Agents' sessions (agents and subagents, pi's and Claude's),
    /// running only, on every host.
    fn default() -> Self {
        Self {
            query: String::new(),
            hosts: Vec::new(),
            kinds: vec![SessionKind::Agent, SessionKind::Subagent],
            running_only: true,
            online_only: false,
            active_only: false,
        }
    }
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "on" | "yes" => Some(true),
        "false" | "0" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// Comma-separated values, trimmed, empty ones dropped.
fn parse_list(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The session kinds a name in a filter value stands for: one, or more
/// for a name of an earlier version (see [`SessionKind::parse_names`]).
pub fn parse_kind(s: &str) -> Result<&'static [SessionKind], String> {
    SessionKind::parse_names(s)
        .ok_or_else(|| format!("unknown session kind `{s}` (agent, subagent, process)"))
}

impl Filter {
    /// Whether the filter shows `host` (its section and sessions): a host
    /// it names (every host when it names none), with Online Only one
    /// that is not offline (its list failed), and with Active Only one
    /// that is active; never one that is hidden ([`HostState::hidden`]).
    pub fn shows_host(&self, host: &str, state: HostState) -> bool {
        (self.hosts.is_empty() || self.hosts.iter().any(|h| h == host))
            && !(self.online_only && state.offline)
            && !(self.active_only && !state.active)
            && !state.hidden
    }

    /// The hosts of `list` with a running session of a kind the filter
    /// shows: those Active Only shows. The query and Running Only do not
    /// count: a host stays while something runs there, whatever is typed,
    /// and with Running Only off it shows its ended sessions too.
    pub fn active_hosts<'a, S: Borrow<SessionInfo>>(&self, list: &'a [S]) -> BTreeSet<&'a str> {
        list.iter()
            .map(Borrow::borrow)
            .filter(|s| s.is_running() && self.kinds.contains(&classify(s)))
            .map(|s| s.host.as_str())
            .collect()
    }

    /// The query's terms, lowercased: [`Self::apply`] prepares them once
    /// for every row.
    fn terms(&self) -> Vec<String> {
        self.query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect()
    }

    /// Whether `s` (its host in `host` state) passes every criterion;
    /// `terms` are [`Self::terms`].
    fn matches(&self, s: &SessionInfo, host: HostState, terms: &[String]) -> bool {
        if self.running_only && !s.is_running() {
            return false;
        }
        if !self.kinds.contains(&classify(s)) {
            return false;
        }
        if !self.shows_host(&s.host, host) {
            return false;
        }
        if !terms.is_empty() {
            let haystack = format!(
                "{}\n{}\n{}",
                s.id,
                s.title.as_deref().unwrap_or(""),
                command_text(&s.cmd),
            )
            .to_lowercase();
            if !terms.iter().all(|t| haystack.contains(t.as_str())) {
                return false;
            }
        }
        true
    }

    /// The rows of `list` that pass, in list order; `host` tells each
    /// host's state (its `active` as [`Self::active_hosts`] tells it of
    /// `list`).
    pub fn apply<'a, S: Borrow<SessionInfo>>(
        &self,
        list: &'a [S],
        host: impl Fn(&str) -> HostState,
    ) -> Vec<&'a SessionInfo> {
        let terms = self.terms();
        list.iter()
            .map(Borrow::borrow)
            .filter(|s| self.matches(s, host(&s.host), &terms))
            .collect()
    }

    /// Puts the filter in its one form, which [`Self::set`],
    /// [`Self::toggle`] and loading a saved filter all end with: `hosts`
    /// trimmed, without empty entries and duplicates (the first kept), and
    /// empty (every host) when it names `all`; `kinds` sorted, without
    /// duplicates. So a host or kind is never listed twice (toggling it
    /// once would leave it shown), `all` is never taken for a host name,
    /// and filters that show the same rows compare equal (`is_default`).
    pub fn normalize(&mut self) {
        let mut hosts: Vec<String> = Vec::with_capacity(self.hosts.len());
        for h in self.hosts.iter().map(|h| h.trim()) {
            if !h.is_empty() && !hosts.iter().any(|x| x == h) {
                hosts.push(h.to_owned());
            }
        }
        if hosts.iter().any(|h| h == ALL_HOSTS) {
            hosts.clear();
        }
        self.hosts = hosts;
        self.kinds.sort();
        self.kinds.dedup();
    }

    /// `set_filter`: `query` takes the text; `running_only`,
    /// `online_only` and `active_only` take true/false; `hosts` and `kinds` take a
    /// comma-separated list (`hosts`: empty or `all` means every host).
    pub fn set(&mut self, field: FilterField, value: &str) -> Result<(), String> {
        match field {
            FilterField::Query => self.query = value.to_owned(),
            FilterField::RunningOnly => {
                self.running_only = parse_bool(value)
                    .ok_or_else(|| format!("running_only: `{value}` is not true or false"))?
            }
            FilterField::OnlineOnly => {
                self.online_only = parse_bool(value)
                    .ok_or_else(|| format!("online_only: `{value}` is not true or false"))?
            }
            FilterField::ActiveOnly => {
                self.active_only = parse_bool(value)
                    .ok_or_else(|| format!("active_only: `{value}` is not true or false"))?
            }
            FilterField::Hosts => self.hosts = parse_list(value),
            FilterField::Kinds => {
                let kinds = parse_list(value)
                    .iter()
                    .map(|k| parse_kind(k))
                    .collect::<Result<Vec<_>, _>>()?;
                self.kinds = kinds.concat();
            }
        }
        self.normalize();
        Ok(())
    }

    /// `toggle_filter`: flips `running_only`, `online_only` or
    /// `active_only`, or adds / removes `value` in `kinds` or `hosts`
    /// (adding `all` to `hosts` empties it: every host).
    pub fn toggle(&mut self, field: FilterField, value: Option<&str>) -> Result<(), String> {
        let value = value.map(str::trim).filter(|v| !v.is_empty());
        match (field, value) {
            (FilterField::RunningOnly, _) => self.running_only = !self.running_only,
            (FilterField::OnlineOnly, _) => self.online_only = !self.online_only,
            (FilterField::ActiveOnly, _) => self.active_only = !self.active_only,
            (FilterField::Kinds, Some(v)) => {
                // A name of several kinds (an earlier version's) toggles
                // them together: off when all are shown, else on.
                let ks = parse_kind(v)?;
                if ks.iter().all(|k| self.kinds.contains(k)) {
                    self.kinds.retain(|k| !ks.contains(k));
                } else {
                    self.kinds.extend_from_slice(ks);
                }
            }
            (FilterField::Hosts, Some(v)) => {
                if let Some(i) = self.hosts.iter().position(|x| x == v) {
                    self.hosts.remove(i);
                } else {
                    self.hosts.push(v.to_owned());
                }
            }
            (FilterField::Kinds | FilterField::Hosts, None) => {
                let field = field.as_str();
                return Err(format!("toggle_filter {field}: needs a `value`"));
            }
            (FilterField::Query, _) => {
                let field = field.as_str();
                return Err(format!("toggle_filter: `{field}` is text; use set_filter"));
            }
        }
        self.normalize();
        Ok(())
    }

    /// `$.filter` as JSON (see [`Self::data`]).
    pub fn to_value<S: Borrow<SessionInfo>>(
        &self,
        list: &[S],
        hosts: &[String],
        labels: &HostLabels,
        hidden: impl Fn(&str) -> bool,
        shown: usize,
    ) -> Value {
        serde_json::to_value(self.data(list, hosts, labels, hidden, shown))
            .expect("the filter serializes")
    }

    /// `$.filter`: the criteria, one flag per kind, the host choice for a
    /// host select (`all`, or the one host chosen) and its options (`all`,
    /// `hosts`: the known hosts, `local` first where there is one; then
    /// hosts seen in the list; named as `labels` says; without the hosts
    /// `hidden` tells, [`HostState::hidden`], unless the filter names
    /// them), and the counts.
    pub fn data<S: Borrow<SessionInfo>>(
        &self,
        list: &[S],
        hosts: &[String],
        labels: &HostLabels,
        hidden: impl Fn(&str) -> bool,
        shown: usize,
    ) -> FilterData<'_> {
        let mut choices = vec![ALL_HOSTS.to_owned()];
        for h in hosts
            .iter()
            .chain(list.iter().map(|s| &s.borrow().host))
            .filter(|h| !hidden(h.as_str()))
            .chain(&self.hosts)
        {
            if !choices.contains(h) {
                choices.push(h.clone());
            }
        }
        let host_choice = match self.hosts.as_slice() {
            [] => ALL_HOSTS.to_owned(),
            [one] => one.clone(),
            many => format!("{} hosts", many.len()),
        };
        let has = |k: SessionKind| self.kinds.contains(&k);
        let host_items = choices
            .iter()
            .filter(|h| *h != ALL_HOSTS)
            .map(|h| HostItemData {
                host: h.clone(),
                label: labels.label(h),
                checked: self.hosts.contains(h),
            })
            .collect();
        FilterData {
            all_hosts: self.hosts.is_empty(),
            host_items,
            query: &self.query,
            hosts: &self.hosts,
            kinds: &self.kinds,
            running_only: self.running_only,
            online_only: self.online_only,
            active_only: self.active_only,
            kind_agent: has(SessionKind::Agent),
            kind_subagent: has(SessionKind::Subagent),
            kind_process: has(SessionKind::Process),
            host_choice,
            host_choices: choices,
            is_default: *self == Filter::default(),
            shown,
            total: list.len(),
            hidden: list.len() - shown.min(list.len()),
        }
    }
}

/// `$.filter`: the session list filter (persisted in
/// `~/.config/babysit-app/state.json`).
#[derive(Debug, Serialize, JsonSchema)]
pub struct FilterData<'a> {
    /// No host restriction (`hosts` is empty).
    all_hosts: bool,
    /// One entry per known host, e.g. for a menu's `for_each`.
    host_items: Vec<HostItemData>,
    /// Whitespace-separated terms, each matched (case-insensitively)
    /// against the id, title and command line.
    query: &'a str,
    /// Hosts shown (empty: every host).
    hosts: &'a [String],
    /// Kinds shown: agent, subagent, process.
    kinds: &'a [SessionKind],
    /// Only running sessions.
    running_only: bool,
    /// Only hosts whose list has not failed.
    online_only: bool,
    /// Only hosts with a running session of a kind shown.
    active_only: bool,
    /// One flag per kind in `kinds`.
    kind_agent: bool,
    kind_subagent: bool,
    kind_process: bool,
    /// `all`, the one host shown, or `N hosts`.
    host_choice: String,
    /// Options for a host select: `all`, `local`, then every known host.
    host_choices: Vec<String>,
    /// The filter equals the default (agent and subagent, running only,
    /// every host).
    is_default: bool,
    /// Rows shown, rows listed, rows hidden by the filter. Rows loaded
    /// only: the ended sessions not read yet (with Running Only on, only
    /// those that are needed are) are not counted.
    shown: usize,
    total: usize,
    hidden: usize,
}

/// A known host in `$.filter.host_items`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct HostItemData {
    host: String,
    /// The host as the app names it (see `$.host_items`).
    label: String,
    /// The filter names this host.
    checked: bool,
}

/// What the app persists between runs (`~/.config/babysit-app/state.json`).
/// Read with [`SavedState::parse`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SavedState {
    pub filter: Filter,
    /// Hosts whose sidebar section is closed.
    pub collapsed_hosts: Vec<String>,
    /// How the sidebar is divided: by host (the default) or by type of
    /// session. Not part of the filter: Reset Filter keeps it.
    #[serde(skip_serializing_if = "GroupBy::is_default")]
    pub group_by: GroupBy,
    /// How each sidebar section's rows are ordered: newest first (the
    /// default) or by label. Not part of the filter: Reset Filter keeps
    /// it.
    #[serde(skip_serializing_if = "SortBy::is_default")]
    pub sort_by: SortBy,
    /// Types of session whose sidebar section is closed (when grouped by
    /// type), by [`crate::sessions::SessionGroup::as_str`]; kept apart
    /// from `collapsed_hosts`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub collapsed_groups: Vec<String>,
    /// The user's sidebar sections (`create_section`), in sidebar order,
    /// each with its sessions. Not part of the filter: Reset Filter keeps
    /// them, and a session babysit no longer lists stays in its section.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<SavedSection>,
    /// The session opened last, reopened at the next start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_session: Option<SavedSession>,
    /// Hosts the user added (`add_host`), followed besides the transport's
    /// own (see [`crate::transport::Transport::base_hosts`]).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
    /// The view a process opens with: the one chosen last.
    #[serde(skip_serializing_if = "SavedView::is_default")]
    pub process_view: SavedView,
    /// Hosts left out while their list is not followed (Hide While
    /// Offline, `hide_host`), in the order they were hidden. Not part of
    /// the filter: Reset Filter keeps them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hidden_hosts: Vec<String>,
    /// Transcripts show the rows of what the agent's own interface does
    /// not display ([`crate::transcript::Item::quiet`]); off (they are
    /// left out) by default.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub show_quiet_records: bool,
    /// Collapsibles the user opened or closed on a session's page (those
    /// with `remember`), the latest last (at most
    /// [`SavedCollapsible::KEPT`]).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub collapsibles: Vec<SavedCollapsible>,
    /// The app's settings (`$.app.settings`): the text size and fonts.
    /// `None` in a state file of a version that kept them in
    /// `settings.json`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<crate::ui::data::AppSettings>,
}

/// A collapsible the user toggled on a session's page, as saved in the
/// state file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedCollapsible {
    pub host: String,
    pub id: String,
    /// The collapsible's node id in the definition.
    pub key: String,
    pub open: bool,
}

impl SavedCollapsible {
    /// How many are kept: the least recently toggled go first.
    pub const KEPT: usize = 500;
}

/// A process's view as saved in the state file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SavedView {
    #[default]
    Log,
    Screen,
}

impl SavedView {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// A sidebar section of the user's as saved in the state file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSection {
    /// Its id (`s1`, `s2`, ...), unique among the sections.
    pub id: String,
    /// Its heading.
    pub name: String,
    /// The section is closed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub collapsed: bool,
    /// Its sessions, in the order they were moved in (each session is in
    /// one section at most).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<SavedSession>,
}

/// A session as saved in the state file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSession {
    pub host: String,
    pub id: String,
}

impl SavedState {
    /// Fields of earlier versions that this one ignores without a word:
    /// `tags` (sessions' color tags, no longer kept) and `bookmarks`
    /// (the Bookmarked section, replaced by `sections`).
    const RETIRED_FIELDS: [&str; 2] = ["tags", "bookmarks"];

    /// Parses a state file field by field, so that a value this version of the app
    /// cannot read (a kind of a newer one, a value of the wrong type) loses
    /// only itself, not every setting: it is left out, and the second
    /// value says why. Missing fields take their defaults, and a retired
    /// field ([`Self::RETIRED_FIELDS`]) is ignored. An error only when the
    /// text is not a JSON object.
    pub fn parse(text: &str) -> Result<(Self, Vec<String>), String> {
        let value: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let Value::Object(fields) = value else {
            return Err("not a JSON object".to_owned());
        };
        let mut known = vec![
            "filter",
            "collapsed_hosts",
            "group_by",
            "sort_by",
            "collapsed_groups",
            "sections",
            "last_session",
            "hosts",
            "process_view",
            "hidden_hosts",
            "show_quiet_records",
            "collapsibles",
            "settings",
        ];
        known.extend(Self::RETIRED_FIELDS);
        let mut dropped = unknown_keys(&fields, &known, "");
        let state = Self {
            filter: fields
                .get("filter")
                .map(|v| Filter::from_value_lenient(v, &mut dropped))
                .unwrap_or_default(),
            collapsed_hosts: field(&fields, "collapsed_hosts", "collapsed_hosts", &mut dropped)
                .unwrap_or_default(),
            group_by: field(&fields, "group_by", "group_by", &mut dropped).unwrap_or_default(),
            sort_by: field(&fields, "sort_by", "sort_by", &mut dropped).unwrap_or_default(),
            collapsed_groups: field(
                &fields,
                "collapsed_groups",
                "collapsed_groups",
                &mut dropped,
            )
            .unwrap_or_default(),
            sections: field(&fields, "sections", "sections", &mut dropped).unwrap_or_default(),
            last_session: field::<Option<SavedSession>>(
                &fields,
                "last_session",
                "last_session",
                &mut dropped,
            )
            .flatten(),
            hosts: field(&fields, "hosts", "hosts", &mut dropped).unwrap_or_default(),
            process_view: field(&fields, "process_view", "process_view", &mut dropped)
                .unwrap_or_default(),
            hidden_hosts: field(&fields, "hidden_hosts", "hidden_hosts", &mut dropped)
                .unwrap_or_default(),
            show_quiet_records: field(
                &fields,
                "show_quiet_records",
                "show_quiet_records",
                &mut dropped,
            )
            .unwrap_or_default(),
            collapsibles: field(&fields, "collapsibles", "collapsibles", &mut dropped)
                .unwrap_or_default(),
            settings: field::<crate::ui::data::AppSettings>(
                &fields,
                "settings",
                "settings",
                &mut dropped,
            )
            .map(crate::ui::data::AppSettings::normalized),
        };
        Ok((state, dropped))
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("serializable") + "\n"
    }
}

/// Why the keys of `fields` other than `known` are left out (a newer
/// version's), each named after `prefix`.
fn unknown_keys(fields: &Map<String, Value>, known: &[&str], prefix: &str) -> Vec<String> {
    fields
        .keys()
        .filter(|k| !known.contains(&k.as_str()))
        .map(|k| format!("{prefix}{k}: not known to this version"))
        .collect()
}

/// `fields[key]` as a `T`: `None` when it is missing, or when it cannot be
/// read, which adds why (naming it `what`) to `dropped`.
fn field<T: DeserializeOwned>(
    fields: &Map<String, Value>,
    key: &str,
    what: &str,
    dropped: &mut Vec<String>,
) -> Option<T> {
    let v = fields.get(key)?;
    serde_json::from_value(v.clone())
        .map_err(|e| dropped.push(format!("{what}: {e}")))
        .ok()
}

impl Filter {
    /// Filter fields of earlier versions that this one ignores without a
    /// word: `namespace` (a namespace prefix; the app no longer uses
    /// babysit's namespaces).
    const RETIRED_FIELDS: [&str; 1] = ["namespace"];

    /// A state file's `filter`, field by field (see [`SavedState::parse`]):
    /// a kind this version of the app does not know is left out of `kinds`,
    /// and a retired field ([`Self::RETIRED_FIELDS`]) is ignored. The
    /// result is normalized ([`Self::normalize`]).
    fn from_value_lenient(value: &Value, dropped: &mut Vec<String>) -> Self {
        let mut f = Filter::default();
        let Some(fields) = value.as_object() else {
            dropped.push("filter: not an object".to_owned());
            return f;
        };
        let mut known = vec![
            "query",
            "hosts",
            "kinds",
            "running_only",
            "online_only",
            "active_only",
        ];
        known.extend(Self::RETIRED_FIELDS);
        dropped.extend(unknown_keys(fields, &known, "filter."));
        if let Some(query) = field(fields, "query", "filter.query", dropped) {
            f.query = query;
        }
        if let Some(hosts) = field(fields, "hosts", "filter.hosts", dropped) {
            f.hosts = hosts;
        }
        match fields.get("kinds").map(Value::as_array) {
            None => {}
            Some(None) => dropped.push("filter.kinds: not an array".to_owned()),
            Some(Some(kinds)) => {
                // Names of earlier versions are migrated (`deck`: agent,
                // `pi_rpc`: subagent, `claude`: both).
                f.kinds = kinds
                    .iter()
                    .filter_map(|k| match k.as_str().map(SessionKind::parse_names) {
                        Some(Some(ks)) => Some(ks),
                        _ => {
                            dropped.push(format!("filter.kinds: unknown session kind {k}"));
                            None
                        }
                    })
                    .flatten()
                    .copied()
                    .collect();
            }
        }
        if let Some(running_only) = field(fields, "running_only", "filter.running_only", dropped) {
            f.running_only = running_only;
        }
        if let Some(online_only) = field(fields, "online_only", "filter.online_only", dropped) {
            f.online_only = online_only;
        }
        if let Some(active_only) = field(fields, "active_only", "filter.active_only", dropped) {
            f.active_only = active_only;
        }
        f.normalize();
        f
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::parse_list as parse_rows;
    use serde_json::json;

    /// A row as babysit lists it: `ns` stays in its `raw` (the app does
    /// not read namespaces); `parent` is the session it was started from.
    fn row(
        host: &str,
        id: &str,
        (ns, parent): (&str, Option<&str>),
        state: &str,
        cmd: &[&str],
    ) -> SessionInfo {
        SessionInfo::from_value(json!({
            "host": host, "id": id, "namespace": ns, "parent": parent, "state": state,
            "cmd": cmd,
        }))
        .unwrap()
    }

    fn rows() -> Vec<SessionInfo> {
        let wrap = "stty -icanon -echo 2>/dev/null; exec \"$0\" \"$@\"";
        vec![
            row(
                "local",
                "deck1",
                ("pi-rpc", None),
                "running",
                &["pi", "--mode", "rpc"],
            ),
            row(
                "ts://a",
                "deck2",
                ("default", None),
                "killed",
                &["pi", "--mode", "rpc"],
            ),
            row(
                "ts://a",
                "worker-7",
                ("pi/0001", Some("deck1")),
                "running",
                &["sh", "-c", wrap, "pi", "--mode", "rpc"],
            ),
            row(
                "ts://b",
                "build",
                ("pi/0001", Some("deck1")),
                "running",
                &["cargo", "build", "--release"],
            ),
            row(
                "local",
                "sleepy",
                ("tests", None),
                "exited",
                &["sleep", "600"],
            ),
        ]
    }

    /// The rows `f` shows of `list`, `offline` telling the hosts whose
    /// list failed.
    fn ids_with(f: &Filter, list: &[SessionInfo], offline: impl Fn(&str) -> bool) -> Vec<String> {
        let active = f.active_hosts(list);
        let state = |h: &str| HostState {
            offline: offline(h),
            active: active.contains(h),
            hidden: false,
        };
        f.apply(list, state).iter().map(|s| s.id.clone()).collect()
    }

    fn ids(f: &Filter, list: &[SessionInfo]) -> Vec<String> {
        ids_with(f, list, |_| false)
    }

    fn all() -> Filter {
        Filter {
            kinds: SessionKind::ALL.to_vec(),
            running_only: false,
            ..Filter::default()
        }
    }

    #[test]
    fn default_shows_running_pi_rpc_sessions() {
        let list = rows();
        assert_eq!(ids(&Filter::default(), &list), ["deck1", "worker-7"]);
        assert_eq!(ids(&all(), &list).len(), list.len());
    }

    #[test]
    fn each_criterion() {
        let list = rows();
        let mut f = all();
        f.running_only = true;
        assert_eq!(ids(&f, &list), ["deck1", "worker-7", "build"]);

        let mut f = all();
        f.kinds = vec![SessionKind::Process];
        assert_eq!(ids(&f, &list), ["build", "sleepy"]);
        f.kinds.clear();
        assert!(ids(&f, &list).is_empty(), "no kinds: nothing");

        let mut f = all();
        f.hosts = vec!["ts://a".into()];
        assert_eq!(ids(&f, &list), ["deck2", "worker-7"]);
        f.hosts.push("local".into());
        assert_eq!(ids(&f, &list).len(), 4);

        // Online Only leaves out the hosts whose list failed, together
        // with the hosts the filter names.
        let online_ids = |f: &Filter| ids_with(f, &list, |h| h == "ts://a");
        let mut f = all();
        assert_eq!(online_ids(&f).len(), list.len(), "off: every host");
        f.online_only = true;
        assert_eq!(online_ids(&f), ["deck1", "build", "sleepy"]);
        let offline = HostState {
            offline: true,
            active: true,
            hidden: false,
        };
        let online = HostState {
            offline: false,
            active: true,
            hidden: false,
        };
        assert!(!f.shows_host("ts://a", offline));
        assert!(f.shows_host("ts://b", online));
        f.hosts = vec!["ts://a".into(), "local".into()];
        assert_eq!(online_ids(&f), ["deck1", "sleepy"]);
        assert!(!f.shows_host("ts://b", online), "not a named host");

        // Active Only leaves out the hosts without a running session of
        // a kind shown, ended rows included; the query does not count.
        let mut f = all();
        f.active_only = true;
        assert_eq!(
            f.active_hosts(&list),
            BTreeSet::from(["local", "ts://a", "ts://b"])
        );
        assert_eq!(
            ids(&f, &list).len(),
            list.len(),
            "ended rows of active hosts"
        );
        f.query = "sleepy".into();
        assert_eq!(ids(&f, &list), ["sleepy"], "the query does not count");
        f.query.clear();
        f.kinds = vec![SessionKind::Process];
        assert_eq!(f.active_hosts(&list), BTreeSet::from(["ts://b"]));
        assert_eq!(ids(&f, &list), ["build"], "local runs no process");
        assert!(!f.shows_host("local", HostState::default()));
        assert!(f.shows_host("local", online));
        let mut f = all();
        f.active_only = true;
        f.online_only = true;
        f.kinds = vec![SessionKind::Process];
        assert_eq!(online_ids(&f), ["build"], "both");

        // A hidden host is left out whatever the filter says.
        let hidden = HostState {
            hidden: true,
            ..online
        };
        let f = all();
        assert!(!f.shows_host("ts://a", hidden));
        let shown: Vec<&str> = f
            .apply(&list, |h| HostState {
                hidden: h == "ts://a",
                ..online
            })
            .iter()
            .map(|s| s.id.as_str())
            .collect();
        assert_eq!(shown, ["deck1", "build", "sleepy"]);

        let mut f = all();
        // id and command (exec wrapper or not), case-insensitive; every
        // term must match.
        f.query = "WORKER".into();
        assert_eq!(ids(&f, &list), ["worker-7"]);
        f.query = "release".into();
        assert_eq!(ids(&f, &list), ["build"]);
        f.query = "sleepy 600".into();
        assert_eq!(ids(&f, &list), ["sleepy"]);
        f.query = "pi --mode".into();
        assert_eq!(ids(&f, &list), ["deck1", "deck2", "worker-7"]);
        f.query = "build release".into();
        assert_eq!(ids(&f, &list), ["build"], "id and command");
        for ns in ["tests", "pi-rpc", "pi/0001"] {
            f.query = ns.into();
            assert!(ids(&f, &list).is_empty(), "the namespace is not searched");
        }
        f.query = "stty".into();
        assert!(
            ids(&f, &list).is_empty(),
            "the exec wrapper is not searched"
        );
        f.query = "   ".into();
        assert_eq!(ids(&f, &list).len(), list.len());
        // The title too.
        let mut titled = list.clone();
        titled[0].title = Some("Fix the Flaky Test".into());
        f.query = "flaky".into();
        assert_eq!(ids(&f, &titled), [titled[0].id.clone()]);
    }

    #[test]
    fn set_and_toggle() {
        use FilterField::*;
        let mut f = Filter::default();
        f.set(Query, "abc").unwrap();
        f.set(RunningOnly, "false").unwrap();
        f.set(Hosts, "ts://a, local").unwrap();
        f.set(Kinds, "process,deck,deck").unwrap();
        assert_eq!(f.query, "abc");
        assert!(!f.running_only);
        assert_eq!(f.hosts, ["ts://a", "local"]);
        assert_eq!(f.kinds, [SessionKind::Agent, SessionKind::Process]);
        f.set(Hosts, "all").unwrap();
        assert!(f.hosts.is_empty());
        assert!(f.set(RunningOnly, "maybe").is_err());
        assert!(f.set(Kinds, "deck,robot").is_err());

        f.toggle(RunningOnly, None).unwrap();
        assert!(f.running_only);
        f.set(OnlineOnly, "on").unwrap();
        assert!(f.online_only);
        f.toggle(OnlineOnly, None).unwrap();
        assert!(!f.online_only);
        assert!(f.set(OnlineOnly, "maybe").is_err());
        f.set(ActiveOnly, "yes").unwrap();
        assert!(f.active_only);
        f.toggle(ActiveOnly, None).unwrap();
        assert!(!f.active_only);
        assert!(f.set(ActiveOnly, "maybe").is_err());
        f.toggle(Kinds, Some("deck")).unwrap();
        assert_eq!(f.kinds, [SessionKind::Process]);
        f.toggle(Kinds, Some("pi_rpc")).unwrap();
        assert_eq!(f.kinds, [SessionKind::Subagent, SessionKind::Process]);
        f.toggle(Hosts, Some("ts://b")).unwrap();
        f.toggle(Hosts, Some("local")).unwrap();
        f.toggle(Hosts, Some("ts://b")).unwrap();
        assert_eq!(f.hosts, ["local"]);
        assert!(f.toggle(Kinds, None).is_err());
        assert!(f.toggle(Query, Some("x")).is_err());
        // Unknown fields are not a `FilterField`.
        assert!(serde_json::from_value::<FilterField>(json!("color")).is_err());
        assert!(serde_json::from_value::<FilterField>(json!("namespace")).is_err());
        assert_eq!(
            serde_json::from_value::<FilterField>(json!("running_only")).unwrap(),
            RunningOnly
        );
    }

    /// `set`, `toggle` and a loaded state file give the one normal form:
    /// no host or kind twice, kinds sorted, `all` meaning every host.
    #[test]
    fn set_toggle_and_loading_normalize() {
        use FilterField::*;
        let mut f = Filter::default();
        f.set(Hosts, "ts://a, local, ts://a").unwrap();
        assert_eq!(f.hosts, ["ts://a", "local"]);
        f.set(Hosts, "ts://a, all").unwrap();
        assert!(f.hosts.is_empty());
        // Toggling `all` in shows every host, not a host named `all`.
        f.set(Hosts, "ts://a").unwrap();
        f.toggle(Hosts, Some(" all ")).unwrap();
        assert!(f.hosts.is_empty());
        f.toggle(Hosts, Some("all")).unwrap();
        assert!(f.hosts.is_empty());
        f.toggle(Hosts, Some(" ts://b ")).unwrap();
        assert_eq!(f.hosts, ["ts://b"]);
        f.set(Kinds, "process, deck, process").unwrap();
        assert_eq!(f.kinds, [SessionKind::Agent, SessionKind::Process]);
        // An earlier version's name of two kinds toggles both: on, as one
        // was off; then off.
        f.toggle(Kinds, Some("claude")).unwrap();
        assert_eq!(
            f.kinds,
            [
                SessionKind::Agent,
                SessionKind::Subagent,
                SessionKind::Process
            ]
        );
        f.toggle(Kinds, Some("claude")).unwrap();
        assert_eq!(f.kinds, [SessionKind::Process]);
        f.set(Kinds, "agent,subagent").unwrap();
        assert_eq!(f.kinds, Filter::default().kinds);

        // A state file written by hand (or by an older version) that lists
        // a host or kind twice: one toggle removes it.
        let (state, dropped) = SavedState::parse(
            r#"{"filter": {"hosts": ["ts://a", " ts://a ", "", "local"],
                "kinds": ["process", "deck", "process"]}}"#,
        )
        .unwrap();
        assert!(dropped.is_empty(), "{dropped:?}");
        let mut f = state.filter;
        assert_eq!(f.hosts, ["ts://a", "local"]);
        assert_eq!(f.kinds, [SessionKind::Agent, SessionKind::Process]);
        f.toggle(Hosts, Some("ts://a")).unwrap();
        f.toggle(Kinds, Some("process")).unwrap();
        assert_eq!(f.hosts, ["local"]);
        assert_eq!(f.kinds, [SessionKind::Agent]);
        let (state, _) = SavedState::parse(
            r#"{"filter": {"hosts": ["local", "all"],
            "kinds": ["claude", "pi_rpc", "deck"]}}"#,
        )
        .unwrap();
        assert_eq!(state.filter, Filter::default());
    }

    #[test]
    fn data_model() {
        let list = rows();
        let f = Filter::default();
        let shown = ids(&f, &list).len();
        let mut labels = HostLabels::default();
        labels.set("ts://c", Some("Cloud"));
        let hosts = ["local".into(), "ts://a".into(), "ts://c".into()];
        let v = f.to_value(&list, &hosts, &labels, |_| false, shown);
        assert_eq!(v["kind_agent"], true);
        assert_eq!(v["kind_subagent"], true);
        assert_eq!(v["kind_process"], false);
        assert_eq!(v["kinds"], json!(["agent", "subagent"]));
        assert_eq!(v["running_only"], true);
        assert_eq!(v["online_only"], false);
        assert_eq!(v["active_only"], false);
        assert_eq!(v["host_choice"], "all");
        assert_eq!(
            v["host_choices"],
            json!(["all", "local", "ts://a", "ts://c", "ts://b"])
        );
        // The host items are named as the app names the hosts.
        let names: Vec<&str> = v["host_items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["label"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["This Mac", "a", "Cloud", "b"]);
        assert_eq!(v["is_default"], true);
        assert_eq!(
            (v["shown"].clone(), v["total"].clone(), v["hidden"].clone()),
            (json!(2), json!(5), json!(3))
        );
        // Hidden hosts are left out of the host choices, unless the
        // filter names them.
        let hidden = |h: &str| h == "ts://a" || h == "ts://c";
        let v = f.to_value(&list, &hosts, &labels, hidden, shown);
        assert_eq!(v["host_choices"], json!(["all", "local", "ts://b"]));
        let mut named = f.clone();
        named.hosts = vec!["ts://c".into()];
        let v = named.to_value(&list, &hosts, &labels, hidden, 0);
        assert_eq!(
            v["host_choices"],
            json!(["all", "local", "ts://b", "ts://c"])
        );
        let mut f = f;
        f.hosts = vec!["ts://z".into()];
        let v = f.to_value(&list, &[], &HostLabels::default(), |_| false, 0);
        assert_eq!(v["host_choice"], "ts://z");
        assert!(
            v["host_choices"]
                .as_array()
                .unwrap()
                .contains(&json!("ts://z"))
        );
        assert_eq!(v["is_default"], false);
    }

    #[test]
    fn state_round_trip_and_defaults() {
        let mut s = SavedState::default();
        s.filter.query = "x".into();
        s.filter.kinds = vec![SessionKind::Process];
        let parse = |text: &str| {
            SavedState::parse(text).map(|(s, dropped)| {
                assert!(dropped.is_empty(), "{dropped:?}");
                s
            })
        };
        assert_eq!(parse(&s.to_json()).unwrap(), s);
        // Missing fields take defaults.
        let partial = parse(r#"{"filter": {"query": "q"}}"#).unwrap();
        assert_eq!(partial.filter.query, "q");
        assert_eq!(partial.filter.kinds, Filter::default().kinds);
        assert!(partial.filter.running_only);
        assert!(!partial.filter.online_only);
        assert!(!partial.filter.active_only);
        assert_eq!(parse("{}").unwrap(), SavedState::default());
        let online = parse(r#"{"filter": {"online_only": true}}"#).unwrap();
        assert!(online.filter.online_only);
        assert_ne!(online.filter, Filter::default());
        let active = parse(r#"{"filter": {"active_only": true}}"#).unwrap();
        assert!(active.filter.active_only);
        assert_ne!(active.filter, Filter::default());
        // Hidden hosts are kept beside the filter, and written only when
        // there are some.
        let hidden = parse(r#"{"hidden_hosts": ["ts://gone", "ts://old"]}"#).unwrap();
        assert_eq!(hidden.hidden_hosts, ["ts://gone", "ts://old"]);
        assert_eq!(hidden.filter, Filter::default());
        assert_eq!(parse(&hidden.to_json()).unwrap(), hidden);
        assert!(!SavedState::default().to_json().contains("hidden_hosts"));
        // Grouping by type and its closed sections are kept beside the
        // filter, and written only when not the default.
        let json = SavedState::default().to_json();
        assert!(!json.contains("group_by"), "{json}");
        assert!(!json.contains("collapsed_groups"), "{json}");
        let grouped = parse(
            r#"{"group_by": "kind", "collapsed_groups": ["subagents"],
                "collapsed_hosts": ["ts://a"]}"#,
        )
        .unwrap();
        assert_eq!(grouped.group_by, GroupBy::Kind);
        assert_eq!(grouped.collapsed_groups, ["subagents"]);
        assert_eq!(grouped.collapsed_hosts, ["ts://a"]);
        assert_eq!(grouped.filter, Filter::default());
        assert_eq!(parse(&grouped.to_json()).unwrap(), grouped);
        assert!(grouped.to_json().contains(r#""group_by": "kind""#));
        let host = parse(r#"{"group_by": "host"}"#).unwrap();
        assert_eq!(host, SavedState::default());
        let by_parent = parse(r#"{"group_by": "parent"}"#).unwrap();
        assert_eq!(by_parent.group_by, GroupBy::Parent);
        assert!(by_parent.to_json().contains(r#""group_by": "parent""#));
        // A filter saved with the kinds named after the agent (earlier
        // versions) is migrated to the roles: pi's agents and subagents
        // are the default's kinds now.
        let old = parse(r#"{"filter": {"kinds": ["deck", "pi_rpc"]}}"#).unwrap();
        assert_eq!(
            old.filter.kinds,
            [SessionKind::Agent, SessionKind::Subagent]
        );
        assert_eq!(old.filter, Filter::default());
        assert!(old.to_json().contains(r#""agent""#));
        // A filter saved with a namespace prefix (earlier versions) loads
        // the rest as saved; the namespace is ignored without a word, and
        // is not written again.
        let old = parse(
            r#"{"filter": {"query": "q", "kinds": ["deck"], "running_only": false,
                "namespace": "pi-rpc"}, "collapsed_hosts": ["ts://a"]}"#,
        )
        .unwrap();
        assert_eq!(old.filter.query, "q");
        assert_eq!(old.filter.kinds, [SessionKind::Agent]);
        assert!(!old.filter.running_only);
        assert_eq!(old.collapsed_hosts, ["ts://a"]);
        assert!(!old.to_json().contains("namespace"));
        let empty = parse(r#"{"filter": {"namespace": ""}}"#).unwrap();
        assert_eq!(empty.filter, Filter::default());
        // Kinds of earlier versions are migrated: `claude` was both an
        // agent and a subagent.
        let claude = parse(r#"{"filter": {"kinds": ["claude"]}}"#).unwrap();
        assert_eq!(
            claude.filter.kinds,
            [SessionKind::Agent, SessionKind::Subagent]
        );
        let (s, dropped) =
            SavedState::parse(r#"{"filter": {"kinds": ["process", "pi_rpc", "robot", 3]}}"#)
                .unwrap();
        assert_eq!(
            s.filter.kinds,
            [SessionKind::Subagent, SessionKind::Process]
        );
        assert_eq!(dropped.len(), 2, "{dropped:?}");
        assert!(!s.to_json().contains("pi_rpc"));
        assert!(SavedState::parse("nope").is_err());
        assert!(SavedState::parse("[]").is_err());
    }

    /// A state file of a version with color tags loads as saved: its
    /// `tags` are ignored without a word, and not written again.
    #[test]
    fn color_tags_of_earlier_versions_are_ignored() {
        let text = r#"{
            "filter": {"query": "q", "kinds": ["deck"], "running_only": false},
            "collapsed_hosts": ["ts://a"],
            "last_session": {"host": "local", "id": "s1"},
            "tags": {
                "local/s1": {"color": "red", "seen": 1},
                "ts://a/s2": {"color": "teal"}
            },
            "hosts": ["ts://b"]
        }"#;
        let (s, dropped) = SavedState::parse(text).unwrap();
        assert!(dropped.is_empty(), "{dropped:?}");
        assert_eq!(s.filter.query, "q");
        assert_eq!(s.filter.kinds, [SessionKind::Agent]);
        assert!(!s.filter.running_only);
        assert_eq!(s.collapsed_hosts, ["ts://a"]);
        assert_eq!(
            s.last_session,
            Some(SavedSession {
                host: "local".into(),
                id: "s1".into()
            })
        );
        assert_eq!(s.hosts, ["ts://b"]);
        assert!(!s.to_json().contains("tags"));
    }

    /// A value this version of the app cannot read (e.g. written by a newer one) loses
    /// only itself: the other settings and kinds stay.
    #[test]
    fn unreadable_values_lose_only_themselves() {
        let text = r#"{
            "filter": {"query": "q", "kinds": ["deck", "robot"], "running_only": "yes"},
            "collapsed_hosts": ["ts://a"],
            "group_by": "color",
            "collapsed_groups": ["agents"],
            "last_session": {"host": "local"},
            "future": 1
        }"#;
        let (s, dropped) = SavedState::parse(text).unwrap();
        assert_eq!(s.filter.query, "q");
        assert_eq!(s.filter.kinds, [SessionKind::Agent]);
        assert!(s.filter.running_only, "the default");
        assert_eq!(s.collapsed_hosts, ["ts://a"]);
        assert_eq!(s.group_by, GroupBy::Host, "the default");
        assert_eq!(s.collapsed_groups, ["agents"]);
        assert_eq!(s.last_session, None);
        // robot, running_only, group_by, last_session and future.
        assert_eq!(dropped.len(), 5, "{dropped:?}");
    }

    #[test]
    fn recorded_list_default_filter() {
        let list = parse_rows(include_bytes!(
            "../tests/fixtures/babysit-list-all-kinds.json"
        ))
        .unwrap();
        let shown = Filter::default().apply(&list, |_| HostState::default());
        assert!(!shown.is_empty());
        assert!(
            shown
                .iter()
                .all(|s| s.is_running() && classify(s) != SessionKind::Process)
        );
        assert!(shown.iter().any(|s| s.host != "local"), "across hosts");
    }
}

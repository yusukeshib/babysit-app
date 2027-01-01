//! Publishing the data model: what changed since the last revision
//! (dirty tracking), and the patches built from it rather than from a full
//! rebuild and diff, with the same result.
//!
//! Each client reads its own optional fields of `$` ([`DataUses`], see
//! [`super::Method::Uses`]): the data model is published once for each
//! set of fields a subscriber reads (a [`View`] with its own cache), and
//! each subscriber gets its set's patch. Revisions are the engine's: a
//! revision is made when any set changed (or the header did), and every
//! subscriber gets every revision (an empty patch when its set did not
//! change). With one set of fields (the window alone), this is publishing
//! as if there were no others.
//!
//! Each revision also says who took the actions in it
//! ([`super::Actor`]): those of the actions taken since the revision
//! before.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Weak;
use std::time::Duration;

use async_executor::Task;
use async_io::Timer;
use futures::StreamExt as _;
use futures::channel::mpsc;
use serde_json::{Value, json};

use super::data::RowId;
use super::events::Backlog;
use super::handle::ClientId;
use super::open::OpenSession;
use super::{Actor, Engine, Event, Op, Reply, SessionHeader, patch};
use crate::filter::Filter;
use crate::host_labels::HostLabels;
use crate::transport::{SessionInfo, SessionRef};
use crate::ui::DataUses;

/// Changes are published at most this often (about 30 per second).
const PUBLISH_INTERVAL: Duration = Duration::from_millis(33);

/// What was published, and to whom.
pub(super) struct Publishing {
    /// The data model changed since the last revision.
    dirty: bool,
    /// The publisher has been kicked and has not published yet.
    kicked: bool,
    kick: mpsc::UnboundedSender<()>,
    kick_rx: Option<mpsc::UnboundedReceiver<()>>,
    pub(super) task: Option<Task<()>>,
    /// The data model at revision `rev`, once for each set of fields the
    /// subscribers read (without subscribers, the sets kept from before).
    views: Vec<View>,
    pub(super) rev: u64,
    /// The header of revision `rev`.
    pub(super) header: SessionHeader,
    pub(super) subscribers: Vec<Subscriber>,
    /// Who took the actions since revision `rev`.
    pending_actors: Vec<Actor>,
    /// Who took the actions of revision `rev`.
    actors: Vec<Actor>,
    /// State requests waiting for a revision
    /// ([`super::Method::State`]'s `min_rev`): the revision, the fields
    /// and the reply.
    pub(super) waiting: Vec<(u64, DataUses, Reply)>,
}

/// The data model as published with the optional fields in `uses`.
struct View {
    uses: DataUses,
    /// The session its keys that speak of one session speak of (`None`:
    /// the shown one).
    session: Option<SessionRef>,
    value: Value,
    /// What `value` was built from (see [`Engine::changes`]).
    cache: PublishCache,
}

impl View {
    fn new(uses: DataUses, value: Value) -> Self {
        Self {
            uses,
            session: None,
            value,
            cache: PublishCache::default(),
        }
    }
}

/// A subscription.
pub(super) struct Subscriber {
    client: ClientId,
    /// The fields it got last: when its client reads others, its next
    /// patch goes from these to those.
    uses: DataUses,
    tx: mpsc::UnboundedSender<Event>,
    /// What waits for it, when it is a window (see [`super::events`]).
    backlog: Option<Backlog>,
    /// The session it names (shown or not), and what it got last:
    /// its `$` speaks of that session (see [`Engine::data_for`]).
    session: Option<SessionRef>,
    /// What it got last, when it names a session.
    view: Option<View>,
}

impl Subscriber {
    /// Sends `patch`, unless it is a window with too much waiting already
    /// (see [`Engine::catch_up`]). False when it has ended.
    fn send(&self, patch: Event) -> bool {
        if self.backlog.as_ref().is_some_and(|b| !b.admit(&patch)) {
            return !self.tx.is_closed();
        }
        self.tx.unbounded_send(patch).is_ok()
    }
}

impl Publishing {
    pub(super) fn new() -> Self {
        let (kick, kick_rx) = mpsc::unbounded();
        Self {
            dirty: false,
            kicked: false,
            kick,
            kick_rx: Some(kick_rx),
            task: None,
            views: Vec::new(),
            rev: 0,
            header: SessionHeader::default(),
            subscribers: Vec::new(),
            pending_actors: Vec::new(),
            actors: Vec::new(),
            waiting: Vec::new(),
        }
    }

    /// Revision 0 is `data`, with every field.
    pub(super) fn start(&mut self, data: Value) {
        self.views = vec![View::new(DataUses::ALL, data)];
    }

    /// `actor` takes an action: the next revision names it.
    pub(super) fn took_action(&mut self, actor: &Actor) {
        if !self.pending_actors.contains(actor) {
            self.pending_actors.push(actor.clone());
        }
    }

    /// The data model published with the fields in `uses`.
    #[cfg(test)]
    pub(super) fn published(&self, uses: DataUses) -> Option<&Value> {
        self.views.iter().find(|v| v.uses == uses).map(|v| &v.value)
    }

    /// How many rows of `$.all_sessions` were built, and how many sessions
    /// classified for it, so far.
    #[cfg(test)]
    pub(super) fn all_sessions_work(&self, uses: DataUses) -> (usize, usize) {
        let all = &self.views[self.view(uses).expect("a view")].cache.all;
        (all.built, all.order.classified)
    }

    /// The sessions subscriptions that have not ended name.
    pub(super) fn named(&self) -> impl Iterator<Item = &SessionRef> {
        let open = self.subscribers.iter().filter(|s| !s.tx.is_closed());
        open.filter_map(|s| s.session.as_ref())
    }

    /// Whether a subscription that has not ended names `session`.
    pub(super) fn names(&self, session: &SessionRef) -> bool {
        self.subscribers
            .iter()
            .any(|s| !s.tx.is_closed() && s.session.as_ref() == Some(session))
    }

    fn view(&self, uses: DataUses) -> Option<usize> {
        self.views.iter().position(|v| v.uses == uses)
    }
}

/// What `$.filter` is built from.
#[derive(Debug, Clone, PartialEq)]
struct ListInputs {
    rules: Option<std::sync::Arc<crate::sessions::ListRules>>,
    /// [`super::list::SessionList::list_rev`].
    list_rev: u64,
    filter: Filter,
    /// [`super::list::SessionList::host_options`].
    hosts: Vec<String>,
    /// The hosts whose list cannot be read, with why (their host rows'
    /// `offline` and `error`), which change without the list; Online
    /// Only leaves them out.
    host_errors: std::collections::BTreeMap<String, String>,
    /// The names the user gave hosts (host rows' and host items' labels).
    host_labels: HostLabels,
    /// The hidden hosts (host rows' `hidden`); with `connected_hosts`,
    /// which of them are left out.
    hidden_hosts: Vec<String>,
    /// The hosts whose list is followed (their host rows' `connected`
    /// and `connecting`; a hidden host shows while its list is).
    connected_hosts: std::collections::BTreeSet<String>,
}

/// What `$.sessions` is built from (with [`DataUses::session_raw`], which
/// is the view's).
#[derive(Debug, Clone, PartialEq)]
struct SidebarInputs {
    list: ListInputs,
    /// The hosts whose section is closed.
    collapsed: Vec<String>,
    /// By host, by type or by parent, and the types whose section is closed.
    group_by: crate::sessions::GroupBy,
    sort_by: crate::sessions::SortBy,
    collapsed_groups: Vec<String>,
    /// The groups the plugins name.
    groups: std::sync::Arc<Vec<crate::sessions::ListGroup>>,
    selected: Option<SessionRef>,
    /// The session whose Stop waits for its confirmation.
    stop_pending: Option<SessionRef>,
    /// The sessions that need attention (a dialog waits).
    attention: Vec<SessionRef>,
}

/// A row of `$.all_sessions`: the address of its session's row, which
/// [`AllRows::order`] holds, and what it shows that is not in there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct AllRowId {
    row: usize,
    shown: bool,
    selected: bool,
    stop_pending: bool,
    attention: bool,
    /// The index of its group's id in [`AllCommon`].
    group: Option<usize>,
}

/// The names of hosts, this machine, and the ids of the plugins' groups.
type AllCommon = (HostLabels, Option<String>, Vec<String>);

/// What `$.all_sessions` was built from.
#[derive(Debug, Default)]
struct AllRows {
    order: crate::sessions::AllOrder,
    /// The id of each row (`None`: build it again).
    ids: Vec<Option<AllRowId>>,
    /// What every row shows.
    common: Option<AllCommon>,
    /// How many rows were built so far.
    #[cfg(test)]
    built: usize,
}

/// What the published data model was built from (see [`Engine::changes`]).
/// `None`: build it again.
#[derive(Debug, Default)]
struct PublishCache {
    /// The optional fields the data model has (`None`: not built yet).
    uses: Option<DataUses>,
    /// The id of each row of `$.current.items`.
    rows: Vec<Option<RowId>>,
    sidebar: Option<SidebarInputs>,
    all: AllRows,
    filter: Option<ListInputs>,
    /// What `$.children` was built from: the list, the open session, the
    /// clock and the names of hosts.
    children: Option<(u64, Option<SessionRef>, u64, HostLabels)>,
    /// The log's revision (`None`: no log), and whether its lines were
    /// left out.
    log: Option<(Option<super::data::LogRevision>, bool)>,
}

impl Engine {
    /// Starts the publisher.
    pub(super) fn start_publisher(&mut self) {
        let kick_rx = self.publishing.kick_rx.take().expect("started once");
        self.publishing.task = Some(self.spawn_task(|weak| publisher(weak, kick_rx)));
    }

    /// The data model changed: publish it soon, and write what the store
    /// keeps of it (see [`super::store`]).
    pub(super) fn mark(&mut self) {
        // Whatever changed may need ended rows (the filter, an open, an
        // outbox entry, a kept dialog).
        self.want_ended_rows();
        self.store_touched();
        let p = &mut self.publishing;
        p.dirty = true;
        if !p.kicked {
            p.kicked = true;
            let _ = p.kick.unbounded_send(());
        }
    }

    /// Publishes the changes since the last revision as one patch for
    /// each set of fields the subscribers read (see the module's doc).
    pub(super) fn publish(&mut self) {
        self.publishing.kicked = false;
        if !self.publishing.dirty {
            return;
        }
        self.publishing.dirty = false;
        let gone: Vec<SessionRef> = self
            .publishing
            .subscribers
            .iter()
            .filter(|s| s.tx.is_closed())
            .filter_map(|s| s.session.clone())
            .collect();
        for s in &gone {
            self.hold_connection(s, false);
        }
        self.publishing.subscribers.retain(|s| !s.tx.is_closed());
        // The fields each subscriber's client reads now, each set once.
        let mut wanted: Vec<DataUses> = Vec::new();
        for s in &self.publishing.subscribers {
            let uses = self.client_uses(s.client);
            if !wanted.contains(&uses) {
                wanted.push(uses);
            }
        }
        // What the subscribers whose client reads other fields now had.
        let mut switched: Vec<(DataUses, Value)> = Vec::new();
        for s in &self.publishing.subscribers {
            if s.uses != self.client_uses(s.client)
                && !switched.iter().any(|(u, _)| *u == s.uses)
                && let Some(i) = self.publishing.view(s.uses)
            {
                switched.push((s.uses, self.publishing.views[i].value.clone()));
            }
        }
        // Without subscribers, the sets of fields kept from before go on
        // (revisions follow the changes, as there is no one to ask).
        if !wanted.is_empty() {
            self.publishing.views.retain(|v| wanted.contains(&v.uses));
        }
        let mut views = std::mem::take(&mut self.publishing.views);
        let mut ops: Vec<Vec<Op>> = Vec::with_capacity(views.len());
        for view in &mut views {
            #[cfg(test)]
            let before = view.value.clone();
            let view_ops = self.changes(view);
            // Every engine test checks the patch against the full rebuild
            // and diff it replaces (the same ops, but for the long list).
            #[cfg(test)]
            {
                let full = self.data_with(view.uses);
                assert_eq!(view.value, full, "published data model");
                patch::assert_same(&before, &view_ops, &full);
            }
            ops.push(view_ops);
        }
        // The sets of fields first read now: built whole.
        for uses in &wanted {
            if !views.iter().any(|v| v.uses == *uses) {
                views.push(View::new(*uses, self.data_with(*uses)));
                ops.push(Vec::new());
            }
        }
        self.publishing.views = views;
        let header = self.header();
        // And the header against the `$` it comes with.
        #[cfg(test)]
        {
            let mut shown = header.clone();
            // What a notice is about is not in `$`.
            shown.notices.iter_mut().for_each(|n| n.about = None);
            assert_eq!(
                shown,
                header_of(&self.data(), &self.list.sessions),
                "session header"
            );
        }
        // Those naming a session: their `$` speaks of it. The changes, and
        // the header, for each such subscriber.
        let mut named: Vec<Option<(Vec<Op>, SessionHeader)>> = Vec::new();
        for i in 0..self.publishing.subscribers.len() {
            let s = &mut self.publishing.subscribers[i];
            let (client, mut view) = (s.client, s.view.take());
            let uses = self.client_uses(client);
            named.push(view.as_mut().map(|view| {
                let header = self.header_of(self.viewed_conn(view.session.as_ref()));
                if view.uses == uses {
                    return (self.changes(view), header);
                }
                // Its client reads other fields now.
                let value = self.data_for(uses, view.session.as_ref());
                let ops = patch::diff(&view.value, &value);
                let session = view.session.take();
                *view = View::new(uses, value);
                view.session = session;
                (ops, header)
            }));
            #[cfg(test)]
            if let Some(view) = &view {
                let full = self.data_for(uses, view.session.as_ref());
                assert_eq!(view.value, full, "published data model of a session");
            }
            self.publishing.subscribers[i].view = view;
        }
        let named_changed = named.iter().flatten().any(|(ops, _)| !ops.is_empty());
        if switched.is_empty()
            && ops.iter().all(Vec::is_empty)
            && header == self.publishing.header
            && !named_changed
        {
            // The actions taken since changed nothing.
            self.publishing.pending_actors.clear();
            return;
        }
        let p = &mut self.publishing;
        p.rev += 1;
        p.header = header.clone();
        p.actors = std::mem::take(&mut p.pending_actors);
        let (rev, actors) = (p.rev, p.actors.clone());
        let mut subscribers = std::mem::take(&mut p.subscribers);
        let mut named = named.into_iter();
        subscribers.retain_mut(|s| {
            if let Some((ops, header)) = named.next().flatten() {
                s.uses = self.client_uses(s.client);
                return s.send(Event::Patch {
                    rev,
                    ops,
                    header: header.clone(),
                    actors: actors.clone(),
                });
            }
            let uses = self.client_uses(s.client);
            let i = self
                .publishing
                .view(uses)
                .expect("a view of the fields in use");
            let ops = match switched.iter().find(|(u, _)| *u == s.uses) {
                Some((_, before)) if s.uses != uses => {
                    patch::diff(before, &self.publishing.views[i].value)
                }
                _ => ops[i].clone(),
            };
            s.uses = uses;
            s.send(Event::Patch {
                rev,
                ops,
                header: header.clone(),
                actors: actors.clone(),
            })
        });
        self.publishing.subscribers = subscribers;
        self.answer_waiting();
    }

    /// Subscribes `client`: a snapshot of the data model with the fields
    /// it reads, then the patches.
    /// With `session`, its `$` speaks of that session (shown or not,
    /// whichever is shown later), whose connection stays while it lasts
    /// (see [`Engine::data_for`]).
    pub(super) fn subscribe(
        &mut self,
        client: ClientId,
        tx: mpsc::UnboundedSender<Event>,
        session: Option<SessionRef>,
        backlog: Option<Backlog>,
    ) {
        self.publish();
        let uses = self.client_uses(client);
        // Registered first: what a client can do with a session it names
        // (`$.actions`) follows from its subscription.
        self.publishing.subscribers.push(Subscriber {
            client,
            uses,
            tx,
            backlog,
            session: session.clone(),
            view: None,
        });
        if let Some(s) = &session {
            self.hold_connection(s, true);
        }
        let data = match (&session, self.publishing.view(uses)) {
            (Some(s), _) => {
                let s = s.clone();
                self.data_for(uses, Some(&s))
            }
            (None, Some(i)) => self.publishing.views[i].value.clone(),
            (None, None) => {
                let data = self.data_with(uses);
                self.publishing.views.push(View::new(uses, data.clone()));
                data
            }
        };
        // Even with only such subscribers, a view of these fields is kept.
        if self.publishing.view(uses).is_none() {
            let data = self.data_with(uses);
            self.publishing.views.push(View::new(uses, data));
        }
        let view = session.as_ref().map(|s| View {
            session: Some(s.clone()),
            ..View::new(uses, data.clone())
        });
        let snapshot = Event::Snapshot {
            rev: self.publishing.rev,
            data,
            header: self.header_of(self.viewed_conn(session.as_ref())),
            actors: self.publishing.actors.clone(),
        };
        let s = self.publishing.subscribers.last_mut().expect("just added");
        s.view = view;
        if s.tx.unbounded_send(snapshot).is_err() {
            self.publishing.subscribers.pop();
            if let Some(s) = &session {
                self.hold_connection(s, false);
            }
        }
    }

    /// Sends the windows that fell behind, and took all that waited for
    /// them, the state now.
    pub(super) fn catch_up(&mut self) {
        self.publish();
        for s in &self.publishing.subscribers {
            if !s.backlog.as_ref().is_some_and(Backlog::caught_up) {
                continue;
            }
            let data = match &s.view {
                Some(view) => view.value.clone(),
                None => {
                    let i = self.publishing.view(s.uses).expect("a view of its fields");
                    self.publishing.views[i].value.clone()
                }
            };
            // A closed one goes at the next publish.
            let _ = s.tx.unbounded_send(Event::Snapshot {
                rev: self.publishing.rev,
                data,
                header: self.header_of(self.viewed_conn(s.session.as_ref())),
                actors: self.publishing.actors.clone(),
            });
        }
    }

    /// Answers a state request ([`super::Method::State`]) now, or once
    /// revision `min_rev` is published.
    pub(super) fn state(&mut self, uses: DataUses, min_rev: Option<u64>, reply: Reply) {
        match min_rev {
            Some(rev) if rev > self.publishing.rev => {
                self.publishing.waiting.push((rev, uses, reply));
            }
            _ => self.answer_state(uses, reply),
        }
    }

    fn answer_state(&self, uses: DataUses, reply: Reply) {
        reply.send(Ok(json!({
            "rev": self.publishing.rev,
            "value": self.data_with(uses),
        })));
    }

    /// Answers the state requests waiting for a revision published now.
    fn answer_waiting(&mut self) {
        let rev = self.publishing.rev;
        let (ready, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.publishing.waiting)
            .into_iter()
            .partition(|(r, _, _)| *r <= rev);
        self.publishing.waiting = waiting;
        for (_, uses, reply) in ready {
            self.answer_state(uses, reply);
        }
    }

    /// Publishes pending changes and answers with the revision showing them.
    /// An agent's action that changes what the human sees and succeeded
    /// says so first (see [`super::actor`]).
    pub(super) fn done(&mut self, mut reply: Reply, result: Result<Value, String>) {
        if let (Some(agent), Ok(value)) = (reply.agent.take(), &result) {
            let (name, action) = *agent;
            let text = self.agent_notice(&name, &action, value);
            let about = self.agent_facts(&name, &action, value);
            self.notify_about(crate::driver::NoticeLevel::Info, text, about);
        }
        self.mark();
        self.publish();
        let rev = self.publishing.rev;
        reply.send(result.map(|extra| {
            let mut v = json!({"rev": rev});
            if let Value::Object(m) = extra {
                v.as_object_mut().expect("object").extend(m);
            }
            v
        }));
    }

    /// The patch from `view`'s value to the data model now with its
    /// fields, applied to it: the same ops as [`patch::diff`] of its value
    /// and [`Self::data_with`], but built from what changed. The session list and
    /// filter are rebuilt only when the list, the filter, the hosts, the
    /// grouping, the collapsed sections, the names of hosts, the open session, the pending
    /// Stop or the fields in use changed; the log only when it changed; transcript items only
    /// when the reducer changed them (see [`crate::transcript::Item::rev`]).
    /// The other keys are small and are built and compared every time.
    fn changes(&self, view: &mut View) -> Vec<Op> {
        let uses = view.uses;
        let open = self.viewed_conn(view.session.as_ref());
        let cache = &mut view.cache;
        let Value::Object(top) = &mut view.value else {
            unreachable!("the data model is an object")
        };
        if cache.uses != Some(uses) {
            // Not built yet: every row is built again (and compared).
            let rows = top["current"]["items"].as_array().map_or(0, Vec::len);
            *cache = PublishCache {
                uses: Some(uses),
                rows: vec![None; rows],
                ..PublishCache::default()
            };
        }
        let list = ListInputs {
            rules: self.list.rules.clone(),
            list_rev: self.list.list_rev,
            filter: self.list.filter.clone(),
            hosts: self.list.host_options(),
            host_errors: self.list.host_errors.clone(),
            host_labels: self.list.host_labels.clone(),
            hidden_hosts: self.list.hidden_hosts.clone(),
            connected_hosts: self.list.connected_hosts.clone(),
        };
        let sidebar = SidebarInputs {
            list: list.clone(),
            collapsed: self.list.collapsed_hosts.clone(),
            group_by: self.list.group_by,
            sort_by: self.list.sort_by,
            collapsed_groups: self.list.collapsed_groups.clone(),
            groups: self.list.groups.clone(),
            selected: self.shown.clone(),
            stop_pending: self.pending_stop.as_ref().map(|p| p.session.clone()),
            attention: self.attention_rows(),
        };
        let log = (Self::log_revision(open), super::data::replaying(open));
        let children = (
            self.list.list_rev,
            open.map(|o| o.session.clone()),
            self.clock,
            self.list.host_labels.clone(),
        );
        let mut shown = None;
        let mut ops = Vec::new();
        // In the order of `data()`'s keys, as the full diff has them.
        for (key, old) in top.iter_mut() {
            match key.as_str() {
                "current" => {
                    self.current_changes(open, old, &mut cache.rows, uses, &mut ops);
                    continue;
                }
                "sessions" | "all_sessions" if cache.sidebar.as_ref() == Some(&sidebar) => continue,
                "all_sessions" if old.is_array() => {
                    self.all_sessions_changes(old, &mut cache.all, uses, &mut ops);
                    continue;
                }
                "filter" if cache.filter.as_ref() == Some(&list) => continue,
                "log" if cache.log == Some(log) => continue,
                "children" if cache.children.as_ref() == Some(&children) => continue,
                _ => {}
            }
            let new = self.key_value(key, open, &mut shown, uses);
            patch::diff_at(&format!("/{key}"), old, &new, &mut ops);
            *old = new;
        }
        cache.sidebar = Some(sidebar);
        cache.filter = Some(list);
        cache.log = Some(log);
        cache.children = Some(children);
        ops
    }

    /// The ops for `$.all_sessions` (every session of every host, so a long
    /// list): only the rows that changed are built.
    fn all_sessions_changes(
        &self,
        old: &mut Value,
        cache: &mut AllRows,
        uses: DataUses,
        ops: &mut Vec<Op>,
    ) {
        let list = &self.list;
        let rows = old.as_array_mut().expect("`all_sessions` is a list");
        // A session's group is one of these; of two with an id, the first.
        let by_rule = list.rules.iter().flat_map(|r| &r.groups).map(|g| &g.id);
        let groups: Vec<String> = list
            .groups
            .iter()
            .map(|g| &g.id)
            .chain(by_rule)
            .cloned()
            .collect();
        let common = Some((
            list.host_labels.clone(),
            list.this_host.clone(),
            groups.clone(),
        ));
        if cache.ids.len() != rows.len() || cache.common != common {
            cache.ids = vec![None; rows.len()];
            cache.common = common;
        }
        // Held until the ids are compared: an id has an address.
        let _gone = cache
            .order
            .update(&list.sessions, list.list_rev, list.group_by, list.sort_by);
        let attention = self.attention_rows();
        let marks = crate::sessions::RowMarks {
            selected: self.shown.as_ref(),
            stop_pending: self.pending_stop.as_ref().map(|p| &p.session),
            attention: &attention,
            this_host: list.this_host.as_deref(),
        };
        let shown: HashSet<*const SessionInfo> =
            list.passing().into_iter().map(std::ptr::from_ref).collect();
        let group_of = list.group_ids();
        let mut at: HashMap<&str, usize> = HashMap::new();
        for (i, id) in groups.iter().enumerate() {
            at.entry(id).or_insert(i);
        }
        let new = cache.order.rows();
        let ids: Vec<AllRowId> = new
            .iter()
            .map(|r| {
                let s = &r.session;
                let is = |r: &SessionRef| r.id == s.id && r.host == s.host;
                AllRowId {
                    row: std::sync::Arc::as_ptr(s) as usize,
                    shown: shown.contains(&std::sync::Arc::as_ptr(s)),
                    selected: marks.selected.is_some_and(is),
                    stop_pending: marks.stop_pending.is_some_and(is),
                    attention: attention.iter().any(is),
                    group: group_of(s).and_then(|id| at.get(id).copied()),
                }
            })
            .collect();
        #[cfg(test)]
        let built = &mut cache.built;
        let make = |i: usize| {
            #[cfg(test)]
            {
                *built += 1;
            }
            let (r, shown) = (&new[i], ids[i].shown);
            let labels = &list.host_labels;
            let row = crate::sessions::all_row(
                r.class,
                &r.session,
                shown,
                ids[i].group.map(|g| groups[g].as_str()),
                marks,
                labels,
                uses.session_raw,
            );
            serde_json::to_value(row).expect("the data model serializes")
        };
        ops.extend(patch::splice_runs(
            "/all_sessions",
            rows,
            &mut cache.ids,
            &ids,
            |id| id.row,
            make,
        ));
    }

    /// The ops for `$.current` (an object holding a spliced list, see
    /// [`patch`]): every key but `items` is built and compared; `items`
    /// builds only the rows whose ids differ from `ids`.
    fn current_changes(
        &self,
        open: Option<&OpenSession>,
        old: &mut Value,
        ids: &mut Vec<Option<RowId>>,
        uses: DataUses,
        ops: &mut Vec<Op>,
    ) {
        let (Value::Object(old), Value::Object(new)) = (old, self.current_meta(open)) else {
            unreachable!("`current` is an object")
        };
        let gone: Vec<String> = old
            .keys()
            .filter(|k| !new.contains_key(*k))
            .cloned()
            .collect();
        for (key, value) in new {
            let path = format!("/current/{key}");
            if key == "items" {
                let rows = old
                    .get_mut("items")
                    .and_then(Value::as_array_mut)
                    .expect("`current.items` is a list");
                let new_ids = super::data::row_ids(open, self.list.quiet_shown);
                ops.extend(patch::splice_rows(&path, rows, ids, &new_ids, |i| {
                    super::data::row_value(open, new_ids[i], i, uses)
                }));
                continue;
            }
            match old.get_mut(&key) {
                Some(o) => {
                    patch::diff_at(&path, o, &value, ops);
                    *o = value;
                }
                None => {
                    ops.push(Op::Set {
                        path,
                        value: value.clone(),
                    });
                    old.insert(key, value);
                }
            }
        }
        for key in gone {
            ops.push(Op::Remove {
                path: format!("/current/{key}"),
            });
            old.remove(&key);
        }
    }
}

/// The header `$` shows (what [`Engine::header`] must equal), with the
/// sessions of the list `rows` (which `$` shows only filtered).
#[cfg(test)]
fn header_of(
    data: &Value,
    rows: &[std::sync::Arc<crate::transport::SessionInfo>],
) -> super::SessionHeader {
    let s = &data["session"];
    let log_view = s["view_log"] == true;
    // A process has a log, anything else a transcript.
    let list = if s["is_process"] == true {
        (&data["log"]["lines"], &data["log"]["prepended"])
    } else {
        (&data["current"]["items"], &data["current"]["prepended"])
    };
    let first = &list.0[0];
    let session = (s["open"] == true).then(|| {
        SessionRef::new(
            s["host"].as_str().unwrap_or_default(),
            s["id"].as_str().unwrap_or_default(),
        )
    });
    let parent = session.as_ref().and_then(|open| {
        let row = rows
            .iter()
            .find(|r| r.host == open.host && r.id == open.id)?;
        super::list::parent_in(rows, open, row.parent.as_deref()?)
    });
    super::SessionHeader {
        session,
        parent,
        status: serde_json::from_value(s["status"].clone()).expect("a session status"),
        list_loaded: data["deck"]["list_loaded"] == true,
        title: s["title"].as_str().map(str::to_owned),
        log_view,
        prepended: list.1.as_i64().unwrap_or_default(),
        can_load_earlier: match first["kind"].as_str() {
            Some("earlier") => first["loading"] == false,
            Some("log_earlier") => first["loading"] == false && first["kept_all"] == false,
            _ => false,
        },
        notices: data["deck"]["notices"]
            .as_array()
            .expect("a notice list")
            .iter()
            .map(|n| super::EngineNotice {
                id: n["id"].as_u64().expect("a notice id"),
                level: serde_json::from_value(n["level"].clone()).expect("a notice level"),
                text: n["text"].as_str().unwrap_or_default().to_owned(),
                about: None,
            })
            .collect(),
        listed: std::sync::Arc::new(
            rows.iter()
                .map(|s| SessionRef::new(s.host.clone(), s.id.clone()))
                .collect(),
        ),
        app: {
            let app = &data["app"];
            super::AppHeader {
                sheet: app["sheets"]
                    .as_object()
                    .expect("`app.sheets` is an object")
                    .iter()
                    .find(|(_, v)| !v.is_null())
                    .map(|(k, _)| k.clone()),
                settings: serde_json::from_value(app["settings"].clone()).expect("settings"),
                update: serde_json::from_value(app["update"].clone()).expect("an update"),
                update_check: serde_json::from_value(app["update_check"].clone()).expect("a check"),
            }
        },
    }
}

/// Publishes changes, at most every [`PUBLISH_INTERVAL`].
async fn publisher(weak: Weak<RefCell<Engine>>, mut kick: mpsc::UnboundedReceiver<()>) {
    while kick.next().await.is_some() {
        while let Ok(()) = kick.try_recv() {}
        {
            let Some(e) = weak.upgrade() else { return };
            e.borrow_mut().publish();
        }
        Timer::after(PUBLISH_INTERVAL).await;
    }
}

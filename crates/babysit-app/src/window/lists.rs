//! Virtual list states: kept in line with the lists of `$` they show
//! (filled from snapshots, spliced by patches by item key, kept in place
//! when earlier output is prepended), the collapsibles in them, and
//! `on_reach_start`.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use babysit_app_core::engine::Op;
use babysit_app_core::ui::ActionProp;
use babysit_app_core::ui::action::{self as ui_action, Resolved};
use babysit_app_core::ui::path::{self, Scope};
use gpui_kit::*;
use serde_json::Value;

use super::WindowView;
use super::actions::Then;
use super::layout::collect;
use crate::interpret::ListSnapshot;

pub(super) struct ListEntry {
    pub(super) state: ListState,
    follow_tail: bool,
    /// The binding of its items (`$.current.items`).
    pub(super) items_path: String,
    pub(super) items: Rc<Vec<Value>>,
    /// How far its items moved down by loading earlier output (the
    /// `prepended` beside them in the data), when they were read last.
    prepended: Option<i64>,
    /// Its `on_reach_start` action went to the engine, which has not
    /// answered yet, or answered with a revision this view has not
    /// applied yet (see [`ListEntry::reach_answered`]).
    pub(super) reach_pending: bool,
    /// The revision the engine's answer to `on_reach_start` showed its
    /// result in, while the view has not applied it.
    reach_until: Option<u64>,
    /// Its items were not read from the data yet.
    fresh: bool,
}

/// The items `path` binds to in `data`.
fn items_at(path: &str, data: &Value) -> Vec<Value> {
    path::eval(path, Scope::new(data))
        .as_array()
        .cloned()
        .unwrap_or_default()
}

impl ListEntry {
    /// The state of an empty list whose items bind to `items_path`.
    pub(super) fn new(follow_tail: bool, items_path: String) -> Self {
        let alignment = if follow_tail {
            ListAlignment::Bottom
        } else {
            ListAlignment::Top
        };
        let state = ListState::new(0, alignment, px(400.));
        if follow_tail {
            state.set_follow_mode(FollowMode::Tail);
        }
        ListEntry {
            state,
            follow_tail,
            items_path,
            items: Rc::new(Vec::new()),
            prepended: None,
            reach_pending: false,
            reach_until: None,
            fresh: true,
        }
    }

    /// The engine answered `on_reach_start`, its result shown in revision
    /// `rev` (`None`: failed, nothing to wait for), and the view is at
    /// `applied`. The answer comes apart from the events, often before the
    /// patch with the earlier items: the action may run again only once
    /// the list shows them (and was moved to keep its place), or the first
    /// item, still drawn, runs it again at once, and again, until all the
    /// output is loaded.
    pub(super) fn reach_answered(&mut self, rev: Option<u64>, applied: u64) {
        match rev {
            Some(r) if r > applied => self.reach_until = Some(r),
            _ => self.reach_done(),
        }
    }

    /// The view applied revision `applied`: the answer waiting for it
    /// lets the action run again.
    fn reach_applied(&mut self, applied: u64) {
        if self.reach_until.is_some_and(|r| applied >= r) {
            self.reach_done();
        }
    }

    fn reach_done(&mut self) {
        self.reach_pending = false;
        self.reach_until = None;
    }

    /// A copy of the list as it is shown now, in its own state at the same
    /// scroll position (at its end while it follows its tail), for a page
    /// drawn while it slides away (see [`super::stack`]).
    fn frozen(&self) -> ListSnapshot {
        let alignment = if self.follow_tail {
            ListAlignment::Bottom
        } else {
            ListAlignment::Top
        };
        let state = ListState::new(self.items.len(), alignment, px(400.));
        if self.state.is_following_tail() {
            state.set_follow_mode(FollowMode::Tail);
        } else {
            state.scroll_to(self.state.logical_scroll_top());
        }
        (state, self.items.clone())
    }

    /// Shows `items` as a new list: every measurement and the scroll
    /// position go. A list that does not follow its tail starts at its
    /// first item (without an anchor a long list filled at startup opened
    /// scrolled to the end); one that does, at its end.
    /// Binds it to `path`, reading its items again when that is another.
    pub(super) fn set_items_path(&mut self, path: String) {
        if path != self.items_path {
            self.items_path = path;
            self.fresh = true;
        }
    }

    fn reset(&mut self, items: Vec<Value>) {
        self.state.reset(items.len());
        if !self.follow_tail {
            self.state.scroll_to(ListOffset {
                item_ix: 0,
                offset_in_item: px(0.),
            });
        }
        self.items = Rc::new(items);
        self.fresh = false;
    }

    /// Replaces all items (a resync from the data): as a splice of the
    /// whole list, so the items that keep their keys keep their
    /// measurements and the scroll position stays on them. A list with no
    /// item in common with the old one is shown anew.
    fn replace_all(&mut self, items: Vec<Value>) {
        let diff = key_diff(&self.items, &items);
        if self.items.is_empty() || diff.kept == 0 {
            return self.reset(items);
        }
        let old_len = self.items.len();
        self.apply(0, old_len, &items, &diff);
        self.items = Rc::new(items);
    }

    /// Applies an engine splice (`delete` items at `start` replaced by
    /// `insert`). Within the replaced range, items are matched by key:
    /// the list state is spliced only where items came or went, so
    /// gpui keeps the scroll position on the items around them (shifted as
    /// they moved) and their measurements, and an item that kept its key
    /// but changed is remeasured. An error (and nothing changed) when the
    /// range is not in the list.
    fn splice(&mut self, start: usize, delete: usize, insert: &[Value]) -> Result<(), String> {
        let old_len = self.items.len();
        if start.checked_add(delete).is_none_or(|end| end > old_len) {
            return Err(format!(
                "splice {start}..{start}+{delete} out of a list of {old_len}"
            ));
        }
        // Filling an empty list is a reset: splicing into an empty list
        // left long top-aligned lists scrolled into the middle.
        if old_len == 0 {
            self.reset(insert.to_vec());
            return Ok(());
        }
        let diff = key_diff(&self.items[start..start + delete], insert);
        self.apply(start, delete, insert, &diff);
        Rc::make_mut(&mut self.items).splice(start..start + delete, insert.iter().cloned());
        Ok(())
    }

    /// Tells the list state about `diff`, the change of the `delete` items
    /// at `start` to `insert`, before `items` changes.
    fn apply(&self, start: usize, delete: usize, insert: &[Value], diff: &KeyDiff) {
        // From the last run back, so the earlier runs' indices still hold.
        for run in diff.runs.iter().rev() {
            let at = start + run.old.start;
            self.state.splice(at..at + run.old.len(), run.insert);
        }
        for range in ranges(diff.changed.iter().map(|i| start + i)) {
            self.state.remeasure_items(range);
        }
        // The first item has no gap above it (see the `virtual_list` arm of
        // `render_node`): when another item becomes the first, the old and
        // the new first are measured again.
        let new_len = self.items.len() - delete + insert.len();
        let new_first = insert.first().or(self.items.get(start + delete));
        if start == 0
            && let (Some(old_first), Some(new_first)) = (self.items.first(), new_first)
            && !same_item(old_first, new_first)
        {
            self.state
                .remeasure_items(0..(insert.len() + 1).min(new_len));
        }
    }
}

impl WindowView {
    /// Copies of the lists as they are shown now (see
    /// [`ListEntry::frozen`]), by node id.
    pub(super) fn frozen_lists(&self) -> Rc<HashMap<String, ListSnapshot>> {
        Rc::new(
            self.lists
                .iter()
                .map(|(id, entry)| (id.clone(), entry.frozen()))
                .collect(),
        )
    }

    /// Fills every list from the data.
    pub(super) fn sync_all_lists(&mut self) {
        self.sync_lists(&[], true, false);
    }

    /// Reads the items of the lists that are new in the layout.
    pub(super) fn fill_new_lists(&mut self) {
        let data = self.data.clone();
        for entry in self.lists.values_mut().filter(|e| e.fresh) {
            entry.reset(items_at(&entry.items_path, &data));
        }
    }

    /// Updates the list states after `ops` (all of them from the data when
    /// `full`). The items of the header's list ([`babysit_app_core::engine::SessionHeader::items`])
    /// moved down by `added` (earlier output was loaded; negative when only
    /// its earlier row went). `new_session`: the header's session changed.
    pub(super) fn sync_lists(&mut self, ops: &[Op], full: bool, new_session: bool) {
        let data = self.data.clone();
        let eval = |items_path: &str| items_at(items_path, &data);
        // A file's menu names a path on the session it was opened in.
        if new_session && self.context_menu.as_ref().is_some_and(|m| m.of_session) {
            self.context_menu = None;
        }
        for entry in self.lists.values_mut() {
            let pointer = list_pointer(&entry.items_path);
            // A list of a session's output (its transcript, a log) counts
            // what is prepended.
            let prepended = pointer
                .as_deref()
                .and_then(|p| p.rsplit_once('/'))
                .and_then(|(of, _)| data.pointer(of)?.get("prepended")?.as_i64());
            let before = std::mem::replace(&mut entry.prepended, prepended);
            if entry.fresh {
                entry.reset(eval(&entry.items_path));
                continue;
            }
            // Another session's lists are other lists, shown anew: the
            // header's, and any that lost items with the switch (a process's
            // log). The sidebar keeps its rows (only which one is selected
            // changes), so it stays where it is.
            if new_session {
                let new = eval(&entry.items_path);
                if prepended.is_some() || !keeps_every_key(&entry.items, &new) {
                    entry.reset(new);
                    continue;
                }
            }
            let resync = full
                || pointer.as_deref().is_none_or(|p| {
                    ops.iter().any(|op| {
                        let path = op_path(op);
                        let covers = path == p
                            || p.starts_with(path) && p[path.len()..].starts_with('/')
                            || path.starts_with(p) && path[p.len()..].starts_with('/');
                        covers && !matches!(op, Op::Splice { path, .. } if path == p)
                    })
                });
            let added = match (before, prepended) {
                (Some(before), Some(now)) => now - before,
                _ => 0,
            };
            let top = (added != 0).then(|| entry.state.logical_scroll_top());
            if resync {
                entry.replace_all(eval(&entry.items_path));
            } else if let Some(p) = &pointer {
                for op in ops {
                    if let Op::Splice {
                        path,
                        start,
                        delete,
                        insert,
                    } = op
                        && path == p
                        && let Err(e) = entry.splice(*start, *delete, insert)
                    {
                        // The data took the batch (or the view subscribes
                        // again), so the list follows the data, not the ops.
                        eprintln!("babysit-app: {e}; the list {p} is filled again");
                        entry.replace_all(eval(&entry.items_path));
                        break;
                    }
                }
            }
            // Keep showing what was shown: the old items moved by `added`.
            // gpui's splice already moved a position on an item after the
            // prepended ones; one on an item above them (the `earlier` row,
            // which stays first) or on one that went is moved here.
            if let Some(top) = top {
                let clamp = |ix: i64| {
                    usize::try_from(ix.max(0))
                        .unwrap_or(0)
                        .min(entry.state.item_count())
                };
                let shown = if top.item_ix == 0 {
                    // On the `earlier` row: at the top of the item that was
                    // below it (old index 1), which moves up by at most the
                    // part of the row that was shown. Putting the last
                    // loaded item where the row was moved the item below
                    // down by that item's height (a screen for an image or
                    // a long reply).
                    ListOffset {
                        item_ix: clamp(1 + added),
                        offset_in_item: px(0.),
                    }
                } else {
                    ListOffset {
                        item_ix: clamp(i64::try_from(top.item_ix).unwrap_or(i64::MAX) + added),
                        offset_in_item: top.offset_in_item,
                    }
                };
                if entry.state.logical_scroll_top() != shown {
                    entry.state.scroll_to(shown);
                }
            }
            entry.reach_applied(self.rev);
        }
    }

    /// Scrolls `list` to its end (`scroll_to_end`); one that follows its
    /// tail does so again.
    pub(super) fn scroll_to_end(&mut self, list: &str, cx: &mut Context<Self>) {
        let Some(entry) = self.lists.get(list) else {
            return self.set_local_notice(format!("scroll_to_end: no list `{list}`"), cx);
        };
        if entry.follow_tail {
            entry.state.set_follow_mode(FollowMode::Tail);
        } else {
            entry.state.scroll_to_end();
        }
        cx.notify();
    }

    /// Measures item `ix` of `list` again at the next draw.
    pub(crate) fn remeasure_item(&self, list: &str, ix: usize) {
        if let Some(entry) = self.lists.get(list)
            && ix < entry.state.item_count()
        {
            entry.state.remeasure_items(ix..ix + 1);
        }
    }

    /// Opens or closes a collapsible (`key` is its element id) and remeasures
    /// its list item.
    pub fn set_expanded(
        &mut self,
        key: SharedString,
        open: bool,
        list_item: Option<(SharedString, usize)>,
        cx: &mut Context<Self>,
    ) {
        Rc::make_mut(&mut self.expanded).insert(key, open);
        if let Some((list, ix)) = list_item
            && let Some(entry) = self.lists.get(list.as_ref())
            && ix < entry.state.item_count()
        {
            entry.state.remeasure_items(ix..ix + 1);
        }
        cx.notify();
    }

    /// Has the engine keep collapsible `node` (one with `remember`) of the
    /// session shown open or closed, in the state file.
    pub fn remember_collapsible(&mut self, node: String, open: bool, cx: &mut Context<Self>) {
        let Some(session) = self.current_session() else {
            return;
        };
        let action = babysit_app_core::engine::Action::SetCollapsible {
            host: session.host,
            id: session.id,
            key: node,
            open,
        };
        self.send_action(action, Then::Nothing, cx);
    }

    /// The first item of virtual list `list` was drawn: runs its
    /// `on_reach_start` action, unless the engine has not answered the one
    /// before.
    pub fn reach_start(&mut self, list: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.lists.get(list).is_none_or(|e| e.reach_pending) {
            return;
        }
        let mut lists = Vec::new();
        collect(&self.layout, &mut Vec::new(), &mut Vec::new(), &mut lists);
        let Some(spec) = lists
            .iter()
            .find(|l| l.0 == list)
            .and_then(|l| l.3.as_ref())
            .and_then(ActionProp::spec)
        else {
            return;
        };
        // Not while the engine refuses it (`$.actions`).
        if spec.refusal(&self.data).is_some() {
            return;
        }
        let resolved = ui_action::resolve(
            spec,
            ui_action::Context {
                scope: Scope::new(&self.data),
                header: &self.header,
                textarea: None,
            },
        );
        match resolved {
            Ok(Resolved::Nothing) => {}
            // Said once, not at every frame that draws the item.
            // The same error shown already is not shown twice.
            Err(e) => self.set_local_notice(e, cx),
            Ok(Resolved::Local(local)) => self.run_local(local, window, cx),
            Ok(Resolved::Engine(action)) => {
                if let Some(entry) = self.lists.get_mut(list) {
                    entry.reach_pending = true;
                }
                self.send_action(action, Then::ReachedStart(list.to_owned()), cx);
            }
        }
    }
}

fn op_path(op: &Op) -> &str {
    match op {
        Op::Set { path, .. } | Op::Remove { path } | Op::Splice { path, .. } => path,
    }
}

/// The JSON pointer of a plain `$.a.b` binding; `None` for anything else.
fn list_pointer(items_path: &str) -> Option<String> {
    let rest = items_path.trim().strip_prefix("$.")?;
    let ok = rest.split('.').all(|s| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
    });
    ok.then(|| format!("/{}", rest.replace('.', "/")))
}

/// An item's key (`None` without one).
fn key(item: &Value) -> Option<&Value> {
    item.get("key")
}

/// Whether `a` and `b` are the same item, perhaps changed: they have the
/// same key, or, without keys, are equal.
fn same_item(a: &Value, b: &Value) -> bool {
    match (key(a), key(b)) {
        (Some(x), Some(y)) => x == y,
        (None, None) => a == b,
        _ => false,
    }
}

/// Whether every item of `old` is in `new` (by key; an item without a key
/// counts as gone).
fn keeps_every_key(old: &[Value], new: &[Value]) -> bool {
    let keys: HashSet<String> = new.iter().filter_map(key).map(Value::to_string).collect();
    old.iter()
        .all(|o| key(o).is_some_and(|k| keys.contains(&k.to_string())))
}

/// Old items replaced by new ones, in a [`KeyDiff`].
#[derive(Debug, PartialEq)]
struct Run {
    /// The old items replaced (indices into the old list).
    old: Range<usize>,
    /// How many new items replace them.
    insert: usize,
}

/// How a list changed, by item key.
#[derive(Debug, PartialEq)]
struct KeyDiff {
    /// Where items came or went, in old order.
    runs: Vec<Run>,
    /// The new indices of items that kept their key but changed.
    changed: Vec<usize>,
    /// How many items kept their key.
    kept: usize,
}

/// The change from `old` to `new` by item key ([`same_item`]): items are
/// matched in order; an old item whose key is not ahead in `new` went, a
/// new item whose key is not ahead in `old` came, and where items moved
/// (both are ahead in the other list), the shorter way to the next match
/// is taken: the items in between went, or came.
fn key_diff(old: &[Value], new: &[Value]) -> KeyDiff {
    let index = |items: &[Value]| -> HashMap<String, usize> {
        items
            .iter()
            .enumerate()
            .filter_map(|(i, v)| key(v).map(|k| (k.to_string(), i)))
            .collect()
    };
    let (old_at, new_at) = (index(old), index(new));
    // Where `item` is in `at` (the other list), at `from` or later.
    let ahead = |item: &Value, at: &HashMap<String, usize>, from: usize| {
        key(item)
            .and_then(|k| at.get(&k.to_string()).copied())
            .filter(|&i| i >= from)
    };
    let mut diff = KeyDiff {
        runs: Vec::new(),
        changed: Vec::new(),
        kept: 0,
    };
    let mut run: Option<Run> = None;
    let (mut i, mut j) = (0, 0);
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && same_item(&old[i], &new[j]) {
            diff.runs.extend(run.take());
            if old[i] != new[j] {
                diff.changed.push(j);
            }
            diff.kept += 1;
            i += 1;
            j += 1;
            continue;
        }
        let r = run.get_or_insert(Run {
            old: i..i,
            insert: 0,
        });
        let old_goes = match (i < old.len(), j < new.len()) {
            (true, false) => true,
            (false, _) => false,
            (true, true) => match (ahead(&old[i], &new_at, j), ahead(&new[j], &old_at, i)) {
                (None, _) => true,
                (Some(_), None) => false,
                (Some(in_new), Some(in_old)) => in_old - i < in_new - j,
            },
        };
        if old_goes {
            r.old.end += 1;
            i += 1;
        } else {
            r.insert += 1;
            j += 1;
        }
    }
    diff.runs.extend(run);
    diff
}

/// Sorted indices as ranges of consecutive ones.
fn ranges(indices: impl IntoIterator<Item = usize>) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    for i in indices {
        match out.last_mut() {
            Some(r) if r.end == i => r.end += 1,
            _ => out.push(i..i + 1),
        }
    }
    out
}

#[cfg(test)]
mod tests;

//! The data model `$` the engine builds, against a golden copy.
//!
//! The engine runs through the states of the data model test (see
//! `common::engine_states`): the recorded session list, a closed host
//! section, the list grouped by type with a closed type section, a read-only pi session with earlier output, loading it, a
//! failed action and a Stop waiting for its confirmation, and a process
//! with its Log and Screen views; once with every optional field, once
//! with none and once with only the image blocks of tool results. Every `$` must equal the one in
//! `fixtures/data-model-golden.json`, value for value and, where
//! `serde_json` keeps the order of keys (as it does when the workspace is
//! built with the app), key for key in the same order.
//!
//! The golden copy was captured from the engine as it built `$` with
//! `json!`, before `$` was built from typed structs. Two deliberate
//! changes were made to it since, by hand: `$.session.stop_pending` is
//! gone (the pending Stop is `$.deck.confirm_stop`), and `$.session`
//! without an open session has its keys in the same order as with one.
//! It was captured again for the collapsed tool previews, the status
//! line's `$.current.footer`, the named `$.deck.confirm_stop`, the
//! notice cleared by a Stop that waits for its confirmation (a state of
//! its own before it), tool kinds for pi's built-in tools only and the
//! `description` a tool call states (its summary, without a preview),
//! how old a disconnected transcript and list are
//! (`$.session.stale_text`, `$.deck.list_stale_text`), the outbox
//! (`$.session.can_send`, `$.session.outbox`), and for the Log view's
//! earlier output (`$.log.prepended`, lines keyed by where they start, no
//! `dropped` or `truncated`), for notices as toasts (`$.deck.notices`
//! instead of `$.deck.notice`, a refused command no longer a transcript
//! notice, `$.session.connection_note`), and for the ended sessions read
//! when needed (`$.deck.ended_loading`), and for every Stop asking first
//! (`$.deck.confirm_stop.read_only`), and a session row's `info`, and
//! for Claude sessions (`$.session.is_claude`, `$.filter.kind_claude`,
//! `claude` in the default filter's kinds, and the `claude` flag of the
//! rows of `$.sessions` and `$.children`), and for the app no longer
//! reading babysit namespaces (no `namespace` in the rows of `$.sessions`,
//! nor in `$.filter`; nothing else changed), and for the recorded list's
//! subagents getting the `parent` today's babysit records (by hand: only
//! their `raw` rows gained `"parent": "lead"`), and for
//! `$.deck.confirm_stop.owned_elsewhere` (by hand, after `read_only`), and
//! for the model settings (`$.current.model_settings`,
//! `$.session.can_set_model`, `$.session.can_set_thinking`; the pi
//! session's output gained the answers with the options at its end, so its
//! window starts later and the keys after it moved), for a host row's
//! `first` (after `local`), and for `$.filter.online_only`, and for the
//! host labels (`$.host_items`, and a host row's `name` and
//! `custom_label`; nothing else changed), and for
//! `$.filter.active_only`, and for a tool's `result_is_code` and
//! `result_file` (after `result_text`; nothing else changed), and for the
//! color tags' removal (no `tag` in `$.session` and the rows of
//! `$.sessions`; `$.filter` had no color; nothing else changed), and for
//! hidden hosts (`$.hidden_hosts`, and a host row's `hidden` and
//! `can_hide`; nothing else changed), and for the sessions' reported
//! activity (a row of `$.sessions` has `activity` and `busy` after
//! `running`: null and false, as the recorded list has no `activity`;
//! nothing else changed), and for tool icons (a tool item has
//! `tool_symbol` after `kind_other`; nothing else
//! changed), and for role icons (a message item has `role_symbol` after
//! `model_only`; nothing else changed), and for the sidebar grouped by
//! type (`$.group_by` and `$.group_by_kind` after `$.sessions`, `host`
//! and false, and a row of `$.sessions` has `host_label` after `host`;
//! the engine's states gained one grouped by type, with the processes'
//! section closed, after the closed host section; nothing else changed),
//! for the sidebar's order (`$.sort_by` and `$.sort_by_label` after
//! `$.group_by_kind`, `recent` and false; nothing else changed),
//! and for sessions under their parents' rows (a row of `$.sessions` has
//! `depth` after `kind`, 0, as the recorded list's parents are not in it;
//! nothing else changed), and for the agent-neutral `$.current` (pi's
//! `state`, `extension` and `queue` moved under `$.current.pi`, after
//! `model_settings`, and `$.current.claude` null after it; nothing else
//! changed), and for the session kinds as roles (`agent`, `subagent`,
//! `process` instead of `deck`, `pi_rpc`, `claude`, `process`: in
//! `session_kind`, `$.session.kind`, `$.deck.confirm_stop.kind` and the
//! filter's `kinds`; the flags of the rows of `$.sessions` and of
//! `$.filter` renamed the same way, `claude` ones gone; the default
//! filter's kinds `agent` and `subagent`; nothing else changed), and for
//! `$.session.is_claude` replaced by `$.session.can_dequeue` (nothing else
//! changed), and for the item kind `extension_ui` renamed `request`
//! (nothing else changed), and for the sidebar grouped by parent
//! (`$.group_by_host` before and `$.group_by_parent` after
//! `$.group_by_kind`; nothing else changed), and for the actions' guards
//! (`$.actions` after `$.deck`, and the failed action's notice, a
//! `send_rpc` refused by its guard, names no command: `read-only session:
//! command not sent`; nothing else changed), and for `$.actions` as the
//! one answer to whether an action can run (`$.session.can_send`,
//! `can_dequeue`, `can_abort`, `can_set_model`, `can_set_thinking` and
//! `$.app.nav` removed; the live commands refused while the session's row
//! says it ended, `set_model` and `set_thinking` while the agent offers no
//! choice, which changes their `$.actions` entries and the refusals that
//! name them; nothing else changed), and for every session's outbox
//! (`$.outbox` after `$.deck`: empty with every optional field, null
//! without it; nothing else changed), and for the fields only the built-in
//! UI's look needed, now worked out in `default.luau` (a tool's display
//! name, symbol, kind, status text, preview and `summary_is_code`, a
//! message's `role_symbol`, and `$.children_summary` removed; nothing else
//! changed).
//! To capture it again, after a deliberate change of `$`:
//! `BABYSIT_APP_UPDATE_GOLDEN=1 cargo test --workspace --test data_model_golden`.

mod common;

use std::path::PathBuf;

use babysit_app_core::ui::DataUses;
use serde_json::{Map, Value};

fn golden_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/data-model-golden.json")
}

/// `serde_json` keeps the order in which keys were inserted (its
/// `preserve_order` feature, which the app's dependencies turn on).
fn keeps_key_order() -> bool {
    let v = serde_json::json!({"b": 0, "a": 0});
    v.as_object()
        .and_then(|o| o.keys().next())
        .map(String::as_str)
        == Some("b")
}

/// The first place where `a` and `b` differ (with key order when `order`).
fn first_difference(a: &Value, b: &Value, at: &str, order: bool) -> Option<String> {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            let xk: Vec<&String> = x.keys().collect();
            let yk: Vec<&String> = y.keys().collect();
            let same_keys = if order {
                xk == yk
            } else {
                xk.len() == yk.len() && xk.iter().all(|k| y.contains_key(*k))
            };
            if !same_keys {
                return Some(format!("{at}: keys {xk:?}, golden {yk:?}"));
            }
            x.iter()
                .find_map(|(k, v)| first_difference(v, &y[k], &format!("{at}.{k}"), order))
        }
        (Value::Array(x), Value::Array(y)) => {
            if x.len() != y.len() {
                return Some(format!("{at}: {} items, golden {}", x.len(), y.len()));
            }
            x.iter()
                .zip(y)
                .enumerate()
                .find_map(|(i, (v, w))| first_difference(v, w, &format!("{at}[{i}]"), order))
        }
        _ if a == b => None,
        _ => Some(format!("{at}: {a}, golden {b}")),
    }
}

#[test]
fn the_data_model_equals_the_golden_copy() {
    let images = DataUses {
        result_images: true,
        ..DataUses::NONE
    };
    let states = Value::Object(Map::from_iter(
        [
            ("all", DataUses::ALL),
            ("none", DataUses::NONE),
            ("images", images),
        ]
        .map(|(name, uses)| {
            let states = common::engine_states_with(uses);
            (name.to_owned(), Value::Array(states))
        }),
    ));
    let path = golden_path();
    let order = keeps_key_order();
    if std::env::var_os("BABYSIT_APP_UPDATE_GOLDEN").is_some() {
        assert!(
            order,
            "capture the golden copy with the key order the app has: \
             cargo test --workspace --test data_model_golden"
        );
        let text = serde_json::to_string(&states).expect("json") + "\n";
        std::fs::write(&path, text).expect("writing the golden copy");
        return;
    }
    let text = std::fs::read_to_string(&path).expect("reading the golden copy");
    let golden: Value = serde_json::from_str(&text).expect("golden JSON");
    if let Some(diff) = first_difference(&states, &golden, "$states", order) {
        panic!("`$` differs from {}: {diff}", path.display());
    }
    if order {
        // Byte for byte, as published.
        assert!(
            serde_json::to_string(&states).expect("json") + "\n" == text,
            "`$` serializes differently from the golden copy"
        );
    }
}

//! List states kept in line with engine splices: the scroll position
//! stays on the items shown while items come and go around them.

// Not `super::*`: GPUI's `test` attribute would replace the standard one.
use gpui_kit::{ListOffset, px};
use serde_json::{Value, json};

use super::{KeyDiff, ListEntry, Run, key_diff, ranges};

fn item(k: u64) -> Value {
    json!({"key": k, "text": format!("t{k}")})
}

fn items(keys: impl IntoIterator<Item = u64>) -> Vec<Value> {
    keys.into_iter().map(item).collect()
}

/// A list of items `0..n`, scrolled to item `ix`, `offset` into it.
fn scrolled(follow_tail: bool, n: u64, ix: usize, offset: f32) -> ListEntry {
    let mut entry = ListEntry::new(follow_tail, "$.sessions".into());
    entry.splice(0, 0, &items(0..n)).unwrap();
    entry.state.scroll_to(at(ix, offset));
    entry
}

fn at(item_ix: usize, offset: f32) -> ListOffset {
    ListOffset {
        item_ix,
        offset_in_item: px(offset),
    }
}

fn keys(entry: &ListEntry) -> Vec<u64> {
    entry
        .items
        .iter()
        .map(|i| i["key"].as_u64().unwrap())
        .collect()
}

#[test]
fn a_row_inserted_or_deleted_above_keeps_the_rows_shown() {
    // The sidebar, scrolled down: a new session row at the start of its
    // host's group, then a row that went (Running Only).
    let mut entry = scrolled(false, 50, 20, 5.);
    entry.splice(3, 0, &[item(100)]).unwrap();
    assert_eq!(entry.state.logical_scroll_top(), at(21, 5.));
    assert_eq!(entry.state.item_count(), 51);
    entry.splice(5, 1, &[]).unwrap();
    assert_eq!(entry.state.logical_scroll_top(), at(20, 5.));
    // Below the rows shown: nothing moves, also when the list shrinks.
    entry.splice(40, 2, &[]).unwrap();
    assert_eq!(entry.state.logical_scroll_top(), at(20, 5.));
    assert_eq!(entry.state.item_count(), 48);
    assert_eq!(entry.items.len(), 48);
}

#[test]
fn an_engine_splice_over_shifted_rows_splices_only_what_changed() {
    // The engine splices from the first difference to the last: a row
    // inserted at 3 and one changed at 30 make one splice over everything
    // between, whose rows only moved.
    let mut entry = scrolled(false, 50, 20, 5.);
    let mut insert = vec![item(100)];
    insert.extend(items(3..30));
    insert.push(json!({"key": 30, "text": "changed"}));
    entry.splice(3, 28, &insert).unwrap();
    assert_eq!(entry.state.logical_scroll_top(), at(21, 5.));
    assert_eq!(keys(&entry)[..5], [0, 1, 2, 100, 3]);
    assert_eq!(entry.items[31]["text"], "changed");
}

#[test]
fn a_changed_item_keeps_the_position_inside_it() {
    // A streaming item replaced by its next revision (same key): gpui's
    // splice alone would put the position at the item's top.
    let mut entry = scrolled(true, 30, 29, 40.);
    entry
        .splice(29, 1, &[json!({"key": 29, "text": "longer"})])
        .unwrap();
    assert_eq!(entry.state.logical_scroll_top(), at(29, 40.));
    assert_eq!(entry.items[29]["text"], "longer");
}

#[test]
fn a_splice_out_of_range_changes_nothing() {
    let mut entry = scrolled(false, 5, 2, 0.);
    assert!(entry.splice(4, 2, &[item(9)]).is_err());
    assert!(entry.splice(usize::MAX, 1, &[]).is_err());
    assert_eq!(keys(&entry), [0, 1, 2, 3, 4]);
    assert_eq!(entry.state.item_count(), 5);
}

#[test]
fn filling_or_replacing_a_whole_list_starts_it_anew() {
    // Filled from empty: at the first item (a top-aligned list).
    let entry = scrolled(false, 0, 0, 0.);
    assert_eq!(entry.state.logical_scroll_top(), at(0, 0.));
    let mut entry = ListEntry::new(false, "$.sessions".into());
    entry.splice(0, 0, &items(0..40)).unwrap();
    assert_eq!(entry.state.logical_scroll_top(), at(0, 0.));
    // A resync with the same rows keeps the position; one with none of
    // them is another list.
    entry.state.scroll_to(at(10, 2.));
    entry.replace_all(items(0..40));
    assert_eq!(entry.state.logical_scroll_top(), at(10, 2.));
    let mut more = items(0..40);
    more.insert(0, item(77));
    entry.replace_all(more);
    assert_eq!(entry.state.logical_scroll_top(), at(11, 2.));
    entry.replace_all(items(100..140));
    assert_eq!(entry.state.logical_scroll_top(), at(0, 0.));
    assert_eq!(keys(&entry)[0], 100);
}

#[test]
fn key_diffs() {
    let diff = |old: &[u64], new: &[u64]| {
        key_diff(&items(old.iter().copied()), &items(new.iter().copied()))
    };
    let run = |old: std::ops::Range<usize>, insert| Run { old, insert };
    assert_eq!(
        diff(&[1, 2, 3], &[1, 2, 3]),
        KeyDiff {
            runs: vec![],
            changed: vec![],
            kept: 3
        }
    );
    assert_eq!(diff(&[1, 2, 3], &[1, 9, 2, 3]).runs, [run(1..1, 1)]);
    assert_eq!(diff(&[1, 2, 3], &[1, 3]).runs, [run(1..2, 0)]);
    assert_eq!(diff(&[1, 2, 3], &[7, 8]).runs, [run(0..3, 2)]);
    assert_eq!(diff(&[], &[7]).runs, [run(0..0, 1)]);
    // Two places at once.
    assert_eq!(
        diff(&[1, 2, 3, 4], &[0, 1, 2, 4, 5]).runs,
        [run(0..0, 1), run(2..3, 0), run(4..4, 1)]
    );
    // A move goes and comes again.
    assert_eq!(
        diff(&[1, 2, 3], &[3, 1, 2]).runs,
        [run(0..0, 1), run(2..3, 0)]
    );
    // Changed items are kept and named by their new index.
    let changed = key_diff(
        &items([1, 2, 3]),
        &[item(0), item(1), json!({"key": 2, "text": "x"}), item(3)],
    );
    assert_eq!(changed.changed, [2]);
    assert_eq!(changed.kept, 3);
    // Items without keys are the same only when equal.
    let plain = key_diff(&[json!("a"), json!("b")], &[json!("a"), json!("c")]);
    assert_eq!(plain.runs, [run(1..2, 1)]);
    assert_eq!(plain.kept, 1);
}

#[test]
fn consecutive_indices_make_ranges() {
    assert_eq!(ranges([1, 2, 3, 7, 9, 10]), [1..4, 7..8, 9..11]);
    assert!(ranges([]).is_empty());
}

/// The answer to `on_reach_start` lets it run again only once the view
/// applied the revision showing its result: an answer that comes before
/// the patch does not have the first item, still drawn, run it again.
#[test]
fn reach_start_waits_for_the_answers_revision() {
    let mut entry = ListEntry::new(true, "$.current.items".into());
    entry.reach_pending = true;
    entry.reach_answered(Some(5), 4);
    assert!(entry.reach_pending, "revision 5 is not shown yet");
    entry.reach_applied(4);
    assert!(entry.reach_pending);
    entry.reach_applied(5);
    assert!(!entry.reach_pending);
    // Shown already, or failed: at once.
    entry.reach_pending = true;
    entry.reach_answered(Some(5), 5);
    assert!(!entry.reach_pending);
    entry.reach_pending = true;
    entry.reach_answered(None, 0);
    assert!(!entry.reach_pending);
}

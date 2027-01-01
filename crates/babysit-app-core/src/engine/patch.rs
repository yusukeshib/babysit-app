//! Patches between two revisions of the data model.
//!
//! Every top-level key that changed is `set`, except the lists in
//! [`LIST_PATHS`]: they are `splice`d (the unchanged prefix and suffix are
//! left out), and the other keys of an object holding one are `set` one by
//! one, so a streaming transcript only sends its last item.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use serde_json::{Map, Value};

use super::protocol::Op;

/// Lists that are spliced rather than set.
pub const LIST_PATHS: [&str; 4] = [
    "/current/items",
    "/sessions",
    "/all_sessions",
    "/log/lines",
];

/// The ops that turn `old` into `new`.
pub fn diff(old: &Value, new: &Value) -> Vec<Op> {
    let mut ops = Vec::new();
    diff_at("", old, new, &mut ops);
    ops
}

/// The ops that turn `old` into `new` at `path` (see [`diff`]), appended to
/// `ops`.
pub fn diff_at(path: &str, old: &Value, new: &Value, ops: &mut Vec<Op>) {
    if LIST_PATHS.contains(&path)
        && let (Value::Array(a), Value::Array(b)) = (old, new)
    {
        ops.extend(splice(path, a, b));
        return;
    }
    let holds_list = path.is_empty()
        || LIST_PATHS.iter().any(|l| {
            l.len() > path.len() && l.starts_with(path) && l[path.len()..].starts_with('/')
        });
    if holds_list && let (Value::Object(a), Value::Object(b)) = (old, new) {
        diff_objects(path, a, b, ops);
        return;
    }
    if old != new {
        ops.push(Op::Set {
            path: path.to_owned(),
            value: new.clone(),
        });
    }
}

fn diff_objects(path: &str, old: &Map<String, Value>, new: &Map<String, Value>, ops: &mut Vec<Op>) {
    for (k, v) in new {
        let p = format!("{path}/{}", escape(k));
        match old.get(k) {
            Some(o) => diff_at(&p, o, v, ops),
            None => ops.push(Op::Set {
                path: p,
                value: v.clone(),
            }),
        }
    }
    for k in old.keys().filter(|k| !new.contains_key(*k)) {
        ops.push(Op::Remove {
            path: format!("{path}/{}", escape(k)),
        });
    }
}

/// The splice from `old` to `new`, without their common prefix and suffix;
/// `None` when they are equal.
pub fn splice(path: &str, old: &[Value], new: &[Value]) -> Option<Op> {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    if prefix == old.len() && prefix == new.len() {
        return None;
    }
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    Some(Op::Splice {
        path: path.to_owned(),
        start: prefix,
        delete: old.len() - prefix - suffix,
        insert: new[prefix..new.len() - suffix].to_vec(),
    })
}

/// What [`splice`] gives for the list `old` and a new list known by row ids,
/// without building the rows that did not change. Rows with equal ids are
/// equal (the caller's promise; `None` matches nothing), and `make(i)`
/// builds row `i` of the new list. Rows are built only where the ids
/// differ, and reused (moved) when they only moved. `old` and `old_ids`
/// become the new list.
pub fn splice_rows<I: Copy + Eq + Hash>(
    path: &str,
    old: &mut Vec<Value>,
    old_ids: &mut Vec<Option<I>>,
    new_ids: &[I],
    mut make: impl FnMut(usize) -> Value,
) -> Option<Op> {
    assert_eq!(old.len(), old_ids.len(), "one id per row");
    let (n_old, n_new) = (old.len(), new_ids.len());
    // New rows built while comparing, by index.
    let mut built: HashMap<usize, Value> = HashMap::new();
    // Where each old id is (made when first needed).
    let mut old_at: Option<HashMap<I, usize>> = None;
    // Old row `o` equals new row `n`. Rows equal by value take the new id.
    let mut same = |o: usize, n: usize, old: &[Value], old_ids: &mut [Option<I>]| {
        let id = new_ids[n];
        if old_ids[o] == Some(id) {
            return true;
        }
        let at = old_at.get_or_insert_with(|| {
            old_ids
                .iter()
                .enumerate()
                .filter_map(|(i, id)| id.map(|id| (id, i)))
                .collect()
        });
        // A row that moved is compared as it was; others are built.
        let equal = match at.get(&id) {
            Some(&p) => old[p] == old[o],
            None => *built.entry(n).or_insert_with(|| make(n)) == old[o],
        };
        if equal {
            old_ids[o] = Some(id);
        }
        equal
    };
    let min = n_old.min(n_new);
    let mut prefix = 0;
    while prefix < min && same(prefix, prefix, old, old_ids) {
        prefix += 1;
    }
    if prefix == n_old && prefix == n_new {
        return None;
    }
    let mut suffix = 0;
    while suffix < min - prefix && same(n_old - 1 - suffix, n_new - 1 - suffix, old, old_ids) {
        suffix += 1;
    }
    let (old_end, new_end) = (n_old - suffix, n_new - suffix);
    let mut moved: HashMap<I, usize> = (prefix..old_end)
        .filter_map(|o| old_ids[o].map(|id| (id, o)))
        .collect();
    let mut insert = Vec::with_capacity(new_end - prefix);
    for (n, id) in new_ids.iter().enumerate().take(new_end).skip(prefix) {
        let v = match built.remove(&n) {
            Some(v) => v,
            None => match moved.remove(id) {
                Some(o) => std::mem::take(&mut old[o]),
                None => make(n),
            },
        };
        insert.push(v);
    }
    old.splice(prefix..old_end, insert.iter().cloned());
    old_ids.splice(
        prefix..old_end,
        new_ids[prefix..new_end].iter().map(|i| Some(*i)),
    );
    Some(Op::Splice {
        path: path.to_owned(),
        start: prefix,
        delete: old_end - prefix,
        insert,
    })
}

/// A JSON pointer token.
fn escape(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

fn unescape(token: &str) -> String {
    token.replace("~1", "/").replace("~0", "~")
}

/// The parent of the value at `path` (objects are created on the way) and
/// the last token.
fn parent<'a>(data: &'a mut Value, path: &str) -> Result<(&'a mut Value, String), String> {
    let Some(rest) = path.strip_prefix('/') else {
        return Err(format!("bad path `{path}`"));
    };
    let mut tokens: Vec<String> = rest.split('/').map(unescape).collect();
    let last = tokens.pop().unwrap_or_default();
    let mut at = data;
    for t in tokens {
        if !at.is_object() {
            *at = Value::Object(Map::new());
        }
        at = at
            .as_object_mut()
            .expect("object")
            .entry(t)
            .or_insert(Value::Null);
    }
    if !at.is_object() {
        *at = Value::Object(Map::new());
    }
    Ok((at, last))
}

/// Applies one op to `data`.
pub fn apply(data: &mut Value, op: &Op) -> Result<(), String> {
    match op {
        Op::Set { path, value } if path.is_empty() => *data = value.clone(),
        Op::Set { path, value } => {
            let (p, key) = parent(data, path)?;
            p.as_object_mut()
                .expect("object")
                .insert(key, value.clone());
        }
        Op::Remove { path } => {
            let (p, key) = parent(data, path)?;
            p.as_object_mut().expect("object").remove(&key);
        }
        Op::Splice {
            path,
            start,
            delete,
            insert,
        } => {
            let list = data
                .pointer_mut(path)
                .and_then(Value::as_array_mut)
                .ok_or_else(|| format!("splice: no list at `{path}`"))?;
            splice_vec(list, *start, *delete, insert)?;
        }
    }
    Ok(())
}

/// Replaces `delete` items of `list` from `start` with `insert`.
pub fn splice_vec(
    list: &mut Vec<Value>,
    start: usize,
    delete: usize,
    insert: &[Value],
) -> Result<(), String> {
    let end = start
        .checked_add(delete)
        .filter(|e| *e <= list.len())
        .ok_or_else(|| format!("splice {start}+{delete} out of range ({})", list.len()))?;
    list.splice(start..end, insert.iter().cloned());
    Ok(())
}

/// As [`splice_rows`], for a long list whose changes lie apart: a splice
/// for each run of rows that changed, to apply in order, rather than one
/// over everything between the first and the last. `row` is what of an id
/// stays while its row only looks different (no two rows of a list share
/// it). Rows that changed places give one splice.
pub fn splice_runs<I: Copy + Eq + Hash>(
    path: &str,
    old: &mut Vec<Value>,
    old_ids: &mut Vec<Option<I>>,
    new_ids: &[I],
    row: impl Fn(&I) -> usize,
    mut make: impl FnMut(usize) -> Value,
) -> Vec<Op> {
    assert_eq!(old.len(), old_ids.len(), "one id per row");
    let before: HashSet<usize> = old_ids.iter().flatten().map(&row).collect();
    let after: HashSet<usize> = new_ids.iter().map(&row).collect();
    let mut ops = Vec::new();
    // Up to here the list is the new one.
    let mut at = 0;
    loop {
        while at < old.len() && at < new_ids.len() && old_ids[at] == Some(new_ids[at]) {
            at += 1;
        }
        if at == old.len() && at == new_ids.len() {
            return ops;
        }
        let (mut o, mut n) = (at, at);
        loop {
            let (was, is) = (old_ids.get(o), new_ids.get(n));
            let gone = was.is_some_and(|i| i.is_none_or(|i| !after.contains(&row(&i))));
            let came = is.is_some_and(|i| !before.contains(&row(i)));
            let looks = match (was, is) {
                (Some(Some(a)), Some(b)) => a != b && row(a) == row(b),
                _ => false,
            };
            if !(gone || came || looks) {
                break;
            }
            o += usize::from(gone || looks);
            n += usize::from(came || looks);
        }
        if (o, n) == (at, at) {
            ops.extend(splice_rows(path, old, old_ids, new_ids, make));
            return ops;
        }
        let mut insert: Vec<Value> = (at..n).map(&mut make).collect();
        // Rows read again can be as they were.
        let prefix = old[at..o]
            .iter()
            .zip(&insert)
            .take_while(|(a, b)| a == b)
            .count();
        let suffix = old[at + prefix..o]
            .iter()
            .rev()
            .zip(insert[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        insert.truncate(insert.len() - suffix);
        insert.drain(..prefix);
        old_ids.splice(at..o, new_ids[at..n].iter().map(|i| Some(*i)));
        let (start, delete) = (at + prefix, o - at - prefix - suffix);
        if delete > 0 || !insert.is_empty() {
            old.splice(start..start + delete, insert.iter().cloned());
            ops.push(Op::Splice {
                path: path.to_owned(),
                start,
                delete,
                insert,
            });
        }
        at = n;
    }
}

/// `ops` are what [`diff`] gives for `old` and `new`, but for those of
/// `$.all_sessions` ([`splice_runs`]), which turn the one into the other.
#[cfg(test)]
pub fn assert_same(old: &Value, ops: &[Op], new: &Value) {
    let of_all = |op: &&Op| matches!(op, Op::Splice { path, .. } if path == "/all_sessions");
    let but_all = |ops: &[Op]| -> Vec<Op> {
        let rest = ops.iter().filter(|op| !of_all(op));
        rest.cloned().collect()
    };
    let full = diff(old, new);
    assert_eq!(but_all(ops), but_all(&full), "patch");
    let mut all = serde_json::json!({"all_sessions": old["all_sessions"]});
    for op in ops.iter().filter(of_all) {
        apply(&mut all, op).unwrap();
    }
    if full.iter().any(|op| of_all(&op)) {
        assert_eq!(all["all_sessions"], new["all_sessions"], "patch");
    } else {
        assert!(!ops.iter().any(|op| of_all(&op)), "ops for no change");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn items(keys: &[u64]) -> Vec<Value> {
        keys.iter()
            .map(|k| json!({"key": k, "text": format!("t{k}")}))
            .collect()
    }

    fn path_of(op: &Op) -> &str {
        match op {
            Op::Set { path, .. } | Op::Remove { path } | Op::Splice { path, .. } => path,
        }
    }

    /// `diff` followed by `apply` gives `new`. The ops, by path (map order
    /// depends on serde_json's `preserve_order`).
    fn round_trip(old: &Value, new: &Value) -> Vec<Op> {
        let mut ops = diff(old, new);
        let mut v = old.clone();
        for op in &ops {
            apply(&mut v, op).unwrap();
        }
        assert_eq!(&v, new, "ops: {ops:#?}");
        ops.sort_by(|a, b| path_of(a).cmp(path_of(b)));
        ops
    }

    #[test]
    fn unchanged_data_has_no_ops() {
        let d = json!({"session": {"open": false}, "sessions": items(&[1, 2]),
            "current": {"items": items(&[1]), "streaming": false}});
        assert!(diff(&d, &d).is_empty());
    }

    #[test]
    fn top_level_keys_are_set() {
        let old = json!({"session": {"open": false, "id": ""}, "hosts": ["local"], "gone": 1});
        let new = json!({"session": {"open": true, "id": "s"}, "hosts": ["local"], "added": 2});
        let ops = round_trip(&old, &new);
        assert_eq!(
            ops,
            [
                Op::Set {
                    path: "/added".into(),
                    value: json!(2)
                },
                Op::Remove {
                    path: "/gone".into()
                },
                Op::Set {
                    path: "/session".into(),
                    value: json!({"open": true, "id": "s"})
                },
            ]
        );
    }

    #[test]
    fn lists_are_spliced_from_the_common_prefix() {
        // Appended.
        let old = json!({"sessions": items(&[1, 2])});
        let new = json!({"sessions": items(&[1, 2, 3, 4])});
        assert_eq!(
            round_trip(&old, &new),
            [Op::Splice {
                path: "/sessions".into(),
                start: 2,
                delete: 0,
                insert: items(&[3, 4])
            }]
        );
        // The last item changed (a streaming message).
        let mut changed = items(&[1, 2, 3]);
        changed[2]["text"] = json!("more");
        let ops = round_trip(
            &json!({"current": {"items": items(&[1, 2, 3]), "streaming": true}}),
            &json!({"current": {"items": changed.clone(), "streaming": true}}),
        );
        assert_eq!(
            ops,
            [Op::Splice {
                path: "/current/items".into(),
                start: 2,
                delete: 1,
                insert: vec![changed[2].clone()]
            }]
        );
        // A middle item changed: the common suffix is left out too.
        let mut mid = items(&[1, 2, 3]);
        mid[1]["text"] = json!("x");
        assert_eq!(
            round_trip(
                &json!({"sessions": items(&[1, 2, 3])}),
                &json!({"sessions": mid.clone()})
            ),
            [Op::Splice {
                path: "/sessions".into(),
                start: 1,
                delete: 1,
                insert: vec![mid[1].clone()]
            }]
        );
        // Shortened, emptied and filled.
        round_trip(
            &json!({"sessions": items(&[1, 2, 3])}),
            &json!({"sessions": items(&[1])}),
        );
        round_trip(
            &json!({"sessions": items(&[1, 2])}),
            &json!({"sessions": []}),
        );
        round_trip(
            &json!({"sessions": []}),
            &json!({"sessions": items(&[5, 6])}),
        );
        // Prepended (load earlier): everything after the common prefix.
        round_trip(
            &json!({"current": {"items": items(&[0, 1, 2])}}),
            &json!({"current": {"items": items(&[0, 7, 8, 1, 2])}}),
        );
    }

    #[test]
    fn other_keys_next_to_a_list_are_set_alone() {
        let old = json!({"current": {"items": items(&[1]), "streaming": false, "queue": {"n": 0}},
            "log": {"lines": [], "count": 0}});
        let new = json!({"current": {"items": items(&[1]), "streaming": true, "queue": {"n": 0}},
            "log": {"lines": [{"key": 0, "text": "a"}], "count": 1}});
        let ops = round_trip(&old, &new);
        assert_eq!(
            ops,
            [
                Op::Set {
                    path: "/current/streaming".into(),
                    value: json!(true)
                },
                Op::Set {
                    path: "/log/count".into(),
                    value: json!(1)
                },
                Op::Splice {
                    path: "/log/lines".into(),
                    start: 0,
                    delete: 0,
                    insert: vec![json!({"key": 0, "text": "a"})]
                },
            ]
        );
    }

    #[test]
    fn a_list_that_is_not_a_list_is_set() {
        let ops = round_trip(
            &json!({"sessions": null}),
            &json!({"sessions": items(&[1])}),
        );
        assert!(matches!(&ops[..], [Op::Set { path, .. }] if path == "/sessions"));
        round_trip(
            &json!({"current": null}),
            &json!({"current": {"items": []}}),
        );
        round_trip(&Value::Null, &json!({"a": {"b/c~": 1}}));
    }

    /// `splice_rows` gives the op of `splice` and the new list, building
    /// only rows whose ids changed.
    #[test]
    fn splice_rows_equals_splice() {
        // Rows by id: (key, revision); the value shows the key and a text
        // that differs per revision unless the revision is even (then two
        // revisions can have equal values).
        let value = |(k, r): (u64, u64)| json!({"key": k, "t": if r % 2 == 0 { 0 } else { r }});
        type Rows = Vec<(u64, u64)>;
        let cases: Vec<(Rows, Rows)> = vec![
            (vec![], vec![]),
            (vec![], vec![(1, 1), (2, 1)]),
            (vec![(1, 1), (2, 1)], vec![]),
            (vec![(1, 1), (2, 1)], vec![(1, 1), (2, 1)]),
            // The last row changed, or one was appended.
            (vec![(1, 1), (2, 1)], vec![(1, 1), (2, 3)]),
            (vec![(1, 1), (2, 1)], vec![(1, 1), (2, 1), (3, 1)]),
            // A new revision with an equal value: no op.
            (vec![(1, 1), (2, 2)], vec![(1, 1), (2, 4)]),
            // A middle row changed, or was removed.
            (vec![(1, 1), (2, 1), (3, 1)], vec![(1, 1), (2, 5), (3, 1)]),
            (vec![(1, 1), (2, 1), (3, 1)], vec![(1, 1), (3, 1)]),
            // Prepended (load earlier) and replaced.
            (vec![(5, 1), (6, 1)], vec![(1, 1), (2, 1), (5, 1), (6, 1)]),
            (vec![(5, 1), (6, 1)], vec![(7, 1), (5, 1), (6, 3)]),
            (vec![(1, 1), (2, 1)], vec![(3, 1), (4, 1)]),
        ];
        for (old_ids, new_ids) in cases {
            let old: Vec<Value> = old_ids.iter().map(|i| value(*i)).collect();
            let new: Vec<Value> = new_ids.iter().map(|i| value(*i)).collect();
            let expected = splice("/l", &old, &new);
            for known in [true, false] {
                let mut rows = old.clone();
                // Unknown ids (after a change of the fields) match nothing.
                let mut ids: Vec<Option<(u64, u64)>> =
                    old_ids.iter().map(|i| known.then_some(*i)).collect();
                let mut made = 0;
                let op = splice_rows("/l", &mut rows, &mut ids, &new_ids, |i| {
                    made += 1;
                    value(new_ids[i])
                });
                assert_eq!(op, expected, "{old_ids:?} -> {new_ids:?}");
                assert_eq!(rows, new);
                assert_eq!(ids, new_ids.iter().map(|i| Some(*i)).collect::<Vec<_>>());
                if known {
                    let changed = new_ids.iter().filter(|i| !old_ids.contains(i)).count();
                    assert_eq!(made, changed, "{old_ids:?} -> {new_ids:?}");
                }
            }
        }
    }

    #[test]
    fn bad_ops_are_errors() {
        let mut v = json!({"sessions": items(&[1])});
        let out_of_range = Op::Splice {
            path: "/sessions".into(),
            start: 1,
            delete: 1,
            insert: vec![],
        };
        assert!(apply(&mut v, &out_of_range).is_err());
        let no_list = Op::Splice {
            path: "/nope".into(),
            start: 0,
            delete: 0,
            insert: vec![],
        };
        assert!(apply(&mut v, &no_list).is_err());
        let bad_path = Op::Set {
            path: "nope".into(),
            value: json!(1),
        };
        assert!(apply(&mut v, &bad_path).is_err());
    }
}

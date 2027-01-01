//! The data model schema (`babysit-app ui schema`, `x-data-model`) against the
//! `$` the engine really builds.
//!
//! An engine on a fake transport lists the recorded sessions, opens a
//! read-only pi session whose output is the recorded pi sessions (plus a few
//! records of the kinds they lack), loads its earlier output, asks for a
//! Stop, fails an action, and opens a process with its Log and Screen
//! views. Every `$` along the way must fit the schema's shape: no key the
//! schema lacks, no value of another type, no item kind it does not know.
//! And every key and item kind of the schema must show up somewhere, except
//! `input`, the controls' values the window adds. `view`, which the window
//! adds too, is the window's states built from `ViewData` (the type the
//! window serializes), each of its keys set in one of them. So the schema
//! cannot drift from the engine or the window unnoticed.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use babysit_app_core::host_labels::HostLabels;
use babysit_app_core::transport::SessionRef;
use babysit_app_core::ui::data::{
    AppData, AppSettings, NewSessionData, NoticeKind, SectionSheetData, SettingsData, Shape,
    SheetsData, TextSizeData, UiAction, UiData, UiRequest, UpdateCheckData, UpdateCheckStage,
    UpdateData, UpdateStage, ViewData, ViewNotice, shape,
};
use babysit_app_core::ui::script::Problem;
use common::engine_states;
use serde_json::{Value, json};

/// The keys of `$` the window sets, not the engine, and that no state
/// here has.
const CLIENT_KEYS: [&str; 2] = ["$.input", "$.drag"];

/// `$.sessions` grouped by parent, with a session in a user section that
/// another nests under (a `section_parent` item).
fn section_parent_sessions() -> Value {
    use babysit_app_core::sessions::{
        GroupBy, HostStates, RowMarks, SectionRows, Sections, SessionKind, SortBy, UserSection,
        sidebar_items,
    };
    use babysit_app_core::transport::SessionInfo;
    let row = |id: &str, parent: Option<&str>| {
        SessionInfo::from_value(json!({
            "id": id, "host": "local", "state": "running", "parent": parent,
            "cmd": ["pi", "--mode", "rpc"], "started_at": "2026-12-10T10:00:00Z"
        }))
        .unwrap()
    };
    let (lead, worker) = (row("lead", None), row("worker", Some("lead")));
    let hosts = ["local".to_owned()];
    let labels = HostLabels::default();
    let (errors, connected) = (BTreeMap::new(), BTreeSet::new());
    let section = UserSection {
        id: "s1".into(),
        name: "Work".into(),
        collapsed: false,
        sessions: vec![SessionRef::new("local", "lead")],
    };
    let items = sidebar_items(
        &[&lead, &worker],
        &[SectionRows {
            section: &section,
            rows: vec![&lead],
        }],
        &hosts,
        Sections {
            group_by: GroupBy::Parent,
            sort_by: SortBy::Recent,
            collapsed_hosts: &[],
            collapsed_groups: &[],
            kinds: &SessionKind::ALL,
            rules: None,
        },
        HostStates {
            labels: &labels,
            errors: &errors,
            connected: &connected,
            hidden: &[],
        },
        RowMarks::default(),
        true,
    );
    let items = serde_json::to_value(items).unwrap();
    assert!(
        items
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["kind"] == "section_parent")
    );
    items
}

/// `$.view` in the window's states: nothing; toasts and a failed load;
/// the iOS app, narrow, on the list page.
fn view_states() -> Vec<ViewData> {
    let none = ViewData {
        toasts: Vec::new(),
        ui: UiData::new(Vec::new()),
        touch: false,
        compact: false,
        width: None,
        narrow: false,
        hide_list: false,
    };
    let problem = Problem {
        plugin: "names.luau".into(),
        what: Some("ToolRow".into()),
        message: "missing `id`".into(),
    };
    vec![
        none.clone(),
        ViewData {
            toasts: vec![
                ViewNotice::file_failed(NoticeKind::DownloadFailed, "a.png", "no space")
                    .toast("window-1"),
                UpdateCheckData::new(UpdateCheckStage::Downloading {
                    version: "0.1.99".into(),
                    received: 5,
                    total: 10,
                })
                .toast(),
            ],
            ui: UiData::new(vec![problem]),
            ..none.clone()
        },
        ViewData {
            touch: true,
            compact: true,
            narrow: true,
            ..none
        },
    ]
}

/// `$.app` in states the engine tests here do not reach: each sheet
/// open, an update ready, installing or failed, and Check for
/// Updates… checking, up to date or failed.
fn app_states() -> Vec<AppData> {
    let text_size = || TextSizeData {
        text: "13 pt".into(),
        smaller: true,
        larger: true,
        normal: true,
    };
    let none = AppData {
        sheets: SheetsData::default(),
        requests: Vec::new(),
        settings: AppSettings::default(),
        settings_info: SettingsData::new(text_size(), 100, &[], None, None),
        update: None,
        update_check: None,
    };
    let session = SessionRef::new("local", "s1");
    let mut states = vec![AppData {
        sheets: SheetsData {
            new_session: Some(NewSessionData::new(
                Some("ts://h"),
                &[HostLabels::default().item("ts://h")],
            )),
            section: Some(SectionSheetData::new(None, None, Some(&session))),
        },
        requests: [
            UiAction::begin_rename(session.clone(), Some("Title".into())),
            UiAction::begin_rename_host("ts://h".into(), Some("Work".into())),
            UiAction::CancelRename,
            UiAction::ShowSettings,
            UiAction::HideSettings,
        ]
        .into_iter()
        .zip(1..)
        .map(|(action, n)| UiRequest { n, action })
        .collect(),
        settings_info: SettingsData::new(
            text_size(),
            100,
            &["Lato".to_owned()],
            Some("Lato"),
            None,
        ),
        settings: AppSettings {
            ui_font: Some("Lato".into()),
            mono_font: Some("Menlo".into()),
            ..AppSettings::default()
        },
        ..none.clone()
    }];
    for stage in [
        UpdateStage::Ready,
        UpdateStage::Installing,
        UpdateStage::Failed("disk full".into()),
    ] {
        states.push(AppData {
            update: Some(UpdateData::new("0.1.99", stage, true)),
            ..none.clone()
        });
    }
    for stage in [
        UpdateCheckStage::Checking,
        UpdateCheckStage::Downloading {
            version: "0.1.99".into(),
            received: 1,
            total: 4,
        },
        UpdateCheckStage::Verifying("0.1.99".into()),
        UpdateCheckStage::UpToDate("0.1.55".into()),
        UpdateCheckStage::Failed("offline".into()),
    ] {
        states.push(AppData {
            update_check: Some(UpdateCheckData::new(stage)),
            ..none.clone()
        });
    }
    states
}

/// Where a value or a schema key is: `$.a.b`, `[]` for list items,
/// `<kind>` for an item kind.
type At = String;

#[derive(Default)]
struct Compare {
    errors: Vec<String>,
    /// Per object of the schema reached: its keys, and the keys seen.
    objects: BTreeMap<At, (BTreeSet<String>, BTreeSet<String>)>,
    /// Per list of kinds reached: its kinds, and the kinds seen.
    kinds: BTreeMap<At, (BTreeSet<String>, BTreeSet<String>)>,
}

fn json_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

impl Compare {
    fn value(&mut self, shape: &Shape, v: &Value, at: &str) {
        if v.is_null() {
            return; // optional values are null
        }
        // A list item of one of these kinds.
        let variants = shape.variants("*");
        let kinded = matches!(shape, Shape::Union(_) | Shape::Object { kind: Some(_), .. })
            && variants
                .iter()
                .all(|s| matches!(s, Shape::Object { kind: Some(_), .. }));
        if kinded {
            let kinds: BTreeSet<String> = variants
                .iter()
                .filter_map(|s| match s {
                    Shape::Object { kind: Some(k), .. } => Some(k.clone()),
                    _ => None,
                })
                .collect();
            let kind = v.get("kind").and_then(Value::as_str).unwrap_or_default();
            let entry = self.kinds.entry(at.to_owned()).or_default();
            entry.0.extend(kinds);
            entry.1.insert(kind.to_owned());
            match shape.variants(kind).first() {
                Some(Shape::Object { fields, .. }) if !kind.is_empty() => {
                    let variant = Shape::Object {
                        kind: None,
                        fields: fields.clone(),
                    };
                    self.value(&variant, v, &format!("{at}<{kind}>"));
                }
                _ => self.errors.push(format!(
                    "{at}: kind `{kind}` is in `$` but not in the schema"
                )),
            }
            return;
        }
        match shape {
            Shape::Any => {}
            Shape::Leaf(types) => {
                let ty = json_type(v);
                let fits = types.contains(ty) || (ty == "integer" && types.contains("number"));
                if !fits {
                    self.errors
                        .push(format!("{at} is {ty} in `$`; the schema says {types:?}"));
                }
            }
            Shape::Object { fields, .. } => {
                let Some(o) = v.as_object() else {
                    return self.errors.push(format!(
                        "{at} is {} in `$`; the schema says object",
                        json_type(v)
                    ));
                };
                let entry = self.objects.entry(at.to_owned()).or_default();
                entry.0.extend(fields.keys().cloned());
                entry.1.extend(o.keys().cloned());
                for (k, x) in o {
                    match fields.get(k) {
                        Some(s) => self.value(s, x, &format!("{at}.{k}")),
                        None => self
                            .errors
                            .push(format!("{at}.{k} is in `$` but not in the schema")),
                    }
                }
            }
            Shape::Map(inner) => match v.as_object() {
                Some(o) => o
                    .values()
                    .for_each(|x| self.value(inner, x, &format!("{at}.*"))),
                None => self.errors.push(format!("{at} is not an object in `$`")),
            },
            Shape::Array(inner) => match v.as_array() {
                Some(a) => a
                    .iter()
                    .for_each(|x| self.value(inner, x, &format!("{at}[]"))),
                None => self.errors.push(format!("{at} is not a list in `$`")),
            },
            Shape::Union(_) => self
                .errors
                .push(format!("{at}: a union without kinds in the schema")),
        }
    }

    /// Schema keys and kinds `$` never had.
    fn unseen(&mut self) {
        for (at, (schema, seen)) in &self.objects {
            for k in schema.difference(seen) {
                let key = format!("{at}.{k}");
                if !CLIENT_KEYS.contains(&key.as_str()) {
                    self.errors
                        .push(format!("{key} is in the schema but never in `$`"));
                }
            }
        }
        for (at, (schema, seen)) in &self.kinds {
            for k in schema.difference(seen) {
                self.errors.push(format!(
                    "{at}: kind `{k}` is in the schema but never in `$`"
                ));
            }
        }
    }
}

#[test]
fn the_schema_matches_the_data_model() {
    let mut c = Compare::default();
    let states = engine_states();
    for d in &states {
        c.value(shape(), d, "$");
    }
    // `$.view`, which the window adds to the engine's `$`.
    let mut d = states.last().unwrap().clone();
    for view in view_states() {
        d["view"] = serde_json::to_value(view).unwrap();
        c.value(shape(), &d, "$");
    }
    // `$.app` in states the engine here does not reach.
    for app in app_states() {
        d["app"] = serde_json::to_value(app).unwrap();
        c.value(shape(), &d, "$");
    }
    // `$.sessions` grouped by parent with a parent in a user section (the
    // recorded sessions' parent is not listed).
    d["sessions"] = section_parent_sessions();
    c.value(shape(), &d, "$");
    c.unseen();
    c.errors.sort();
    c.errors.dedup();
    assert!(
        c.errors.is_empty(),
        "the data model schema (ui/data.rs) and `$` differ:\n{}",
        c.errors.join("\n")
    );
    // Every list of kinds was reached, with each of its kinds.
    let kinds = |at: &str| c.kinds.get(at).map(|(_, seen)| seen.len());
    assert_eq!(kinds("$.current.items[]"), Some(9));
    assert_eq!(kinds("$.sessions[]"), Some(6));
    assert_eq!(kinds("$.log.lines[]"), Some(2));
}

/// The comparison itself: a key the schema lacks, a value of another type,
/// an unknown item kind and a schema key never produced are all found.
#[test]
fn the_comparison_finds_drift() {
    let mut good = engine_states().pop().unwrap();
    let mut c = Compare::default();
    good["session"]["can_stopp"] = json!(true);
    good["session"]["offset"] = json!("12");
    good["sessions"][0]["kind"] = json!("hologram");
    good["deck"].as_object_mut().unwrap().remove("busy");
    c.value(shape(), &good, "$");
    c.unseen();
    let has = |text: &str| {
        assert!(
            c.errors.iter().any(|e| e.contains(text)),
            "{text} not in {:#?}",
            c.errors
        )
    };
    has("$.session.can_stopp is in `$` but not in the schema");
    has("$.session.offset is string in `$`");
    has("$.sessions[]: kind `hologram` is in `$` but not in the schema");
    has("$.deck.busy is in the schema but never in `$`");
}

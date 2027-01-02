//! The Luau rows (`ui::script`) show what the recording says.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use babysit_app_core::agent::AgentId;
use babysit_app_core::framing::Framer;
use babysit_app_core::transcript::Transcript;
use babysit_app_core::transport::SessionRef;
use babysit_app_core::ui::data::Notice;
use babysit_app_core::ui::path::Scope;
use babysit_app_core::ui::script::{Acts, Plugin, RowChanges, SavedFiles, Script, read_plugins};
use babysit_app_core::ui::{
    self, ActionProp, ActionSpec, Bound, DataUses, MenuEntry, Node, NodeKind, Symbol, Tint,
};
use serde_json::{Value, json};

fn fixtures() -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut all: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .collect();
    all.sort();
    all
}

fn tools(file: &Path) -> Vec<Rc<Value>> {
    let mut all = items(file);
    all.retain(|v| v["kind"] == "tool");
    all
}

/// The items of a recorded session, as `$` shows them.
fn items(file: &Path) -> Vec<Rc<Value>> {
    let claude = file
        .file_name()
        .unwrap()
        .to_string_lossy()
        .contains("claude");
    let mut t = Transcript::for_agent(if claude { AgentId::Claude } else { AgentId::Pi });
    for f in Framer::new(0).push(&std::fs::read(file).unwrap()) {
        t.apply_line(&f.bytes);
    }
    t.items
        .iter()
        .map(|i| i.to_value_with(DataUses::ALL))
        .map(Rc::new)
        .collect()
}

/// The entries a menu shows.
fn menu(entries: &[MenuEntry], out: &mut Vec<String>) {
    for e in entries {
        if e.visible == Some(false) {
            continue;
        }
        let text = |s: &Option<String>| s.clone();
        out.push(format!(
            "entry {:?} {:?} {} checked={} acts={}",
            text(&e.label),
            text(&e.header),
            e.separator,
            e.checked == Some(true),
            e.action.is_some(),
        ));
    }
}

/// What each leaf shown says, and how.
fn leaves(n: &Node, scope: Scope<'_>, out: &mut Vec<String>) {
    if !n.shown() {
        return;
    }
    let text = |s: &Option<String>| s.as_ref().cloned().unwrap_or_default();
    match &n.kind {
        NodeKind::Text(p) => {
            // A record's key order depends on how serde_json was built.
            let record = p.text.starts_with("{\"");
            let shown = match record {
                true => "a record".to_owned(),
                false => p.text.clone(),
            };
            out.push(format!(
                "text {:?} {:?} trunc={} file={:?} lang={:?} {shown:?}",
                p.style,
                p.tint,
                p.truncate,
                text(&p.file),
                text(&p.language)
            ));
        }
        NodeKind::Icon(p) => out.push(format!("icon {} {:?}", text(&p.value), p.tint)),
        NodeKind::Spans(p) => out.push(format!("spans {:?}", p.value)),
        NodeKind::Markdown(p) => out.push(format!("markdown {} {:?}", p.breaks, p.text)),
        NodeKind::RawJson(p) => out.push(format!("raw_json {:?} {:?}", p.value, p.max_lines)),
        NodeKind::Button(p) => out.push(format!(
            "button {:?} {:?} {}",
            text(&p.label),
            p.variant,
            p.is_disabled(scope)
        )),
        NodeKind::Textarea(p) => out.push(format!(
            "textarea {:?} {:?} {:?} {}",
            p.placeholder,
            text(&p.value),
            p.max_rows,
            p.is_disabled(scope)
        )),
        NodeKind::Images(p) => out.push(format!("images {:?}", p.value)),
        NodeKind::Pressable(p) => {
            out.push(format!(
                "pressable {:?} selected={} dimmed={} level={:?} {:?} drag={:?} drop={:?}",
                p.style,
                p.selected,
                p.dimmed,
                p.level.unwrap_or(0),
                (p.gap, p.padding_x, p.indent),
                p.drag,
                p.drop.iter().map(|d| &d.accepts).collect::<Vec<_>>(),
            ));
            menu(p.context_menu.as_deref().unwrap_or_default(), out);
        }
        _ => {}
    }
    // A container takes room (its gaps) for each child shown, also one that
    // is empty.
    if !n.children.is_empty() || matches!(n.kind, NodeKind::Column(_) | NodeKind::Row(_)) {
        let shown = n.children.iter().filter(|c| c.shown()).count();
        // One child alone: a wrapper, which changes nothing.
        let bare = shown == 0 && matches!(n.kind, NodeKind::Pressable(_));
        if shown != 1 && !bare {
            out.push(format!("container {shown}"));
        }
    }
    for c in &n.children {
        leaves(c, scope, out);
    }
}

const ROWS: &[(&str, &str)] = &[
    ("tool", "ToolRow"),
    ("request", "DialogRow"),
    ("user", "UserRow"),
    ("assistant", "AssistantRow"),
    ("message", "MessageRow"),
    ("notice", "NoticeRow"),
    ("raw", "RawRow"),
    ("log_line", "LogRow"),
    ("text", "TextRow"),
    ("earlier", "EarlierRow"),
    ("log_earlier", "LogEarlierRow"),
    ("host", "HostRow"),
    ("group", "GroupRow"),
    ("space", "SpaceRow"),
    ("session", "SessionRow"),
];

/// Items no recorded session has.
fn made_items() -> Vec<Rc<Value>> {
    let mut all = vec![
        json!({"kind": "log_line", "text": "a {{ b }}"}),
        json!({"kind": "text", "text": "plain"}),
        json!({"kind": "earlier", "loading": true}),
        json!({"kind": "earlier", "loading": false}),
        json!({"kind": "assistant", "has_content": false}),
        json!({"kind": "assistant", "has_content": true, "thinking": "t", "text": "", "streaming": true}),
        json!({"kind": "assistant", "has_content": true, "thinking": "", "text": "x", "error": "e", "stop_reason": "s"}),
        json!({"kind": "raw", "label": "l", "preview": "p", "grouped": true, "count": 3, "records": [1]}),
        json!({"kind": "raw", "label": "l", "preview": "p", "grouped": false, "record": {}}),
    ];
    for on in ["loading", "more", "kept_all"] {
        all.push(json!({"kind": "log_earlier", on: true}));
    }
    for on in ["is_error", "is_warning", "is_info"] {
        all.push(json!({"kind": "notice", "text": "n", on: true}));
    }
    for on in ["is_select", "is_text", "is_confirm"] {
        for pending in [true, false] {
            all.push(
                json!({"kind": "request", on: true, "pending": pending, "title": "T",
                "message": "m", "prefill": "p", "input_placeholder": "i", "options_text": "a, b",
                "choices": [{"value": "{{ a }}"}, {"value": "b"}],
                "response": if pending { "" } else { "a" }}),
            );
        }
    }
    for quiet in [true, false] {
        all.push(json!({"kind": "message", "role": "r", "text": "m", "model_only": quiet}));
    }
    for on in ["connected", "connecting", "offline"] {
        for (i, collapsed) in [true, false].into_iter().enumerate() {
            all.push(json!({"kind": "host", "host": "ts://a", "label": "A {{ x }}", "name": "a",
                "custom_label": if collapsed { "A" } else { "" }, "count": 3, "collapsed": collapsed,
                "first": collapsed, "can_hide": collapsed, "hidden": !collapsed, "index": i, on: true}));
        }
    }
    all.push(json!({"kind": "group", "group": "agent", "label": "Agents", "count": 2, "collapsed": false}));
    for (count, collapsed) in [(0, false), (0, true), (2, false)] {
        for id in ["s1", "s2"] {
            let group = format!("folder:{id}");
            all.push(
                json!({"kind": "group", "group": group, "label": "One", "count": count,
                "collapsed": collapsed, "empty": count == 0}),
            );
        }
    }
    all.push(json!({"kind": "space"}));
    for (i, on) in ["agent", "subagent", "process"].into_iter().enumerate() {
        let session = json!({"kind": "session", "key": "local/s", "host": "local", "id": "s",
            "label": "Do {{ it }}", "depth": i, "selected": i == 0, "running": i != 1,
            "mixed_hosts": i == 1, "host_label": "This Mac", "busy": i == 0, "needs_attention": i == 1,
            "failed": i == 2, "can_stop": i != 1, "info": "i", "group": if i == 0 { json!("folder:s1") } else { json!(null) }, on: true});
        all.push(session);
    }
    all.into_iter().map(Rc::new).collect()
}

#[test]
fn the_rows_show_what_they_showed() {
    let sections = json!([{"id": "s1", "name": "One", "sessions": [{"host": "local", "id": "s"}]},
        {"id": "s2", "name": "Two", "sessions": []}]);
    let script = Script::load_saved(
        &[],
        None,
        SavedFiles {
            earlier: json!({"state": {"sections": sections}}),
            read_only: true,
            ..SavedFiles::default()
        },
    );
    let mut got = String::new();
    let mut all = made_items();
    all.extend(fixtures().iter().flat_map(|f| items(f)));
    for (i, item) in all.iter().enumerate() {
        let kind = item["kind"].as_str().unwrap();
        let Some((_, component)) = ROWS.iter().find(|(k, _)| *k == kind) else {
            continue;
        };
        for (narrow, touch) in [(false, false), (true, true)] {
            let data = Rc::new(json!({
                "view": {"narrow": narrow, "touch": touch},
                "session": {"writable": !narrow, "read_only": narrow && touch},
                "actions": {"answer_dialog": {"enabled": i % 2 == 0}},
            }));
            let drawn = script.draw(component, &i.to_string(), item, &data).unwrap();
            let mut out = Vec::new();
            leaves(&drawn, Scope::new(&data).with_item(item), &mut out);
            got += &format!("# {i} {kind} narrow={narrow}\n{}\n", out.join("\n"));
        }
    }
    assert_eq!(script.problems(), []);
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rows.txt");
    if std::env::var_os("BABYSIT_APP_UPDATE_GOLDEN").is_some() {
        std::fs::write(&file, &got).unwrap();
    }
    let want = std::fs::read_to_string(&file).unwrap();
    for (n, (want, got)) in want.lines().zip(got.lines()).enumerate() {
        assert_eq!(want, got, "line {} of {}", n + 1, file.display());
    }
    assert_eq!(want.len(), got.len());
}

fn item() -> Rc<Value> {
    let file = fixtures()
        .into_iter()
        .find(|p| p.ends_with("pi-session-tools.jsonl"))
        .unwrap();
    tools(&file).remove(0)
}

fn with(item: &Value, set: &[(&str, Value)]) -> Rc<Value> {
    let mut v = item.clone();
    for (k, s) in set {
        v[*k] = s.clone();
    }
    Rc::new(v)
}

fn shown(script: &Script, key: &str, item: &Rc<Value>) -> Option<String> {
    let data = Rc::new(json!({"view": {"narrow": false, "touch": false}}));
    let d = script.draw("ToolRow", key, item, &data)?;
    let mut out = Vec::new();
    leaves(&d, Scope::new(&Value::Null).with_item(item), &mut out);
    Some(out.join("\n"))
}

fn load(plugins: &[(&str, &str)]) -> Script {
    let all: Vec<Plugin> = plugins
        .iter()
        .map(|(name, text)| Plugin::new(name, &format!("local ui = require('babysit/ui') {text}")))
        .collect();
    Script::load(&all, None)
}

fn tool(name: &str) -> Rc<Value> {
    with(&item(), &[("tool_name", json!(name))])
}

const SHORT: &str = r#"
    ui.replace("ToolName", function(item, ctx, original)
        return (original():gsub("^babysit_", ""))
    end)"#;

#[test]
fn plugins_replace_wrap_and_describe_parts() {
    let script = load(&[
        ("a.luau", SHORT),
        (
            "b.luau",
            r#"ui.replace("ToolName", function(_, _, original) return "[" .. original() .. "]" end)
               ui.tool("bash", { name = "sh", summary = function(i) return "S " .. i.tool_name end })"#,
        ),
    ]);
    assert_eq!(script.problems(), []);
    let s = shown(&script, "a", &tool("babysit_run")).unwrap();
    assert!(s.contains("\"[run]\""), "{s}");
    let s = shown(&script, "b", &tool("bash")).unwrap();
    assert!(s.contains("\"[sh]\"") && s.contains("\"S bash\""), "{s}");
    assert_eq!(script.running(), ["a.luau", "b.luau"]);
}

#[test]
fn a_plugin_that_does_not_load_leaves_the_others() {
    let bad = ("bad.luau", "= 1");
    let script = load(&[bad, ("good.luau", SHORT)]);
    let problems = script.problems();
    assert_eq!(problems.len(), 1);
    assert!(problems[0].to_string().contains("bad.luau"), "{problems:?}");
    assert_eq!(script.running(), ["good.luau"]);
    assert!(
        shown(&script, "a", &tool("babysit_run"))
            .unwrap()
            .contains("\"run\"")
    );

    // Its version from before keeps running.
    let edited = Script::load(&[Plugin::new("good.luau", "= 1")], Some(&script));
    assert_eq!(edited.problems().len(), 1);
    assert!(
        shown(&edited, "a", &tool("babysit_run"))
            .unwrap()
            .contains("\"run\"")
    );
}

#[test]
fn a_folder_of_plugins_is_read_in_order_with_its_modules() {
    let dir = std::env::temp_dir().join(format!("babysit-app-plugins-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("mine/sub")).unwrap();
    std::fs::create_dir_all(dir.join("not-a-plugin")).unwrap();
    let write = |p: &str, t: &str| std::fs::write(dir.join(p), t).unwrap();
    write("b.luau", "");
    write(".hidden.luau", "= 1");
    write("notes.txt", "= 1");
    write(
        "mine/init.luau",
        "local ui = require('babysit/ui')\nlocal h = require('./sub/helper')\n\
         ui.replace('ToolName', function(i) return h.name(i) end)",
    );
    write(
        "mine/sub/helper.luau",
        "local deco = require('../deco')\nreturn { name = function(i) return deco .. i.tool_name end }",
    );
    write("mine/deco.luau", "return '* '");
    let plugins = read_plugins(&dir);
    let names: Vec<_> = plugins.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["b.luau", "mine"]);
    let script = Script::load(&plugins, None);
    assert_eq!(script.problems(), []);
    assert!(shown(&script, "a", &tool("x")).unwrap().contains("\"* x\""));

    write("mine/deco.luau", "return require('./init')");
    write("mine/sub/helper.luau", "require('../../b')");
    let script = Script::load(&read_plugins(&dir.join("mine")), None);
    assert!(
        script.problems()[0].message.contains("no module"),
        "{:?}",
        script.problems()
    );
    write("mine/sub/helper.luau", "require('../deco')");
    let script = Script::load(&read_plugins(&dir), None);
    assert!(
        script.problems()[0].message.contains("requires itself"),
        "{:?}",
        script.problems()
    );
    assert!(read_plugins(&dir.join("none")).is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_row_is_computed_again_only_when_what_it_read_changes() {
    let script = Script::builtin();
    let a = item();
    shown(&script, "a", &a).unwrap();
    // `result_preview` is not read by the row.
    shown(
        &script,
        "a",
        &with(&a, &[("result_preview", json!("other"))]),
    )
    .unwrap();
    assert_eq!((script.stats().runs, script.stats().hits), (1, 1));
    let b = with(
        &a,
        &[("duration_ms", json!(26_000)), ("status", json!("error"))],
    );
    let s = shown(&script, "a", &b).unwrap();
    assert!(s.contains("error · 26.0 s"), "{s}");
    assert_eq!(script.stats().runs, 2);
}

#[test]
fn braces_in_the_data_stay_text() {
    let script = Script::builtin();
    let s = shown(
        &script,
        "a",
        &with(&item(), &[("description", json!("say {{ item.key }}"))]),
    )
    .unwrap();
    assert!(s.contains("say {{ item.key }}"), "{s}");
}

#[test]
fn a_failing_component_gives_way_to_the_one_before() {
    let want = shown(&load(&[("a.luau", SHORT)]), "a", &tool("babysit_run"));
    for (body, why) in [
        ("return 1", "must return a node"),
        ("return text { text = {} }", ""),
        ("error('boom')", "boom"),
        ("while true do end", "too long"),
        (
            "while true do pcall(function() while true do end end) end",
            "too long",
        ),
        (
            "local t = {} while true do t[#t + 1] = string.rep('x', 1e6) .. #t end",
            "",
        ),
        ("item.status = 'x'", ""),
    ] {
        let bad = format!("ui.replace('ToolRow', function(item) {body} end)");
        let script = load(&[("a.luau", SHORT), ("bad.luau", &bad)]);
        let start = Instant::now();
        // One that keeps catching the timeout is cut off, and nothing but
        // the built-in form is left.
        let builtin = shown(&Script::builtin(), "a", &tool("babysit_run"));
        let want = if body.contains("pcall") {
            &builtin
        } else {
            &want
        };
        assert_eq!(&shown(&script, "a", &tool("babysit_run")), want, "{body}");
        let problems = script.problems();
        println!("{body}: {problems:?} {:?}", start.elapsed());
        assert!(
            problems.len() == 1 && problems[0].plugin == "bad.luau",
            "{body}: {problems:?}"
        );
        assert!(problems[0].message.contains(why), "{body}: {problems:?}");
        assert!(start.elapsed() < Duration::from_millis(500), "{body}");
    }
}

/// A component that gives a menu: entries with handlers, nothing, or a
/// mistake, which gives way to the menu before.
#[test]
fn plugins_replace_menus() {
    let data = Rc::new(json!({"view": {"touch": true}}));
    let labels = |s: &Script, name: &str, about: Value| -> Vec<String> {
        let entries = s.menu(name, &about, &data);
        entries.iter().filter_map(|e| e.label.clone()).collect()
    };
    let file = || json!({"file": "a.txt"});
    let built_in = load(&[]);
    assert_eq!(labels(&built_in, "DownloadMenu", file()), ["Download"]);
    assert_eq!(
        labels(&built_in, "AttachMenu", json!({"input": "input"})),
        ["Photo Library", "Files"]
    );
    let picture = ui::Picture::new("image/png", None, std::sync::Arc::new(()));
    let entries = built_in.menu("DownloadMenu", &picture, &data);
    assert_eq!(built_in.problems(), []);
    assert_eq!(
        serde_json::to_value(&entries[0].action).unwrap(),
        json!({"name": "download", "image": picture})
    );
    let s = plugin(
        r#"ui.replace("DownloadMenu", function(p, ctx, original)
            local all = original()
            table.insert(all, { label = "Path", on_press = function(app)
                app.copy_text { text = p.file }
            end })
            return all
        end)
        ui.replace("AttachMenu", function() return {} end)"#,
    );
    assert!(labels(&s, "AttachMenu", json!({"input": "input"})).is_empty());
    let entries = s.menu("DownloadMenu", &file(), &data);
    // Another thing's menu since does not change what it is about.
    s.menu("DownloadMenu", &json!({"file": "b.txt"}), &data);
    let Some(ActionProp::Handler(id)) = entries[1].action else {
        panic!("a handler");
    };
    let acts = s.press(id, &data, Value::Null, &Value::Null);
    assert_eq!(
        serde_json::to_value(&acts.actions).unwrap(),
        json!([{"name": "copy_text", "text": "a.txt"}])
    );
    for (wrong, said) in [
        (r#"text { id = "t", text = "" }"#, "a list of menu entries"),
        (r#"{ { label = "x", action = "downlod" } }"#, "`download`?"),
    ] {
        let s = load(&[(
            "t.luau",
            &format!(
                r#"local ui = require("babysit/ui")
                ui.replace("DownloadMenu", function() return {wrong} end)"#
            ),
        )]);
        assert_eq!(labels(&s, "DownloadMenu", file()), ["Download"]);
        let problems = s.problems();
        assert!(problems[0].message.contains(said), "{problems:?}");
    }
}

#[test]
fn a_bad_part_does_not_take_the_row_down() {
    // The row is the built-in one; what makes it invalid is a plugin's.
    let script = load(&[(
        "bad.luau",
        "ui.replace('ToolHeader', function() return 1 end)",
    )]);
    assert_eq!(
        shown(&script, "a", &tool("bash")),
        shown(&Script::builtin(), "a", &tool("bash"))
    );
    assert_eq!(script.problems().len(), 1);
}

#[test]
fn a_plugin_that_is_always_slow_is_taken_out() {
    let script = load(&[
        ("a.luau", SHORT),
        (
            "slow.luau",
            "ui.replace('ToolName', function() while true do end end)",
        ),
    ]);
    for i in 0..5 {
        let s = shown(&script, &i.to_string(), &tool("babysit_run")).unwrap();
        assert!(s.contains("\"run\""), "{s}");
    }
    assert_eq!(script.running(), ["a.luau"]);
    assert_eq!(script.stats().failures, 3);
    assert!(
        script
            .problems()
            .iter()
            .any(|p| p.message.contains("off until"))
    );
}

fn texts(d: &Node) -> String {
    let mut out = Vec::new();
    leaves(d, Scope::new(&Value::Null), &mut out);
    out.join("\n")
}

const COUNTER: &str = r#"
    ui.define("Child", function(props, ctx)
        local open, set_open = ctx.state("open", false)
        return button {
            id = "b",
            label = "x",
            disabled = open,
            on_press = function(app)
                set_open(not open)
                app.send_prompt { input = "{{ hi }} " .. props.item.name }
            end,
        }
    end)
    ui.define("Parent", function(item)
        return column { id = "c", children = {
            text { id = "t", text = item.title },
            component("Child", { item = item, n = 1 }, "one"),
        } }
    end)"#;

#[test]
fn components_run_apart_and_keep_state() {
    let script = load(&[("a.luau", COUNTER)]);
    assert_eq!(script.problems(), []);
    let data = Rc::new(json!({}));
    let draw = |item: Value| script.draw("Parent", "p", &Rc::new(item), &data).unwrap();
    fn handler(n: &Node) -> u64 {
        match &n.kind {
            NodeKind::Button(b) => match b.action {
                ActionProp::Handler(id) => id,
                _ => panic!(),
            },
            _ => handler(n.children.last().unwrap()),
        }
    }
    let c = draw(json!({"title": "a", "name": "n"}));
    assert_eq!(script.stats().runs, 2);
    // The parent alone reads the title; its props for the child are the same.
    let d = draw(json!({"title": "b", "name": "n"}));
    assert!(texts(&d).contains("\"b\""));
    assert_eq!(script.stats().runs, 3);

    // The handler reads what is current, asks for actions, and its state
    // runs only the child again.
    draw(json!({"title": "b", "name": "new"}));
    let acts = script.press(handler(&c), &data, Value::Null, &Value::Null);
    assert_eq!(acts.actions.len(), 1);
    let Some(ActionSpec::SendPrompt { input: text, .. }) = acts.actions[0].spec() else {
        panic!("{acts:?}");
    };
    let said = format!("{text:?}");
    assert!(said.contains("{{ hi }} new"), "{said}");
    // Unchanged, the tree is the same one.
    let same = json!({"title": "b", "name": "new"});
    assert!(Rc::ptr_eq(&draw(same.clone()), &draw(same)));
    let c2 = draw(json!({"title": "b", "name": "new"}));
    assert_eq!(script.stats().runs, 4);
    assert_ne!(handler(&c), handler(&c2));
    assert!(
        script
            .press(handler(&c), &data, Value::Null, &Value::Null)
            .actions
            .is_empty()
    );
}

#[test]
fn what_a_handler_does_wrong_is_reported() {
    for (body, why) in [
        ("app.fly()", "unknown action"),
        ("app.send_prompt { input = 'x' } error('boom')", "boom"),
        ("while true do end", "too long"),
    ] {
        let script = load(&[(
            "a.luau",
            &format!(
                "ui.define('B', function() return button {{ id = 'b', label = 'x', on_press = function(app) {body} end }} end)"
            ),
        )]);
        let null = Rc::new(Value::Null);
        script.draw("B", "k", &null, &null).unwrap();
        assert!(
            script
                .press(0, &null, Value::Null, &Value::Null)
                .actions
                .is_empty(),
            "{body}"
        );
        let p = &script.problems()[0];
        assert!(p.message.contains(why) && p.plugin == "a.luau", "{p:?}");
    }
    // State cannot change while drawing.
    let script = load(&[(
        "a.luau",
        "ui.replace('ToolRow', function(_, ctx) local _, set = ctx.state('x', 1) set(2) end)",
    )]);
    shown(&script, "a", &item()).unwrap();
    assert!(script.problems()[0].message.contains("in a handler"));
}

/// `cargo test --release -p babysit-app-core --test script -- --ignored
/// --nocapture`, with `SCRIPT_FIXTURE` a recorded session.
#[test]
#[ignore = "a measurement"]
fn measure() {
    let files = match std::env::var("SCRIPT_FIXTURE") {
        Ok(f) => vec![PathBuf::from(f)],
        Err(_) => fixtures(),
    };
    let items: Vec<Rc<Value>> = files.iter().flat_map(|f| tools(f)).collect();
    let data = Rc::new(json!({"view": {"narrow": false, "touch": false}}));
    let script = Script::builtin();
    let report = |what: &str, mut t: Vec<Duration>| {
        t.sort();
        let at = |q: f64| t[((t.len() - 1) as f64 * q) as usize];
        println!(
            "{what:<34} n={:<6} p50={:>9.1?} p99={:>9.1?} max={:>9.1?}",
            t.len(),
            at(0.5),
            at(0.99),
            at(1.)
        );
    };
    let time = |f: &mut dyn FnMut()| {
        let s = Instant::now();
        f();
        s.elapsed()
    };
    let load: Vec<_> = (0..20)
        .map(|_| time(&mut || drop(Script::builtin())))
        .collect();
    report("load", load);
    let mut clone = Vec::new();
    let mut first = Vec::new();
    let mut hit = Vec::new();
    let mut slow = Vec::new();
    for (i, item) in items.iter().enumerate() {
        clone.push(time(&mut || drop(std::hint::black_box((**item).clone()))));
        let key = i.to_string();
        let mut draw = || {
            let own = Rc::new((**item).clone());
            let d = script.draw("ToolRow", &key, &own, &data).unwrap();
            std::hint::black_box((d, own));
        };
        first.push(time(&mut draw));
        slow.push((
            *first.last().unwrap(),
            item["tool_name"].to_string(),
            item["result_text"].as_str().map_or(0, str::len),
            item["args_text"].as_str().map_or(0, str::len),
            item["diff_text"].as_str().map_or(0, str::len),
        ));
        hit.push(time(&mut draw));
    }
    report("item clone (the app does it now)", clone);
    report("Luau, run (with item clone)", first);
    report("Luau, kept (with item clone)", hit);
    slow.sort_by_key(|x| std::cmp::Reverse(x.0));
    for s in slow.iter().take(6) {
        println!("slow n=1 {s:?} (time, tool, result, args, diff bytes)");
    }
    println!("Lua memory {} KiB", script.memory() / 1024);
}

#[test]
fn data_props_are_live_paths_or_values() {
    let script = load(&[(
        "a.luau",
        r#"
    ui.define("W", function(item, ctx)
        return column { id = "w", children = {
            ui.has(ctx.data.sessions) and text { id = "t", text = "some" },
            ui.has(ctx.data.none) and text { id = "n", text = "none" },
            progress { id = "p", value = 0.5 },
            raw_json { id = "r", value = item.sub },
            select { id = "s", options = { { value = "a", label = "A" }, false, ctx.data.sessions[1] },
                     on_change = function(app, v) app.send_prompt { input = v } end },
            menu_button { id = "m", icon = "plus", items = {
                false,
                { label = "{{ x }}", group = "G", checked = true, action = { name = "send_prompt", input = "{{ y }}" } },
            } },
            text { id = "i", text = ctx.input.field or "" },
            virtual_list { id = "l", items = ctx.data.sessions },
        } }
    end)"#,
    )]);
    let data = Rc::new(json!({"sessions": [{"value": "b"}], "none": []}));
    let item = Rc::new(json!({"sub": {"x": 1}}));
    script.set_input(&Rc::new(json!({"field": "typed"})));
    let node = script.draw("W", "w", &item, &data).unwrap();
    assert_eq!(script.problems(), []);
    let ids: Vec<&str> = node.children.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["t", "p", "r", "s", "m", "i", "l"]);
    let kind = |i: usize| &node.children[i].kind;
    assert!(matches!(kind(1), NodeKind::Progress(p) if p.value == Some(0.5)));
    assert!(matches!(kind(2), NodeKind::RawJson(p) if p.value == Bound::Path("item.sub".into())));
    let NodeKind::Select(s) = kind(3) else {
        panic!()
    };
    assert_eq!(
        s.options,
        Bound::Value {
            value: json!([{"value": "a", "label": "A"}, {"value": "b"}])
        }
    );
    assert_eq!(
        ui::select_option(&json!({"value": "b"})),
        ("b".into(), "b".into())
    );
    let Some(ActionProp::Handler(id)) = s.change else {
        panic!()
    };
    let acts = script.press(id, &data, Value::Null, &json!("chosen"));
    assert!(format!("{acts:?}").contains("chosen"));
    let NodeKind::MenuButton(m) = kind(4) else {
        panic!()
    };
    assert_eq!(m.items.len(), 1);
    assert_eq!(m.items[0].label.as_deref(), Some("{{ x }}"));
    assert_eq!(m.items[0].checked, Some(true));
    assert!(matches!(kind(6), NodeKind::VirtualList(p) if p.items == "$.sessions"));
    // Typing draws it again.
    script.set_input(&Rc::new(json!({"field": "more"})));
    let again = script.draw("W", "w", &item, &data).unwrap();
    assert!(format!("{:?}", again.children[5]).contains("more"));
}

fn plugin(text: &str) -> Script {
    let text = format!("local ui = require('babysit/ui')\n{text}");
    let s = Script::load(&[Plugin::new("t.luau", &text)], None);
    assert_eq!(s.problems(), []);
    s
}

/// Runs what a handler waits for, to its end.
fn run_to_end(s: &Script, mut acts: Acts, data: &Rc<Value>) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        out.extend(acts.actions.iter().map(|a| format!("{a:?}")));
        let Some(job) = acts.job else {
            return out;
        };
        acts = s.finish(job.id, job.request.run(), data, Value::Null);
    }
}

fn command(s: &Script, id: &str, data: &Rc<Value>) -> Vec<String> {
    let all = s.commands();
    let c = all.iter().find(|c| c.id == id).expect("the command");
    let ActionProp::Handler(h) = &c.run else {
        panic!("a function");
    };
    run_to_end(s, s.press(*h, data, Value::Null, &Value::Null), data)
}

#[test]
fn a_handler_waits_for_commands_and_files() {
    let dir = std::env::temp_dir().join(format!("babysit-app-jobs-{}", std::process::id()));
    let s = plugin(&format!(
        r#"
        local dir = "{}"
        ui.command {{ id = "go", run = function(app)
          app.fs.write(dir .. "/a/b.txt", "one")
          app.fs.append(dir .. "/a/b.txt", " two")
          assert(app.fs.read(dir .. "/none") == nil)
          assert(app.fs.list(dir)[1].folder)
          local out = app.exec({{ "cat" }}, {{ stdin = app.fs.read(dir .. "/a/b.txt") }})
          assert(out.ok and out.stdout == "one two")
          assert(app.exec("exit 3").code == 3)
          assert(not pcall(app.exec, {{ "sleep", "5" }}, {{ timeout = 0.1 }}))
          assert(app.json.decode('{{"a": [1, true]}}').a[2] == true)
          app.sleep(0.01)
          app.copy_text {{ text = app.data.word }}
        end }}
        "#,
        dir.display()
    ));
    let data = Rc::new(json!({"word": "hello"}));
    let acts = command(&s, "go", &data);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(s.problems(), []);
    assert!(acts.len() == 1 && acts[0].contains("hello"), "{acts:?}");
}

#[test]
fn watches_events_and_timers_run() {
    let s = plugin(
        r#"
        ui.on("run_finished", function(app, e)
          app.copy_text { text = e.name .. " " .. e.session.id }
        end)
        ui.watch(function(ctx) return ctx.data.n end, function(app, now, before)
          app.copy_text { text = `{before} to {now}` }
        end)
        ui.every(1, function(app) app.copy_text { text = "tick" } end)
        "#,
    );
    let start = Instant::now();
    let at = |busy: bool, n: u32| {
        Rc::new(
            json!({"n": n, "all_sessions": [{"kind": "session", "key": "k", "id": "s1", "busy": busy}]}),
        )
    };
    let tick = |d: &Rc<Value>, secs: u64| {
        let all = s.tick(start + Duration::from_secs(secs), d, &Value::Null);
        format!("{:?}", all.iter().map(|a| &a.actions).collect::<Vec<_>>())
    };
    assert_eq!(tick(&at(true, 1), 0), "[]");
    assert_eq!(tick(&at(true, 1), 0), "[]");
    let out = tick(&at(false, 2), 0);
    assert!(
        out.contains("run_finished s1") && out.contains("1 to 2"),
        "{out}"
    );
    assert_eq!(tick(&at(false, 2), 0), "[]");
    assert!(tick(&at(false, 2), 3).contains("tick"));
    assert_eq!(s.problems(), []);
}

/// The files of `ui.saved` all in `dir`.
fn files(dir: &Path) -> SavedFiles {
    SavedFiles {
        dir: dir.into(),
        builtin_dir: dir.into(),
        ..SavedFiles::default()
    }
}

/// An empty folder of the test `name`.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("babysit-app-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The folders as the list gets them: `title: sessions`, `-` closed.
fn folders(s: &Script) -> Vec<String> {
    let groups = s.session_groups(&Rc::new(json!({})));
    let line = |g: &babysit_app_core::sessions::ListGroup| {
        assert!(g.nested && g.id.starts_with("folder:"));
        let of = g.sessions.iter().map(|s| format!(" {}/{}", s.host, s.id));
        let closed = if g.collapsed == Some(true) { "-" } else { "" };
        format!("{closed}{}:{}", g.title, of.collect::<String>())
    };
    groups.iter().map(line).collect()
}

/// What earlier versions kept: the app's sections, and the folders of the
/// plugin `folders.luau`.
fn earlier() -> Value {
    json!({
        "state": {
            "sections": [
                {"id": "s1", "name": "Work", "sessions": [
                    {"host": "local", "id": "a"}, {"host": "ts://gone", "id": "off"}]},
                {"id": "s2", "name": "Closed", "collapsed": true},
            ],
            "collapsed_groups": ["agents", "folder:f2"],
        },
        "folders": [
            {"id": "f1", "name": "Mine", "sessions": ["local/b", "ts://gone/x"]},
            {"id": "f2", "name": "Both", "sessions": ["local/a", "local/c"]},
            // The plugin's other file: the same folder with one more.
            {"id": "f1", "name": "Mine", "sessions": ["local/b", "local/d"]},
        ],
    })
}

const TAKEN_OVER: [&str; 4] = [
    "Work: local/a ts://gone/off",
    "-Closed:",
    "Mine: local/b ts://gone/x local/d",
    "-Both: local/c",
];

#[test]
fn earlier_sections_and_folders_are_taken_over_once() {
    let dir = scratch("take-over");
    let start = |earlier: Value| {
        let files = SavedFiles {
            earlier,
            ..files(&dir)
        };
        let s = Script::load_saved(&[], None, files);
        assert_eq!(s.problems(), []);
        s
    };
    let file = dir.join("babysit-default.json");
    assert_eq!(folders(&start(earlier())), TAKEN_OVER);
    let first = std::fs::read(&file).unwrap();
    // Again, also when the app ended before the file was in place.
    assert_eq!(folders(&start(earlier())), TAKEN_OVER);
    assert_eq!(std::fs::read(&file).unwrap(), first);
    std::fs::rename(&file, dir.join("babysit-default.json.part")).unwrap();
    assert_eq!(folders(&start(earlier())), TAKEN_OVER);
    assert_eq!(std::fs::read(&file).unwrap(), first);

    // What the user changed since stays; one made since with an earlier
    // version comes too, with an id of its own.
    let s = start(earlier());
    let data = Rc::new(json!({"view": {}}));
    let row = json!({"kind": "group", "group": "folder:s1", "label": "Work", "count": 0});
    let drawn = s.draw("GroupRow", "k", &Rc::new(row), &data).unwrap();
    let delete = entry(&drawn, "Delete Folder").expect("the entry");
    let ActionProp::Handler(id) = delete else {
        panic!("{delete:?}")
    };
    s.press(id, &data, Value::Null, &Value::Null);
    s.save();
    let mut later = earlier();
    let new = json!({"id": "f1", "name": "New", "sessions": [{"host": "local", "id": "n"}]});
    later["state"]["sections"].as_array_mut().unwrap().push(new);
    let mut want = TAKEN_OVER[1..].to_vec();
    want.push("New: local/n");
    for _ in 0..2 {
        assert_eq!(folders(&start(later.clone())), want);
    }
    // Without the old files too.
    assert_eq!(folders(&start(Value::Null)), want);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The action of the menu entry `label` somewhere in `n`.
fn entry(n: &Node, label: &str) -> Option<ActionProp> {
    let own = match &n.kind {
        NodeKind::Pressable(p) => p.context_menu.as_deref(),
        _ => None,
    };
    let entries = own.unwrap_or_default().iter();
    let found = entries
        .filter(|e| e.label.as_deref() == Some(label))
        .find_map(|e| e.action.clone());
    found.or_else(|| n.children.iter().find_map(|c| entry(c, label)))
}

#[test]
fn what_cannot_be_read_is_kept_and_reported() {
    let dir = scratch("take-over-bad");
    let start = |earlier: Value, problems: &[&str]| {
        Script::load_saved(
            &[],
            None,
            SavedFiles {
                earlier,
                problems: problems.iter().map(|p| (*p).to_owned()).collect(),
                ..files(&dir)
            },
        )
    };
    let told = |s: &Script| {
        s.tick(Instant::now(), &Rc::new(json!({})), &Value::Null);
        let all: Vec<String> = s.problems().iter().map(ToString::to_string).collect();
        all.join("\n")
    };
    // A source that could not be read is taken over once it can.
    let mut without = earlier();
    without["state"] = json!({"sections": null, "collapsed_groups": null});
    let s = start(without, &["cannot read state.json: no"]);
    assert!(told(&s).contains("cannot read state.json"));
    assert_eq!(folders(&s).len(), 2);
    let s = start(earlier(), &[]);
    assert_eq!(told(&s), "");
    let all = folders(&s);
    assert_eq!(all.len(), 4);
    assert!(all.contains(&"Work: ts://gone/off".to_owned()), "{all:?}");
    std::fs::remove_dir_all(&dir).unwrap();

    // What is no folder is told; the others come.
    let s = start(
        json!({"state": {"sections": [7, {"name": "x"}, {"id": "s1", "sessions": [
            {"host": "local", "id": "a"}, {"host": 1}, "b"]}], "collapsed_groups": 3},
            "folders": "no"}),
        &[],
    );
    assert_eq!(folders(&s), ["s1: local/a"]);
    let all = told(&s);
    for what in [
        "section 1 has no id",
        "section 2 has no id",
        "section s1 names sessions",
        "no list",
    ] {
        assert!(all.contains(what), "{what}: {all}");
    }
    std::fs::remove_dir_all(&dir).unwrap();

    // The folders' own file is no JSON: it is moved, and told.
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("babysit-default.json");
    for (n, bad) in ["json.bad", "json.bad2"].into_iter().enumerate() {
        std::fs::write(&file, format!("no {n}")).unwrap();
        let s = start(earlier(), &[]);
        assert!(told(&s).contains(bad));
        assert_eq!(folders(&s), TAKEN_OVER);
        let kept = std::fs::read_to_string(file.with_extension(bad)).unwrap();
        assert_eq!(kept, format!("no {n}"));
    }
    std::fs::remove_dir_all(&dir).unwrap();

    // It cannot be read (here a folder is in its place): nothing is written.
    std::fs::create_dir_all(&file).unwrap();
    let s = start(earlier(), &[]);
    assert!(told(&s).contains("not saved"));
    assert_eq!(folders(&s), TAKEN_OVER);
    assert!(file.is_dir());
    std::fs::remove_dir_all(&dir).unwrap();

    // Only looking (`ui render --live`) writes nothing.
    let s = Script::load_saved(
        &[],
        None,
        SavedFiles {
            earlier: earlier(),
            read_only: true,
            ..files(&dir)
        },
    );
    assert_eq!(folders(&s), TAKEN_OVER);
    s.save();
    assert!(!dir.exists());
}

#[test]
fn plugins_name_groups_of_sessions() {
    let data = Rc::new(json!({"n": 1}));
    let s = plugin(
        r#"ui.replace("SessionGroups", function(_, ctx, original)
          local all = original()
          table.insert(all, 1, { id = "g", title = `G {ctx.data.n}`, sessions = { "ts://a/b" } })
          return all
        end)"#,
    );
    let all = s.session_groups(&data);
    assert_eq!(
        (all.len(), all[0].title.as_str(), all[0].collapsed),
        (1, "G 1", None)
    );
    assert_eq!(all[0].sessions, [SessionRef::new("ts://a", "b")]);
    assert!(!all[0].nested);
    // Asked again only when what it read changed.
    let runs = s.stats().runs;
    assert!(Rc::ptr_eq(&all, &s.session_groups(&data)));
    assert!(Rc::ptr_eq(
        &all,
        &s.session_groups(&Rc::new(json!({"n": 1, "m": 2})))
    ));
    assert_eq!(s.stats().runs, runs);
    assert_eq!(s.session_groups(&Rc::new(json!({"n": 2})))[0].title, "G 2");
    // It needs no session for that.
    assert!(!s.needs_all_sessions());

    // A wrong value is told, and the built-in one counts.
    for (text, why) in [
        ("return 7", "a list"),
        ("return { { title = 'x' } }", "`id`"),
        ("return { { id = 'a' }, { id = 'a' } }", "already"),
        ("return { { id = 'a', sessions = { 'x' } } }", "key"),
        ("error('boom')", "boom"),
    ] {
        let s = plugin(&format!(
            r#"ui.replace("SessionGroups", function() {text} end)"#
        ));
        assert!(s.session_groups(&data).is_empty());
        assert!(s.problems()[0].message.contains(why), "{:?}", s.problems());
    }
}

#[test]
fn saved_values_survive_a_restart() {
    let dir = std::env::temp_dir().join(format!("babysit-app-saved-{}", std::process::id()));
    let text = r#"
        local ui = require("babysit/ui")
        local n = ui.saved("n", { count = 0 })
        ui.command { id = "more", run = function(app)
          n.set { count = n.get().count + 1 }
          app.copy_text { text = `count {n.get().count}` }
        end }
    "#;
    let data = Rc::new(json!({}));
    for want in ["count 1", "count 2"] {
        let s = Script::load_saved(&[Plugin::new("t.luau", text)], None, files(&dir));
        assert!(command(&s, "more", &data)[0].contains(want));
        s.save();
        assert_eq!(s.problems(), []);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_later_plugin_changes_a_command() {
    let s = plugin(
        r#"ui.command { id = "back", shortcut = "cmd-b" } ui.command { id = "forward", run = false }"#,
    );
    let all = s.commands();
    let back = all.iter().find(|c| c.id == "back").unwrap();
    assert_eq!(back.keys, ["cmd-b"]);
    assert_eq!(s.title(back, None).as_deref(), Some("Back"));
    assert!(all.iter().all(|c| c.id != "forward"));
}

/// The title of every command that has a menu, as `menu: title`.
fn titles(s: &Script, data: Option<&Rc<Value>>) -> Vec<String> {
    let all = s.commands();
    let of = |c: &ui::script::Command| Some(format!("{}: {}", c.menu()?, s.title(c, data)?));
    all.iter().filter_map(of).collect()
}

#[test]
fn the_menus_say_what_they_said() {
    let s = Script::builtin();
    assert_eq!(s.menus(), ["Babysit", "File", "Session", "Go", "View"]);
    let mut want = vec![
        "Babysit: Check for Updates…",
        "Babysit: Settings…",
        "File: New Session",
        "Session: Interrupt",
        "Go: Back",
        "Go: Forward",
        "Go: Previous Session",
        "Go: Next Session",
        "View: Make Text Bigger",
        "View: Make Text Smaller",
        "View: Make Text Normal Size",
        "View: Show Gray Rows",
    ];
    // Also before there is data, as the app starts.
    assert_eq!(titles(&s, None), want);
    let update = |installing: bool| {
        Rc::new(json!({"app": {"update": {"version": "0.1.99", "installing": installing}}}))
    };
    want.insert(1, "Babysit: Restart to Update (0.1.99)…");
    assert_eq!(titles(&s, Some(&update(false))), want);
    want[1] = "Babysit: Installing Update…";
    assert_eq!(titles(&s, Some(&update(true))), want);
    assert_eq!(s.problems(), []);
}

#[test]
fn a_plugin_changes_the_menus_and_a_bad_one_does_not_break_them() {
    let s = plugin(
        r#"ui.command { id = "settings", title = function(ctx) return `Settings of {ctx.data.me}` end }
        ui.command { id = "check-for-updates", title = function() return nil end }
        ui.command { id = "text-bigger", menu = "Text" }
        ui.command { id = "mine", menu = "Babysit", run = "show_settings" }"#,
    );
    let all = titles(&s, Some(&Rc::new(json!({"me": "Ann"}))));
    assert!(all.contains(&"Babysit: Settings of Ann".into()), "{all:?}");
    assert!(all.contains(&"Text: Make Text Bigger".into()), "{all:?}");
    assert!(all.contains(&"Babysit: mine".into()), "{all:?}");
    assert!(!all.iter().any(|t| t.contains("Updates")), "{all:?}");
    assert_eq!(s.menus()[0], "Babysit");

    let was = titles(&Script::builtin(), Some(&Rc::default()));
    for (bad, why) in [
        ("title = function() error('no title') end", "no title"),
        ("title = function() return 4 end", "must return a string"),
        ("title = function() while true do end end", "took too long"),
        ("title = {}", "must be a string or a function"),
        ("run = { name = 'no_such_action' }", "no_such_action"),
    ] {
        let s = load(&[(
            "bad.luau",
            &format!("ui.command {{ id = \"settings\", {bad} }}"),
        )]);
        assert_eq!(titles(&s, Some(&Rc::default())), was, "{bad}");
        let problems = s.problems();
        assert_eq!(problems.len(), 1, "{bad}: {problems:?}");
        assert!(
            problems[0].plugin == "bad.luau" && problems[0].message.contains(why),
            "{bad}: {problems:?}"
        );
    }
}

fn notice(mut raw: Value) -> Notice {
    raw["level"] = json!("info");
    serde_json::from_value(raw).unwrap()
}

#[test]
fn the_notices_say_what_they_said() {
    let s = Script::builtin();
    let not_opened = "Babysit opens only documents, images, audio and video. \
                      Open it from the Finder if you trust it.";
    let stopped = "Nothing here updates any more. Restart Babysit.";
    for (raw, title, detail) in [
        (json!({"kind": "message", "text": "a {b}"}), "a {b}", ""),
        (
            json!({"kind": "engine_stopped"}),
            "The engine stopped",
            stopped,
        ),
        (
            json!({"kind": "nothing_to_restore"}),
            "No queued messages to restore",
            "",
        ),
        (
            json!({"kind": "downloaded", "name": "a.png"}),
            "Downloaded a.png to Downloads",
            "",
        ),
        (
            json!({"kind": "revealed", "name": "a.sh"}),
            "Showing a.sh in the Finder",
            not_opened,
        ),
        (
            json!({"kind": "download_failed", "name": "a", "error": "no"}),
            "Couldn't download a",
            "no",
        ),
        (
            json!({"kind": "open_failed", "name": "a", "error": "no"}),
            "Couldn't open a",
            "no",
        ),
        (
            json!({"kind": "uploading", "name": "a"}),
            "Uploading a…",
            "",
        ),
        (
            json!({"kind": "uploaded_not_inserted", "host": "ts://h1", "paths": "/t/a '/t/b c'"}),
            "Uploaded to ts://h1 (not inserted): /t/a '/t/b c'",
            "",
        ),
        (
            json!({"kind": "upload_failed", "name": "a", "error": "no"}),
            "Couldn't upload a: no",
            "",
        ),
        (
            json!({"kind": "upload_failed", "name": "a", "folder": true, "more": 2}),
            "Couldn't upload a: it is a folder; only files can be uploaded (and 2 more)",
            "",
        ),
        (
            json!({"kind": "attach_failed", "name": "photo 2", "error": "no", "more": 1}),
            "attach_files: Couldn't attach photo 2: no (and 1 more)",
            "",
        ),
        (
            json!({"kind": "attach_failed"}),
            "attach_files: a photo did not load",
            "",
        ),
        (
            json!({"kind": "update_ready", "version": "1.2.3"}),
            "Babysit 1.2.3 is ready",
            "",
        ),
        (
            json!({"kind": "update_installing", "version": "1.2.3"}),
            "Installing Babysit 1.2.3…",
            "",
        ),
        (
            json!({"kind": "update_failed", "version": "1.2.3", "error": "no"}),
            "Babysit 1.2.3 could not be installed",
            "no",
        ),
        (
            json!({"kind": "update_checking"}),
            "Checking for Updates…",
            "",
        ),
        (
            json!({"kind": "update_downloading", "version": "1.2.3"}),
            "Downloading Babysit 1.2.3…",
            "",
        ),
        (
            json!({"kind": "update_verifying", "version": "1.2.3"}),
            "Verifying Babysit 1.2.3…",
            "",
        ),
        (
            json!({"kind": "up_to_date", "version": "1.2.3"}),
            "Babysit 1.2.3 is up to date",
            "",
        ),
        (
            json!({"kind": "update_check_failed", "error": "no"}),
            "Could not check for updates",
            "no",
        ),
        (
            json!({"kind": "maybe_sent", "action": "answer_dialog"}),
            "The cancelled dialog answer may have been sent already: a try had no clear answer",
            "",
        ),
        (
            json!({"kind": "maybe_written", "action": "abort", "error": "lost"}),
            "abort may not have been written: lost",
            "",
        ),
        (
            json!({"kind": "link_unknown_host", "host": "ts://x", "id": "s", "name": "x"}),
            "unknown host ts://x: session s not opened",
            "",
        ),
        (
            json!({"kind": "link_not_found", "host": "local", "id": "s", "name": "This Mac"}),
            "session s not found on This Mac",
            "",
        ),
        (
            json!({"kind": "link_lookup_failed", "host": "local", "id": "s", "name": "This Mac",
                "error": "no"}),
            "cannot look up session s on This Mac: no",
            "",
        ),
    ] {
        let said = s.toast_text(&notice(raw.clone()), &Rc::default());
        assert_eq!(said, Some((title.into(), detail.into())), "{raw}");
    }
    // How far a download is.
    for (received, total, want) in [
        (12_340_000, Some(48_000_000_u64), "12.3 MB / 48.0 MB"),
        (1_500, None, "2 KB"),
        (20, None, "20 bytes"),
        (999_499, None, "999 KB"),
        (999_500, None, "1.0 MB"),
        (999_950_000_u64, None, "1.00 GB"),
    ] {
        let raw = json!({"kind": "downloading", "name": "a", "received": received, "total": total});
        let said = s.toast_text(&notice(raw), &Rc::default());
        assert_eq!(said, Some(("Downloading a…".into(), want.into())));
    }
    assert_eq!(s.problems(), []);
}

#[test]
fn a_plugin_says_the_notices_and_a_bad_one_loses_none() {
    let n = notice(json!({"kind": "downloaded", "name": "a.png"}));
    let s = plugin(
        r#"ui.replace("ToastText", function(notice, ctx, original)
            if notice.kind == "downloaded" then
                return `{notice.name} ist da`, `für {ctx.data.me}`
            end
            return original()
        end)"#,
    );
    let data = Rc::new(json!({"me": "Ann"}));
    let said = |s: &Script, n: &Notice| s.toast_text(n, &data).unwrap();
    assert_eq!(said(&s, &n), ("a.png ist da".into(), "für Ann".into()));
    let checking = notice(json!({"kind": "update_checking"}));
    assert_eq!(said(&s, &checking).0, "Checking for Updates…");
    assert_eq!(s.problems(), []);

    for (bad, why) in [
        ("error('broken')", "broken"),
        ("return nil", "must return a text"),
        ("return ''", "must return a text"),
        ("return {}", "must return a text"),
        ("return 'a', {}", "must return a text"),
        ("while true do end", "took too long"),
    ] {
        let s = load(&[(
            "bad.luau",
            &format!("ui.replace('ToastText', function() {bad} end)"),
        )]);
        let want = ("Downloaded a.png to Downloads".to_owned(), String::new());
        assert_eq!(said(&s, &n), want, "{bad}");
        let problems = s.problems();
        assert_eq!(problems.len(), 1, "{bad}: {problems:?}");
        assert!(
            problems[0].plugin == "bad.luau" && problems[0].message.contains(why),
            "{bad}: {problems:?}"
        );
    }
    // The built-in one cannot say this either: the caller has plain words.
    let odd = notice(json!({"kind": "downloading", "name": "a.png"}));
    let s = Script::builtin();
    assert_eq!(s.toast_text(&odd, &data), None);
    assert_eq!(odd.plain().0, "Downloading: a.png");
}

#[test]
fn plugins_choose_order_and_group_the_sessions() {
    assert_eq!(
        plugin("").judge(&Rc::new(json!({"all_sessions": []})), RowChanges::Any),
        None
    );
    let s = plugin(
        r#"
        local ran = 0
        ui.replace("SessionFilter", function(s, ctx, original)
          return original() or s.id == ctx.data.keep
        end)
        ui.replace("SessionOrder", function(s) return if s.id == "c" then { 0, "x" } else nil end)
        ui.replace("SessionGroup", function(s)
          ran += 1
          print(ran)
          return if s.busy then { id = "busy", title = "Busy", order = 1 } else nil
        end)
        "#,
    );
    let row = |id: &str, shown: bool, busy: bool| json!({"key": format!("h/{id}"), "host": "h", "id": id, "shown": shown, "busy": busy});
    let all = [
        row("a", true, true),
        row("b", false, false),
        row("c", true, false),
        row("d", false, false),
    ];
    let said = |keep: &str| {
        let rules = s
            .judge(
                &Rc::new(json!({"keep": keep, "all_sessions": all})),
                RowChanges::Any,
            )
            .unwrap();
        let of: Vec<String> = rules
            .sessions
            .iter()
            .map(|r| {
                format!(
                    "{} {} {:?} {:?}",
                    r.id,
                    r.shown,
                    r.order,
                    r.group.as_deref()
                )
            })
            .collect();
        (of, rules.groups.clone())
    };
    let (of, groups) = said("b");
    assert_eq!(
        of,
        [
            "a true None Some(\"busy\")",
            "b true None None",
            "c true Some(0) None",
            "d false None None"
        ]
    );
    assert_eq!(groups[0].title, "Busy");
    assert_eq!(said("d").0[1], "b false None None");
    assert_eq!(s.problems(), []);
}

/// Judging only what changed says what judging every session says, whatever
/// changes; and it asks about those sessions only.
#[test]
fn judging_follows_changes() {
    use babysit_app_core::engine::patch;
    let rules = r#"
        ui.replace("SessionFilter", function(s, ctx, original)
          return original() or s.id == ctx.data.keep
        end)
        ui.replace("SessionOrder", function(s) return if s.raw.n > 5 then s.raw.n else nil end)
        ui.replace("SessionGroup", function(s, ctx)
          return if s.busy then { id = "busy", title = ctx.data.title, order = 1 } else nil
        end)
    "#;
    let s = plugin(rules);
    let row = |id: usize, n: usize| json!({"key": format!("h/r{id}"), "host": "h", "id": format!("r{id}"), "shown": n.is_multiple_of(3), "busy": n.is_multiple_of(2), "selected": false, "raw": {"n": n}});
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut random = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let mut data = json!({"keep": "r1", "title": "Busy", "all_sessions": (0..40).map(|i| row(i, i % 9)).collect::<Vec<_>>()});
    let mut changes = RowChanges::Any;
    let mut next = 40;
    let asked = |s: &Script| s.stats().judged;
    let mut before = None;
    let mut whole = plugin(rules);
    for turn in 0..300 {
        let old = data.clone();
        let list = data["all_sessions"].as_array_mut().unwrap();
        let (at, n) = (random(list.len()), random(9));
        // How many sessions are judged again at most (`None`: all may be).
        let most = match random(8) {
            0 => {
                list[at]["selected"] = json!(turn);
                Some(0)
            }
            1 => {
                let id = list[at]["id"].as_str().unwrap()[1..].parse().unwrap();
                list[at] = row(id, n);
                Some(1)
            }
            2 => {
                list.insert(at, row(next, n));
                next += 1;
                Some(1)
            }
            3 => {
                list.remove(at);
                Some(0)
            }
            4 => {
                let to = random(list.len());
                list.swap(at, to);
                Some(0)
            }
            5 => {
                data["keep"] = json!(format!("r{at}"));
                None
            }
            6 => {
                data["title"] = json!(format!("Busy {n}"));
                None
            }
            _ => Some(0),
        };
        for op in &patch::diff(&old, &data) {
            changes.note(op);
        }
        let count = asked(&s);
        let value = Rc::new(data.clone());
        let said = s.judge(&value, changes.take()).unwrap();
        // Another script looks at every row, now and then a new one.
        if turn % 20 == 0 {
            whole = plugin(rules);
        }
        let all = whole.judge(&value, RowChanges::Any).unwrap();
        assert_eq!(said, all, "turn {turn}");
        if let (Some(most), true) = (most, turn > 0) {
            assert!(
                asked(&s) - count <= most,
                "turn {turn}: {}",
                asked(&s) - count
            );
        }
        if old == data {
            assert!(before.is_some_and(|b| Rc::ptr_eq(&b, &said)) || turn == 0);
        }
        before = Some(said);
    }
    assert_eq!(s.problems(), []);
}

/// `$.all_sessions` is only there for a plugin that may read it, and a
/// watch waits for it.
#[test]
fn a_plugin_keeps_the_ended_sessions() {
    let data = Rc::new(json!({}));
    assert!(!Script::builtin().needs_ended_sessions(&data));
    let keeps = |needs: &str| {
        let s = plugin(&format!(
            r#"local on = ui.state("on", true)
            ui.keep_ended(function(ctx) {needs} end)"#
        ));
        (s.needs_ended_sessions(&data), s.problems().len())
    };
    assert_eq!(keeps("return on.get()"), (true, 0));
    assert_eq!(keeps("return not on.get()"), (false, 0));
    assert_eq!(keeps("error('no')"), (false, 1));
}

#[test]
fn a_plugin_says_whether_it_needs_every_session() {
    let needs = |text: &str| plugin(text).needs_all_sessions();
    assert!(!Script::builtin().needs_all_sessions());
    assert!(!needs(
        r#"ui.replace("SpaceRow", function() return nil end)"#
    ));
    assert!(needs(
        r#"ui.command { id = "x", run = function(app) print(app.data.all_sessions) end }"#
    ));
    assert!(needs(
        r#"ui.replace("SessionFilter", function() return true end)"#
    ));
    // By a name the text does not have.
    let s = plugin(
        r#"
        ui.watch(function(ctx)
          local n = 0
          for _ in ctx.data["all" .. "_sessions"] or {} do n += 1 end
          return n
        end, function(app, now, before)
          app.set_filter { field = "query", value = `{before} {now}` }
        end)
        "#,
    );
    assert!(!s.needs_all_sessions());
    let tick = |d: Value| s.tick(Instant::now(), &Rc::new(d), &Value::Null).len();
    assert_eq!(tick(json!({"all_sessions": null})), 0);
    assert!(s.needs_all_sessions());
    assert_eq!(tick(json!({"all_sessions": [{}, {}]})), 0, "no change yet");
    assert_eq!(tick(json!({"all_sessions": [{}]})), 1);
    assert_eq!(s.problems(), []);
}

#[test]
fn a_plugin_raises_the_time_limit() {
    let text = |limits: &str| {
        format!(
            r#"
            local ui = require("babysit/ui")
            {limits}
            ui.replace("SpaceRow", function()
              local start = os.clock()
              while os.clock() - start < 0.06 do end
              return text {{ id = "slow", text = "slow" }}
            end)
            "#
        )
    };
    for (limits, drawn) in [("", false), ("ui.limits { draw = 2000 }", true)] {
        let s = Script::load(&[Plugin::new("t.luau", &text(limits))], None);
        let none = Rc::new(json!({}));
        let node = s.draw("SpaceRow", "k", &none, &none).expect("a node");
        assert_eq!(node.id == "slow", drawn, "{limits}: {:?}", s.problems());
    }
}

/// Every place the built-in screens have takes what plugins add.
#[test]
fn plugins_add_to_every_place() {
    let s = Script::load(
        &[Plugin::new(
            "t.luau",
            r#"
            local ui = require("babysit/ui")
            for _, at in {
              "sidebar.top", "sidebar.bottom", "session.header", "composer.above", "composer.buttons",
              "status.left", "status.right", "settings.sections",
            } do
              ui.add(at, { id = "mine", view = function(ctx)
                return text { id = "mine-" .. at:gsub("%.", "-"), text = at }
              end })
            end
            for _, at in { "tool.actions", "message.actions" } do
              ui.add(at, { id = "copy", view = function(ctx, item)
                return button { id = "copy-" .. at:gsub("%.", "-"), label = item.key, action = "reconnect" }
              end })
            end
            "#,
        )],
        None,
    );
    let data = Rc::new(json!({
        "session": {"open": true, "writable": true, "show_transcript": true},
        "current": {"items": [], "footer": {"spans": []}},
        "sessions": [], "view": {}, "actions": {},
        "app": {"sheets": {}, "settings": {}},
    }));
    let null = Rc::new(Value::Null);
    let mut shown = String::new();
    for c in ["Sidebar", "Header", "Composer", "SettingsSheet"] {
        shown += &format!("{:?}", s.draw(c, c, &null, &data));
    }
    let user = Rc::new(json!({"key": "k1", "text": "hi"}));
    shown += &format!("{:?}", s.draw("UserRow", "u", &user, &data));
    let tool = json!({"key": "k2", "tool_name": "bash", "args": {}, "status": "done",
        "description": "", "summary": "", "args_text": "", "result_text": ""});
    shown += &format!("{:?}", s.draw("ToolRow", "t", &Rc::new(tool), &data));
    assert!(s.problems().is_empty(), "{:?}", s.problems());
    for at in [
        "mine-sidebar-top",
        "mine-sidebar-bottom",
        "mine-session-header",
        "mine-composer-above",
        "mine-composer-buttons",
        "mine-status-left",
        "mine-status-right",
        "mine-settings-sections",
        "copy-tool-actions",
        "copy-message-actions",
    ] {
        assert!(shown.contains(at), "nothing at {at}");
    }
}

/// The data of a window where `session`, `deck` and hosts say something.
fn state(session: Value, deck: Value) -> Rc<Value> {
    Rc::new(json!({
        "session": session, "deck": deck, "view": {}, "actions": {}, "sessions": [],
        "host_items": [
            {"host": "local", "name": "This Mac", "label": "This Mac", "custom_label": null},
            {"host": "ts://a", "name": "a", "label": "Box", "custom_label": "Box"},
        ],
        "filter": {}, "app": {},
    }))
}

/// `Compact` and `Narrow` decide by a width; a plugin can decide otherwise,
/// and one that gives no boolean gives way.
#[test]
fn luau_decides_what_is_compact_and_narrow() {
    let data = state(json!({}), json!({}));
    let s = Script::builtin();
    assert!(s.compact(699., &data) && !s.compact(700., &data));
    assert!(s.narrow(599., &data) && !s.narrow(600., &data));
    let s = plugin(r#"ui.replace("Compact", function(width) return width < 900 end)"#);
    assert!(s.compact(899., &data) && !s.compact(900., &data));
    assert_eq!(s.problems(), []);
    let s = plugin(r#"ui.replace("Compact", function() return "yes" end)"#);
    assert!(s.compact(699., &data) && !s.compact(700., &data));
    assert_eq!(s.problems().len(), 1);
}

/// A narrow session column folds a tool's diff at first, whatever the device.
#[test]
fn a_narrow_column_folds_diffs() {
    let s = Script::builtin();
    let item = Rc::new(
        json!({"key": "k", "tool_name": "edit", "args": {}, "status": "done",
        "description": "", "summary": "a.rs", "args_text": "", "args_more_lines": 0,
        "result_text": "", "result_more_lines": 0, "has_diff": true,
        "diff_text": "+a", "diff_more_lines": 0}),
    );
    for touch in [false, true] {
        for narrow in [false, true] {
            let data = Rc::new(json!({"session": {}, "deck": {}, "actions": {}, "app": {},
                "view": {"touch": touch, "narrow": narrow}}));
            let node = s.draw("ToolRow", "ToolRow", &item, &data).expect("a row");
            let NodeKind::Collapsible(block) = &node.children[0].kind else {
                panic!("the tool's block");
            };
            let open = block.open == Some(true);
            assert_eq!(open, !narrow, "touch {touch}, narrow {narrow}");
        }
    }
    assert_eq!(s.problems(), []);
}

/// Every text and help tag of what `component` draws of `item`.
fn said(s: &Script, component: &str, item: Value, data: &Rc<Value>) -> Vec<String> {
    let d = s.draw(component, component, &Rc::new(item), data);
    let mut out = Vec::new();
    if let Some(n) = d {
        leaves(&n, Scope::new(data), &mut out);
    }
    out.retain(|l| !l.starts_with("container"));
    out
}

/// The states of the connection, ages, what the app does and the names the
/// app gives: in the words they had when Rust made them.
#[test]
fn the_states_say_what_they_said() {
    let s = Script::builtin();
    let idle = json!({"list_loaded": true});
    let connection = |session: Value| {
        let mut session = session;
        session["open"] = json!(true);
        session["loading"] = json!(true);
        said(&s, "Main", Value::Null, &state(session, idle.clone())).join("|")
    };
    for (session, want) in [
        (json!({"status": "connecting"}), "connecting…"),
        (
            json!({"status": "loading", "loading_percent": 40}),
            "loading history… 40%",
        ),
        (json!({"status": "live"}), "live"),
        (json!({"status": "reconnecting"}), "reconnecting…"),
        (
            json!({"status": "exited", "exit_state": "killed", "exit_code": 143}),
            "session killed, exit code 143",
        ),
        (
            json!({"status": "exited", "exit_state": "killed", "exit_code": null}),
            "session killed",
        ),
        (
            json!({"status": "error", "error": "no babysit"}),
            "error: no babysit",
        ),
    ] {
        let said = connection(session);
        assert!(said.contains(want), "{want}: {said}");
    }

    let list = |deck: Value| said(&s, "ListState", Value::Null, &state(json!({}), deck)).join("|");
    for (secs, want) in [
        (60, "list updated 1 min ago"),
        (59 * 60, "list updated 59 min ago"),
        (2 * 3600, "list updated 2 h ago"),
        (4 * 86400, "list updated 4 d ago"),
    ] {
        let said = list(json!({"list_loaded": true, "list_stale_secs": secs}));
        assert!(said.contains(want), "{want}: {said}");
    }
    assert_eq!(
        list(json!({"list_loaded": true, "list_stale_secs": null})),
        ""
    );

    let busy = |b: Value| {
        let data = state(json!({}), json!({"busy": "x", "busy_with": b}));
        said(&s, "ListBusy", Value::Null, &data).join("|")
    };
    for (b, want) in [
        (
            json!({"kind": "start", "host": "local", "agent": "pi"}),
            "starting pi on local…",
        ),
        (
            json!({"kind": "stop", "host": "ts://a", "id": "x1"}),
            "stopping x1 on ts://a…",
        ),
        (
            json!({"kind": "connect", "host": "ts://b"}),
            "connecting to ts://b…",
        ),
    ] {
        let said = busy(b);
        assert!(said.contains(want), "{want}: {said}");
    }
    assert_eq!(busy(Value::Null), "");

    // A name of the app's own, and one somebody gave.
    let data = state(json!({}), idle);
    for (component, item, want) in [
        (
            "HostRow",
            json!({"host": "local", "label": "x", "count": 1}),
            "This Mac",
        ),
        (
            "HostRow",
            json!({"host": "ts://a", "label": "Box", "count": 1}),
            "Box",
        ),
        (
            "GroupRow",
            json!({"group": "subagents", "label": "x", "count": 1}),
            "Subagents",
        ),
        (
            "GroupRow",
            json!({"group": "mine", "label": "Mine", "count": 1}),
            "Mine",
        ),
    ] {
        let said = said(&s, component, item, &data).join("|");
        assert!(said.contains(want), "{want}: {said}");
    }
    let mut named = (*data).clone();
    named["host_items"][0]["custom_label"] = json!("Studio");
    let item = json!({"host": "local", "label": "Studio", "custom_label": "Studio", "name": "x", "count": 1});
    let said = said(&s, "HostRow", item, &Rc::new(named)).join("|");
    assert!(
        said.contains("Studio") && said.contains("This Mac"),
        "{said}"
    );

    let title = |session: Value| s.window_title(&state(session, json!({}))).unwrap();
    assert_eq!(
        title(json!({"open": true, "id": "x1", "host": "local"})),
        "Babysit — x1 on local"
    );
    assert_eq!(title(json!({"open": false})), "Babysit");
    assert_eq!(s.problems(), []);
}

/// What `component` says of `about`, a component that returns a string.
fn words(s: &Script, component: &str, about: &Value) -> String {
    let data = state(json!({}), json!({}));
    s.words(component, about, &data)
        .map_or_else(String::new, |(text, _)| text)
}

/// What the transcript, its status line and the messages on their way say
/// is what Rust says of them in plain words.
#[test]
fn the_transcript_says_what_it_said() {
    use babysit_app_core::transcript::{NoticeAbout, request::Ended};
    let s = Script::builtin();
    let some = |t: &str| Some(t.to_owned());
    for about in [
        NoticeAbout::Exited {
            state: "killed".into(),
            exit_code: Some(0),
        },
        NoticeAbout::Exited {
            state: "exited".into(),
            exit_code: None,
        },
        NoticeAbout::Aborted,
        NoticeAbout::Interrupted,
        NoticeAbout::RunFailed {
            error: "no money".into(),
        },
        NoticeAbout::CommandFailed {
            command: some("set_model"),
            error: some("no such model"),
        },
        NoticeAbout::CommandFailed {
            command: None,
            error: None,
        },
        NoticeAbout::ExtensionTitle { title: "T".into() },
        NoticeAbout::ExtensionEditorText { text: "x".into() },
    ] {
        let item = json!({"text": "plain", "about": about});
        assert_eq!(words(&s, "NoticeText", &item), about.plain());
    }
    assert_eq!(words(&s, "NoticeText", &json!({"text": "hi"})), "hi");

    for ended in [
        Ended::Cancelled,
        Ended::Confirmed { yes: true },
        Ended::Confirmed { yes: false },
        Ended::Answered { value: some("a") },
        Ended::Answered { value: None },
        Ended::Closed,
        Ended::TimedOut,
    ] {
        let item = json!({"response": "plain", "ended": ended});
        assert_eq!(words(&s, "DialogEnd", &item), ended.plain());
    }

    for (entry, want) in [
        (json!({"state": "queued"}), "waiting to send"),
        (
            json!({"state": "queued", "detail": "needs_open"}),
            "waiting for the session to be opened (its babysit has no keyed send)",
        ),
        (
            json!({"state": "queued", "detail": "needs_connection"}),
            "waiting for the connection",
        ),
        (
            json!({"state": "queued", "detail": "again", "error": "busy"}),
            "waiting to send again (busy)",
        ),
        (
            json!({"state": "queued", "detail": "retrying", "error": "no route"}),
            "waiting to send (last try: no route)",
        ),
        (json!({"state": "sending"}), "sending…"),
        (
            json!({"state": "sending", "detail": "cancelling"}),
            "sending… (cancel requested)",
        ),
        (json!({"state": "sent"}), "sent"),
        (
            json!({"state": "sent", "detail": "not_cancelled"}),
            "sent: it could not be cancelled",
        ),
        (json!({"state": "failed", "error": "gone"}), "gone"),
    ] {
        assert_eq!(words(&s, "OutboxText", &entry), want);
    }

    let queue = json!({"pending": true, "steering": ["a\nb", "c"], "steering_text": "a…\nc",
        "follow_up": ["d"], "follow_up_text": "d"});
    let mut data = (*state(json!({}), json!({}))).clone();
    data["current"] = json!({"pi": {"queue": queue}});
    let shown = said(&s, "Queue", Value::Null, &Rc::new(data)).join("|");
    assert!(
        shown.contains(r"Steering: a…\nSteering: c\nFollow-up: d"),
        "{shown}"
    );

    // The status line, for each state its parts can be in.
    let model = |reasoning: bool| {
        json!({"id": "m", "provider": "p", "reasoning": reasoning,
        "contextWindow": 200_000})
    };
    let mut seen = Vec::new();
    for state in [
        Value::Null,
        json!({"autoCompactionEnabled": false}),
        json!({"model": model(false)}),
        json!({"model": model(true), "thinkingLevel": "high"}),
        json!({"model": model(true)}),
    ] {
        for tokens in [None, Some(None), Some(Some(45_000))] {
            for stats in [
                None,
                Some(json!({"cost": 1.5})),
                Some(
                    json!({"contextUsage": {"percent": null, "contextWindow": 1000, "tokens": null}}),
                ),
            ] {
                let observed = babysit_app_core::pi::stats::Observed {
                    context_tokens: tokens,
                    model: Some("seen".into()),
                    ..Default::default()
                };
                let state = Some(&state).filter(|s| !s.is_null());
                let stats = babysit_app_core::pi::stats::data(stats.as_ref(), state, &observed);
                let about = serde_json::to_value(&stats).unwrap();
                if !stats.context_text.is_empty() {
                    assert_eq!(words(&s, "ContextText", &about), stats.context_text);
                }
                assert_eq!(words(&s, "ModelText", &about), stats.model_text);
                seen.push(stats.text + "|" + &stats.model_text);
            }
        }
    }
    for want in [
        "45k context (auto)|seen",
        "? context|seen",
        "22.5%/200k (auto)|p/m • thinking off",
    ] {
        assert!(seen.iter().any(|s| s == want), "{want}: {seen:?}");
    }
    assert_eq!(words(&s, "ModelText", &json!({"model": null})), "no-model");
    assert_eq!(s.problems(), []);
}

/// A plugin says what the transcript and its status line say.
#[test]
fn a_plugin_says_the_transcript() {
    let s = plugin(
        r#"
        ui.replace("NoticeText", function(item, ctx, original)
            return if item.about and item.about.kind == "aborted" then "abgebrochen" else original()
        end)
        ui.replace("DialogEnd", function(item) return `Ende {item.ended.kind}` end)
        ui.replace("OutboxText", function(entry) return `Post {entry.state}` end)
        ui.replace("QueuedMessage", function(p) return `{p.kind}> {p.text}` end)
        ui.replace("ThinkingText", function(level) return `denkt {level}` end)
        ui.replace("ContextText", function(stats) return `{stats.context_tokens} Token` end)
        "#,
    );
    let mut data = (*state(json!({"open": true}), json!({}))).clone();
    data["current"] = json!({
        "pi": {"queue": {"pending": true, "steering": [], "steering_text": "",
            "follow_up": ["d"], "follow_up_text": "d"}},
        "stats": {"available": true, "model": "m", "thinking": "off", "context_tokens": 45_000,
            "context_text": "45k context", "cost_text": "$1"},
        "footer": {"spans": [{"text": "$1 "}, {"text": "45k context", "tint": "orange"},
            {"text": " · ext", "quiet": true}]},
    });
    let data = Rc::new(data);
    for (component, item, want) in [
        (
            "NoticeRow",
            json!({"text": "aborted", "is_info": true, "about": {"kind": "aborted"}}),
            "abgebrochen",
        ),
        (
            "DialogRow",
            json!({"response": "closed", "ended": {"kind": "closed"}}),
            "Ende closed",
        ),
        (
            "OutboxEntry",
            json!({"entry": {"state": "sending", "text": "hi"}}),
            "Post sending",
        ),
        ("Queue", Value::Null, "follow_up> d"),
        ("StatusLine", Value::Null, "45000 Token"),
        ("StatusLine", Value::Null, " · ext"),
        ("ModelStatus", Value::Null, "m • denkt off"),
    ] {
        let said = said(&s, component, item, &data).join("|");
        assert!(said.contains(want), "{want}: {said}");
    }
    assert_eq!(s.problems(), []);
}

/// The header names what is wrong, and whose it is.
#[test]
fn the_header_says_what_is_wrong_with_the_ui() {
    let s = plugin("");
    let data = state(json!({}), json!({}));
    for (plugin, title) in [
        ("mine.luau", "A plugin has errors"),
        ("babysit/default", "Babysit's UI has errors"),
    ] {
        let errors =
            json!([{"plugin": plugin, "what": "ToolBody", "message": "it took too long\nat 1"}]);
        let node = format!(
            "{:?}",
            s.draw("UiErrors", "UiErrors", &Rc::new(errors), &data)
                .unwrap()
        );
        assert!(node.contains(title), "{node}");
        assert!(
            node.contains(&format!("{plugin}, ToolBody: it took too long…")),
            "{node}"
        );
        assert!(node.contains("CopyText"), "{node}");
    }
    assert_eq!(s.problems(), []);
}

/// A cut text is drawn in time however long its lines are.
#[test]
fn a_long_line_of_a_cut_text_takes_no_time() {
    let s = plugin("");
    let data = state(json!({}), json!({}));
    let long = format!("{}\n… (7 more lines)", "x".repeat(19_000));
    let tool = json!({"key": "k", "tool_name": "x", "args": {}, "status": "done",
        "description": "", "summary": "", "args_text": long, "args_more_lines": 7,
        "result_text": long, "result_more_lines": 7});
    let said_long = said(&s, "ToolRow", tool, &data).join("|");
    assert!(said_long.contains("(7 more lines)"));
    // Nor does a long run of blanks in a summary.
    let blank = json!({"key": "k", "tool_name": "x", "status": "done",
        "args": {}, "summary": "", "args_text": "", "args_more_lines": 0,
        "description": format!("a{}b", " ".repeat(19_000)),
        "result_text": "", "result_more_lines": 0});
    assert!(!said(&s, "ToolRow", blank, &data).is_empty());
    assert_eq!(s.problems(), []);
}

/// Each of them is a plugin's to say, and one that fails gives way.
#[test]
fn a_plugin_says_the_states() {
    let s = plugin(
        r#"
        ui.replace("ConnectionText", function(session) return `Zustand {session.status}` end)
        ui.replace("Ago", function(secs) return `vor {secs // 60} min` end)
        ui.replace("BusyText", function(busy) return `tut {busy.kind}` end)
        ui.replace("GroupLabel", function(item) return item.group:upper() end)
        ui.replace("HostName", function(p, ctx, original)
            return if p.host == "local" then "Dieser Mac" else original()
        end)
        ui.replace("MoreLines", function(n) return `noch {n}` end)
        ui.replace("ImageLine", function(mime) return `Bild {mime}` end)
        ui.replace("WindowTitle", function(_, ctx) return ctx.data.session.id or error("none") end)
        "#,
    );
    let data = state(
        json!({"open": true, "loading": true, "status": "connecting", "id": "x1"}),
        json!({"list_loaded": true, "list_stale_secs": 180, "busy_with": {"kind": "stop"}}),
    );
    let tool = json!({"key": "k", "tool_name": "x", "args": {}, "status": "done",
        "description": "", "summary": "", "args_text": "a\nb\n… (7 more lines)",
        "args_more_lines": 7, "result_text": "", "result_more_lines": 0});
    let image = json!({"key": "k", "tool_name": "x", "args": {}, "status": "done",
        "description": "", "summary": "", "args_text": "", "args_more_lines": 0,
        "result_text": "a\n[image image/png]\n… (3 more lines)", "result_more_lines": 3,
        "result_image_lines": [{"line": 2, "mime_type": "image/png"}]});
    for (component, item, want) in [
        ("Main", Value::Null, "Zustand connecting"),
        ("ListState", Value::Null, "list updated vor 3 min"),
        ("ListBusy", Value::Null, "tut stop"),
        (
            "GroupRow",
            json!({"group": "agents", "label": "Agents", "count": 1}),
            "AGENTS",
        ),
        (
            "HostRow",
            json!({"host": "local", "label": "This Mac", "count": 1}),
            "Dieser Mac",
        ),
        ("ToolRow", tool, r"a\nb\nnoch 7"),
        ("ToolRow", image, r"a\nBild image/png\nnoch 3"),
    ] {
        let said = said(&s, component, item, &data).join("|");
        assert!(said.contains(want), "{want}: {said}");
    }
    assert_eq!(s.window_title(&data).unwrap(), "x1");
    assert_eq!(s.problems(), []);
    assert_eq!(
        s.window_title(&state(json!({}), json!({}))).unwrap(),
        "Babysit"
    );
    assert_eq!(s.problems().len(), 1);
}

/// A width asked for with `at_least` counts only when the answer changes.
#[test]
fn a_width_is_asked_for_without_being_followed() {
    let s = Script::load(
        &[Plugin::new(
            "t.luau",
            r#"
            local ui = require("babysit/ui")
            ui.replace("SpaceRow", function(_, ctx)
              return text { id = "w", text = if ctx.view.at_least(600) then "wide" else "small" }
            end)
            "#,
        )],
        None,
    );
    let null = Rc::new(Value::Null);
    let text = |width: Value| {
        let data = Rc::new(json!({"view": {"width": width}}));
        format!("{:?}", s.draw("SpaceRow", "k", &null, &data).unwrap())
    };
    assert!(text(Value::Null).contains("wide"));
    let runs = s.stats().runs;
    assert!(text(json!(900)).contains("wide") && text(json!(600)).contains("wide"));
    assert_eq!(s.stats().runs, runs);
    assert!(text(json!(599)).contains("small"));
    assert_eq!(s.stats().runs, runs + 1);
    assert!(s.problems().is_empty(), "{:?}", s.problems());
}

/// Any color, any drawing as an icon, looks for parts of a text, and the
/// app's own colors.
#[test]
fn plugins_choose_colors_icons_and_marks() {
    let s = Script::load(
        &[Plugin::new(
            "t.luau",
            r##"
            local ui = require("babysit/ui")
            ui.theme {
              dark = { accent = "#ff8800", syntax_keyword = "#11223344" },
              light = { nothing = "#ffffff", red = "red" },
            }
            ui.replace("SpaceRow", function()
              local said = "an error here"
              local from, to = said:find("error")
              return row { id = "r", children = {
                text { id = "t", text = said, tint = "#123456", marks = {
                  { from = from, to = to, tint = "red", background = "#ff000033", bold = true },
                } },
                icon { id = "i", symbol = "<svg viewBox='0 0 1 1'></svg>" },
              } }
            end)
            "##,
        )],
        None,
    );
    let null = Rc::new(Value::Null);
    let node = s.draw("SpaceRow", "k", &null, &null).unwrap();
    let NodeKind::Text(t) = &node.children[0].kind else {
        panic!("{node:?}")
    };
    assert_eq!(t.tint, Some(Tint::Color(0x123456ff)));
    let m = &t.marks[0];
    assert_eq!((m.from, m.to, m.bold), (4, 8, true));
    assert_eq!(m.background, Some(Tint::Color(0xff000033)));
    let NodeKind::Icon(i) = &node.children[1].kind else {
        panic!("{node:?}")
    };
    assert_eq!(i.symbol, Symbol::Svg("<svg viewBox='0 0 1 1'></svg>"));
    let theme = s.theme();
    assert_eq!(theme.dark["accent"], 0xff8800ff);
    assert_eq!(theme.dark["syntax_keyword"], 0x11223344);
    // Two that are not colors: said, and left out.
    assert!(theme.light.is_empty());
    assert_eq!(s.problems().len(), 2, "{:?}", s.problems());
}

/// The examples of docs/plugins.md load, and it names every component.
#[test]
fn the_documentation_is_right() {
    let doc = include_str!("../../../docs/plugins.md");
    let mut examples = 0;
    for (n, block) in doc.split("```lua\n").skip(1).enumerate() {
        let code = block.split("```").next().unwrap().replace("...", "");
        if !code.contains("ui.") {
            continue;
        }
        examples += 1;
        let code = format!("local ui = require('babysit/ui')\n{code}");
        let script = Script::load(&[Plugin::new("doc.luau", &code)], None);
        assert_eq!(script.problems(), [], "example {n}:\n{code}");
    }
    assert!(examples > 8, "{examples} examples");
    let table = doc.split("| Part | Components |").nth(1).unwrap();
    let table = table.split("\n\n").next().unwrap();
    let mut named: Vec<&str> = table.split('`').skip(1).step_by(2).collect();
    let source = babysit_app_core::ui::script::DEFAULT_SCRIPT;
    let mut there: Vec<&str> = source
        .split("\nui.define(\"")
        .skip(1)
        .map(|s| s.split('"').next().unwrap())
        .collect();
    named.sort();
    there.sort();
    assert_eq!(named, there);
    for place in source.split("place(\"").skip(1) {
        let place = place.split('"').next().unwrap();
        assert!(doc.contains(&format!("`{place}`")), "{place}");
    }
    for color in babysit_app_core::ui::script::COLORS {
        assert!(doc.contains(&format!("`{color}`")), "{color}");
    }
}

/// An image can come long after the last call: making its value has time of
/// its own.
#[test]
fn an_image_comes_after_the_time_of_the_last_call() {
    let picture = ui::Picture::new("image/png", None, std::sync::Arc::new(()));
    let data = Rc::new(json!({}));
    let late = || {
        let s = plugin(
            r#"ui.command { id = "c", run = function(app, image)
                app.copy_text { text = `is {image.type}` }
            end }"#,
        );
        std::thread::sleep(Duration::from_millis(700));
        s
    };
    let s = late();
    assert_eq!(s.menu("DownloadMenu", &picture, &data).len(), 1);
    assert_eq!(s.problems(), []);
    let s = late();
    s.open_image(&picture);
    assert_eq!(s.problems(), []);
    let s = late();
    let all = s.commands();
    let c = all.iter().find(|c| c.id == "c").expect("the command");
    let ActionProp::Handler(id) = c.run else {
        panic!("a function");
    };
    std::thread::sleep(Duration::from_millis(100));
    let acts = s.press(id, &data, Value::Null, &picture);
    assert!(format!("{:?}", acts.actions).contains("is image/png"));
}

/// An image is a value components read the size of and keep, whose data
/// never is in Luau.
#[test]
fn an_image_is_opened_and_read() {
    use babysit_app_core::ui::Picture;
    let s = plugin(
        r#"
        local kept = ui.state("kept", nil)
        local saved = ui.saved("saved", nil)
        ui.define("P", function()
          local i = ui.shown_image()
          return text { id = "t", text = if i
            then `{i.width} {i.height} {i.type} {i == kept.get()}` else "none" }
        end)
        ui.command { id = "keep", run = function() kept.set(ui.shown_image()) end }
        ui.command { id = "save", run = function(app)
          local ok = pcall(saved.set, ui.shown_image())
          app.copy_text { text = `saved {ok}` }
        end }
        ui.command { id = "wrong", run = function(app)
          local ok = pcall(app.open_image, "x")
          app.copy_text { text = `opened {ok}` }
        end }
        ui.command { id = "close", run = function(app) app.close_image() end }
        ui.command { id = "download", run = function(app)
          app.download { image = ui.shown_image() }
          local ok = pcall(app.copy_text, { text = ui.shown_image() })
          app.copy_text { text = `copied {ok}` }
        end }
        "#,
    );
    let data = Rc::new(json!({}));
    let shown = || {
        let node = s.draw("P", "p", &data, &data).expect("a node");
        let NodeKind::Text(t) = &node.kind else {
            panic!("{node:?}");
        };
        t.text.to_string()
    };
    assert!(shown().contains("none"));
    let data_of = std::sync::Arc::new(());
    let picture = Picture::new("image/png", Some((40., 20.)), data_of);
    s.open_image(&picture);
    assert!(shown().contains("40 20 image/png false"));
    command(&s, "keep", &data);
    assert!(shown().contains("image/png true"));
    // Opened while it shows: the same value. Once closed: another one.
    s.open_image(&picture);
    assert!(shown().contains("image/png true"));
    assert!(command(&s, "save", &data)[0].contains("saved false"));
    assert!(command(&s, "wrong", &data)[0].contains("opened false"));
    // `download` takes it, another action does not.
    let acts = command(&s, "download", &data);
    let image = serde_json::to_value(&picture).unwrap();
    assert!(acts[0].contains(&format!("{picture:?}")) || acts[0].contains(&image.to_string()));
    assert!(acts[1].contains("copied false"), "{acts:?}");
    command(&s, "close", &data);
    assert!(shown().contains("none"));
    s.open_image(&picture);
    assert!(shown().contains("image/png false"));
    assert_eq!(s.problems(), []);
}

/// What the list's rules cost when one session changes, with ten folders of
/// ten sessions. `PLUGIN` is a plugin to measure with.
#[test]
#[ignore = "a measurement"]
fn measure_rules() {
    let own = std::env::var("PLUGIN").map(|p| std::fs::read_to_string(p).unwrap());
    let plugins: Vec<Plugin> = own.iter().map(|t| Plugin::new("folders.luau", t)).collect();
    let names = |f: usize| -> Vec<String> {
        let of = f * 20..f * 20 + 10;
        of.map(|i| format!("local/s{i}")).collect()
    };
    let all: Vec<Value> = (0..10)
        .map(|f| json!({"id": format!("f{f}"), "name": f.to_string(), "sessions": names(f)}))
        .collect();
    for n in [216, 8390] {
        let files = SavedFiles {
            earlier: json!({"folders": all}),
            read_only: true,
            ..SavedFiles::default()
        };
        let s = Script::load_saved(&plugins, None, files);
        let row = |i: usize, busy: bool| {
            json!({"key": format!("local/s{i}"), "host": "local", "id": format!("s{i}"),
                "label": format!("Session {i}"), "shown": true, "busy": busy,
                "started_at": "2026-12-10T10:00:00Z",
                "raw": {"parent": (!i.is_multiple_of(3)).then(|| format!("s{}", i - 1))}})
        };
        let needs_all = s.needs_all_sessions();
        let mut data = json!({"sort_by": "recent"});
        if needs_all {
            data["all_sessions"] = (0..n).map(|i| row(i, false)).collect();
        }
        let mut times = Vec::new();
        for turn in 0..40 {
            if needs_all {
                data["all_sessions"][7] = row(7, turn % 2 == 0);
            }
            let data = Rc::new(data.clone());
            let start = Instant::now();
            s.session_groups(&data);
            s.judge(&data, RowChanges::Splices(vec![(7, 1, 1)]));
            s.tick(Instant::now(), &data, &Value::Null);
            times.push(start.elapsed());
        }
        let first = times.remove(0);
        times.sort();
        let problems = s.problems();
        println!(
            "{n} sessions: first {first:?}, then p50 {:?}, {problems:?}",
            times[19]
        );
    }
}

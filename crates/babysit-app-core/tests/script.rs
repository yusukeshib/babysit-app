//! The Luau rows (`ui::script`) show what their JSON templates showed.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use babysit_app_core::agent::AgentId;
use babysit_app_core::framing::Framer;
use babysit_app_core::transcript::Transcript;
use babysit_app_core::ui::path::{self, Scope, interpolate};
use babysit_app_core::ui::script::{Acts, Plugin, Script, read_plugins};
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
fn menu(entries: &[MenuEntry], scope: Scope<'_>, out: &mut Vec<String>) {
    for e in entries {
        if let Some(list) = &e.for_each {
            let one = MenuEntry {
                for_each: None,
                ..e.clone()
            };
            for v in path::eval(list, scope).as_array().into_iter().flatten() {
                menu(std::slice::from_ref(&one), scope.with_item(v), out);
            }
            continue;
        }
        if e.visible
            .as_ref()
            .is_some_and(|c| !path::condition(c, scope))
        {
            continue;
        }
        let text = |s: &Option<String>| s.as_ref().map(|s| interpolate(s, scope));
        out.push(format!(
            "entry {:?} {:?} {} checked={} acts={}",
            text(&e.label),
            text(&e.header),
            e.separator,
            e.checked
                .as_ref()
                .is_some_and(|c| path::condition(c, scope)),
            e.action.is_some(),
        ));
    }
}

/// What each leaf shown says, and how.
fn leaves(n: &Node, scope: Scope<'_>, out: &mut Vec<String>) {
    if !n.shown_in(scope) {
        return;
    }
    let text = |s: &Option<String>| {
        s.as_ref()
            .map(|s| interpolate(s, scope))
            .unwrap_or_default()
    };
    match &n.kind {
        NodeKind::Text(p) => {
            let shown = interpolate(&p.text, scope);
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
        NodeKind::Markdown(p) => out.push(format!(
            "markdown {} {:?}",
            p.breaks,
            interpolate(&p.text, scope)
        )),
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
            let on = |c: &Option<String>| c.as_ref().is_some_and(|c| path::condition(c, scope));
            out.push(format!(
                "pressable {:?} selected={} dimmed={} level={:?} {:?} drag={:?} drop={:?}",
                p.style,
                on(&p.selected),
                on(&p.dimmed),
                p.level
                    .as_ref()
                    .map(|l| l.eval(scope))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                (p.gap, p.padding_x, p.indent),
                p.drag,
                p.drop.iter().map(|d| &d.accepts).collect::<Vec<_>>(),
            ));
            menu(p.context_menu.as_deref().unwrap_or_default(), scope, out);
        }
        _ => {}
    }
    // A container takes room (its gaps) for each child shown, also one that
    // is empty.
    // A `for_each` is its children, once per element.
    if let NodeKind::ForEach(p) = &n.kind {
        for v in path::eval(&p.items, scope).as_array().into_iter().flatten() {
            n.children
                .iter()
                .for_each(|c| leaves(c, scope.with_item(v), out));
        }
        return;
    }
    if !n.children.is_empty() || matches!(n.kind, NodeKind::Column(_) | NodeKind::Row(_)) {
        let shown: usize = n
            .children
            .iter()
            .filter(|c| c.shown_in(scope))
            .map(|c| match &c.kind {
                NodeKind::ForEach(p) => {
                    let of = path::eval(&p.items, scope).as_array().map_or(0, Vec::len);
                    of * c.children.len()
                }
                _ => 1,
            })
            .sum();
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

fn json_template(kind: &str) -> Option<Node> {
    ui::check(include_str!("fixtures/rows.json"))
        .definition
        .unwrap()
        .templates
        .into_iter()
        .find(|t| t.matcher.kind == kind)
        .map(|t| t.layout)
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
    ("section", "SectionRow"),
    ("space", "SpaceRow"),
    ("session", "SessionRow"),
    ("section_parent", "SectionParentRow"),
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
        all.push(json!({"kind": "message", "role": "r", "role_symbol": "message", "text": "m", "model_only": quiet}));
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
        all.push(
            json!({"kind": "section", "section": "s1", "label": "One", "count": count,
            "collapsed": collapsed, "empty": count == 0, "prev": if collapsed { "s0" } else { "" },
            "next": "s2"}),
        );
    }
    all.push(json!({"kind": "space"}));
    for (i, on) in ["agent", "subagent", "process"].into_iter().enumerate() {
        let session = json!({"kind": "session", "key": "local/s", "host": "local", "id": "s",
            "label": "Do {{ it }}", "depth": i, "selected": i == 0, "running": i != 1,
            "mixed_hosts": i == 1, "host_label": "Mac", "busy": i == 0, "needs_attention": i == 1,
            "failed": i == 2, "can_stop": i != 1, "info": "i", "section": if i == 0 { "s1" } else { "" },
            "section_choices": if i == 2 { json!([]) } else { json!([{"section": "s1", "label": "One",
                "current": true, "host": "local", "id": "s"}]) }, on: true});
        all.push(session);
        all.push(
            json!({"kind": "section_parent", "label": "P", "depth": i, "section": "s1",
            "section_label": "One", on: true}),
        );
    }
    all.into_iter().map(Rc::new).collect()
}

/// `App` with states written by the engine tests (`DUMP_STATES=DIR`), against
/// the JSON layout it was written from (`OLD_LAYOUT=FILE`).
#[test]
#[ignore = "needs recorded states"]
fn the_window_shows_what_the_json_layout_showed() {
    let old = std::fs::read_to_string(std::env::var("OLD_LAYOUT").unwrap()).unwrap();
    let old = ui::check(&old).definition.unwrap().layout;
    let script = Script::builtin();
    let (mut n, mut failed) = (0, Vec::new());
    for f in std::fs::read_dir(std::env::var("STATES").unwrap()).unwrap() {
        let f = f.unwrap().path();
        let state: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        for (compact, touch) in [(false, false), (true, false), (true, true), (false, true)] {
            let mut d = state.clone();
            d["view"] = json!({"compact": compact, "narrow": compact, "touch": touch, "hide_list": false,
                "ui": {"errors": []},
                "toasts": [{"key": "t", "success": true, "title": "T", "secondary_detail": "d"},
                    {"key": "u", "error": true, "title": "U", "error_detail": "e", "has_bar": true,
                     "fraction": 0.5, "percent_text": "50%", "restart": true}]});
            d["app"]["sheets"] = json!({
                "rename": {"host": "local", "id": "s", "label": "L", "title": "t"},
                "rename_host": {"host": "local", "label": "L", "name": "n", "custom_label": "c"},
                "section": {"new": true, "section": "s1", "name": "One", "host": "", "id": ""},
                "new_session": {"host": "local", "hosts": [{"host": "local", "label": "Mac"}],
                    "agents": [{"agent": "pi", "label": "pi"}]},
                "settings": {"text_size": {"normal": false, "smaller": true, "larger": false, "text": "110%"},
                    "fonts": [{"family": "f", "label": "F"}], "ui_font": "f", "mono_font": "f"},
            });
            d["hidden_hosts"] =
                json!([{"host": "h", "label": "H", "name": "h", "custom_label": "H"}]);
            d["deck"]["confirm_stop"] = json!({"host": "local", "id": "s", "label": "L",
                "host_label": "Mac", "kind": "pi", "owned_elsewhere": compact});
            let d = Rc::new(d);
            let input =
                Rc::new(json!({"input": if touch { "x" } else { "" }, "new-host": "local"}));
            let mut with_input = (*d).clone();
            with_input["input"] = (*input).clone();
            script.set_input(&input);
            let says = |n: &Node| {
                let mut out = Vec::new();
                leaves(n, Scope::new(&with_input), &mut out);
                out.retain(|l| !l.starts_with("container"));
                out
            };
            let drawn = script
                .draw("App", "app", &Rc::new(Value::Null), &d)
                .unwrap();
            let (want, got) = (says(&old), says(&drawn));
            n += 1;
            if want != got {
                let at = want.iter().zip(&got).take_while(|(a, b)| a == b).count();
                failed.push(format!(
                    "{} {compact} {touch}\n want {:#?}\n got {:#?}",
                    f.display(),
                    &want[at..want.len().min(at + 5)],
                    &got[at..got.len().min(at + 5)]
                ));
            }
        }
    }
    assert_eq!(script.problems(), []);
    println!("{n} compared, {} differ", failed.len());
    for f in failed.iter().take(6) {
        println!("{f}");
    }
    assert!(failed.is_empty());
}

#[test]
fn the_luau_rows_show_what_the_json_templates_showed() {
    let script = Script::builtin();
    let mut seen = std::collections::BTreeMap::new();
    let mut failed = Vec::new();
    let mut all = made_items();
    all.extend(fixtures().iter().flat_map(|f| items(f)));
    for (i, item) in all.iter().enumerate() {
        let kind = item["kind"].as_str().unwrap();
        let Some((_, component)) = ROWS.iter().find(|(k, _)| *k == kind) else {
            continue;
        };
        let template = json_template(kind).unwrap();
        for (narrow, touch) in [(false, false), (true, false), (true, true)] {
            let data = Rc::new(json!({
                "view": {"narrow": narrow, "touch": touch},
                "session": {"writable": !narrow, "read_only": narrow && touch},
                "actions": {"answer_dialog": {"enabled": i % 2 == 0}},
            }));
            let mut want = Vec::new();
            leaves(&template, Scope::new(&data).with_item(item), &mut want);
            let drawn = script.draw(component, &i.to_string(), item, &data).unwrap();
            let mut got = Vec::new();
            leaves(&drawn, Scope::new(&data).with_item(item), &mut got);
            *seen.entry(kind.to_owned()).or_insert(0) += 1;
            if want != got {
                failed.push(format!("{item}\n want {want:#?}\n got {got:#?}"));
            }
        }
    }
    println!("rows compared: {seen:?}");
    assert_eq!(seen.len(), ROWS.len());
    assert_eq!(script.problems(), []);
    assert!(
        failed.is_empty(),
        "{} differ, first:\n{}",
        failed.len(),
        failed[0]
    );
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
    let template = json_template("tool").unwrap();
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
    let mut walk = Vec::new();
    let mut clone = Vec::new();
    let mut first = Vec::new();
    let mut hit = Vec::new();
    let mut slow = Vec::new();
    for (i, item) in items.iter().enumerate() {
        clone.push(time(&mut || drop(std::hint::black_box((**item).clone()))));
        walk.push(time(&mut || {
            let mut out = Vec::new();
            leaves(&template, Scope::new(&data).with_item(item), &mut out);
            std::hint::black_box(out);
        }));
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
    report("JSON template, texts evaluated", walk);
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
    assert!(
        matches!(kind(1), NodeKind::Progress(p) if p.value == Bound::Value { value: json!(0.5) })
    );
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
    let scope = Scope::new(&data);
    assert_eq!(
        s.option(&json!({"value": "b"}), scope),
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
    assert_eq!(
        path::interpolate(m.items[0].label.as_ref().unwrap(), scope),
        "{{ x }}"
    );
    assert!(path::condition(m.items[0].checked.as_ref().unwrap(), scope));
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
        let s = Script::load_saved(&[Plugin::new("t.luau", text)], None, &dir);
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
    assert_eq!(back.title.as_deref(), Some("Back"));
    assert!(all.iter().all(|c| c.id != "forward"));
}

#[test]
fn plugins_choose_order_and_group_the_sessions() {
    assert_eq!(
        plugin("").judge(&Rc::new(json!({"all_sessions": []}))),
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
            .judge(&Rc::new(json!({"keep": keep, "all_sessions": all})))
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
        (of, rules.groups)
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
        "app": {"sheets": {"settings": {}}, "settings": {}},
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

//! The lengths of nodes and of the app's own controls follow the text size
//! (see `Length`): each test draws at the smallest, the default and the
//! largest one.

use super::*;
use crate::style::TextSize;

const SIZES: [u16; 3] = [10, 13, 20];

/// Steps the window's text to `size` points, as ⌘+ and ⌘- do.
fn set_size(cx: &mut VisualTestContext, view: &Entity<WindowView>, size: u16) {
    let now = |cx: &mut VisualTestContext| cx.update(|_, cx| TextSize::global(cx).0) as u16;
    while now(cx) != size {
        let step = if now(cx) < size { "bigger" } else { "smaller" };
        action(cx, view, json!(format!("make_text_{step}")), None);
    }
    redraw(cx, view);
}

fn scale(size: u16) -> f32 {
    f32::from(size) / 13.
}

/// Every node drawn, the sheets and layers too.
fn drawn_tree(cx: &mut VisualTestContext, view: &Entity<WindowView>) -> Value {
    let now = view_of(cx, view, None, false).unwrap();
    let mut trees = vec![now["root"].clone()];
    trees.extend(now["others"].as_array().into_iter().flatten().cloned());
    json!({ "children": trees })
}

/// What is drawn of node `id`: its `x`, `y`, `width` and `height`.
fn place(tree: &Value, id: &str) -> [f32; 4] {
    let nodes = nodes_of(tree);
    let node = nodes
        .iter()
        .find(|n| n["id"] == id && n["bounds"].is_array())
        .unwrap_or_else(|| panic!("{id} is not drawn"));
    [0, 1, 2, 3].map(|i| node["bounds"][i].as_f64().unwrap() as f32)
}

/// `a` is `b`, but for the rounding to the pixels of the screen.
#[track_caller]
fn near(a: f32, b: f32, what: &str) {
    assert!((a - b).abs() <= 1., "{what}: {a}, not {b}");
}

/// Every text, icon and control stays inside the height of its row.
fn rows_hold_their_children(tree: &Value, at: &str) {
    for row in nodes_of(tree) {
        if row["type"] != "row" && row["type"] != "pressable" || !row["bounds"].is_array() {
            continue;
        }
        let side = |n: &Value, i: usize| n["bounds"][i].as_f64();
        let (top, bottom) = (
            side(row, 1).unwrap(),
            side(row, 1).unwrap() + side(row, 3).unwrap(),
        );
        for c in row["children"].as_array().into_iter().flatten() {
            let (Some(y), Some(h)) = (side(c, 1), side(c, 3)) else {
                continue;
            };
            assert!(
                y >= top - 1. && y + h <= bottom + 1.,
                "{at}: {} ({y} + {h}) leaves {} ({top} to {bottom})",
                c["id"],
                row["id"]
            );
        }
    }
}

/// A table of a plugin written before `px`: numbers alone. Its headings are
/// pressables and its cells rows, which once scaled differently.
const TABLE: &str = r#"
    ui.replace("Main", function()
      local function cells(kind, line)
        local out = {}
        for i, w in { 80, 150, 96 } do
          table.insert(out, row { id = `{kind}-{i}`, width = w, children = {
            text { id = `{kind}-{i}-text`, text = "x" },
          } })
        end
        return line { id = kind, padding_x = 8, gap = 12, children = out }
      end
      return column { id = "main", grow = true, measured = true, padding = 10, children = {
        row { id = "bar", height = 52, align = "center", children = { button { id = "go", label = "Go", on_press = "abort" } } },
        row { id = "fixed", height = px(52), width = px(64) },
        cells("heading", pressable),
        cells("cells", row),
        scroll { id = "scroll", height = 40, children = { text { id = "s", text = "s" } } },
        row { id = "progress-row", children = { progress { id = "progress", value = 0.5, width = 200 } } },
      } }
    end)"#;

#[gpui_kit::test]
fn a_plugins_lengths_follow_the_text_size(cx: &mut TestAppContext) {
    ui_of(TABLE);
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    for size in SIZES {
        set_size(cx, &view, size);
        let k = scale(size);
        let tree = drawn_tree(cx, &view);
        let at = format!("{size} pt");
        let of = |id: &str| place(&tree, id);
        for (i, width) in [80., 150., 96.].into_iter().enumerate() {
            let (head, cell) = (
                of(&format!("heading-{}", i + 1)),
                of(&format!("cells-{}", i + 1)),
            );
            near(cell[2], width * k, &format!("{at}: a cell's width"));
            near(head[0], cell[0], &format!("{at}: a heading over its cell"));
            near(head[2], cell[2], &format!("{at}: a heading as wide"));
        }
        near(
            of("heading")[0] - of("main")[0],
            10. * k,
            &format!("{at}: padding"),
        );
        near(
            of("cells-2")[0] - of("cells-1")[0] - of("cells-1")[2],
            12. * k,
            &format!("{at}: gap"),
        );
        near(of("progress")[2], 200. * k, &format!("{at}: progress"));
        // Heights only grow; `px` is what it says.
        near(of("bar")[3], 52. * k.max(1.), &format!("{at}: a height"));
        near(of("scroll")[3], 40. * k.max(1.), &format!("{at}: a scroll"));
        near(of("go")[3], 22. * k.max(1.), &format!("{at}: a button"));
        assert_eq!(of("fixed")[2..], [64., 52.], "{at}: `px`");
    }
}

/// The window's width does not change, what fits in it does.
#[gpui_kit::test]
fn breakpoints_follow_the_text_size(cx: &mut TestAppContext) {
    ui_of(
        r#"ui.replace("Main", function(_, ctx)
          local wide = if ctx.view.at_least(700) then "wide" else "tight"
          return column { id = "main", grow = true, measured = true, children = {
            text { id = "said", text = wide },
          } }
        end)"#,
    );
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    cx.simulate_resize(gpui_kit::size(px(1060.), px(700.)));
    redraw(cx, &view);
    // The list keeps its width, so the session column is 800 wide.
    for (size, width, narrow, said) in [
        (13, 800., false, "wide"),
        (20, 520., true, "tight"),
        (10, 1040., false, "wide"),
        (13, 800., false, "wide"),
    ] {
        set_size(cx, &view, size);
        let tree = drawn_tree(cx, &view);
        near(place(&tree, "main")[2], 800., "the column as drawn");
        let v = data(cx, &view)["view"].clone();
        near(v["width"].as_f64().unwrap() as f32, width, "its width");
        assert_eq!(v["narrow"], narrow, "{size} pt");
        let text = nodes_of(&tree)
            .into_iter()
            .find(|n| n["id"] == "said")
            .unwrap()["text"]
            .clone();
        assert_eq!(text, said, "{size} pt");
    }
}

/// The session, its list and a context menu.
#[gpui_kit::test]
fn the_built_in_controls_follow_the_text_size(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    let mut sidebar = None;
    for size in SIZES {
        set_size(cx, &view, size);
        let k = scale(size);
        let at = format!("{size} pt");
        let tree = drawn_tree(cx, &view);
        rows_hold_their_children(&tree, &at);
        // The window's buttons do not move, nor do the bars they are in.
        assert_eq!(place(&tree, "header")[3], 52., "{at}");
        assert_eq!(place(&tree, "sidebar-titlebar")[3], 52., "{at}");
        near(
            place(&tree, "go-back")[3],
            24. * k.max(1.),
            &format!("{at}: a toolbar button"),
        );
        // The user's: it divides the window.
        let width = place(&tree, "sidebar")[2];
        assert_eq!(*sidebar.get_or_insert(width), width, "{at}");

        let entries = serde_json::from_value(json!([
            {"label": "Rename…", "action": "begin_rename"},
            {"label": "Stop", "action": "stop_session"},
        ]))
        .unwrap();
        view.update(cx, |v, cx| {
            v.open_context_menu(gpui_kit::point(px(60.), px(140.)), entries, None, cx)
        });
        redraw(cx, &view);
        let item = drawn(cx, "context-menu-item-0").unwrap();
        near(
            f32::from(item.size.height),
            22. * k.max(1.),
            &format!("{at}: a menu's row"),
        );
        near(
            f32::from(item.size.width),
            170. * k - 2.,
            &format!("{at}: a menu's width"),
        );
        view.update(cx, |v, cx| v.close_context_menu(cx));
    }
}

/// The button to the end of a list, drawn by `JumpToEnd`.
#[gpui_kit::test]
fn the_floating_button_follows_the_text_size(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    for i in 0..60 {
        let message = json!({"role": "user", "content": format!("said {i}")});
        fake.output(&json!({"type": "message_end", "message": message}));
    }
    settle(cx, &view, "messages", |v, _| {
        v.list_item_count("transcript") >= 60
    });
    for size in SIZES {
        set_size(cx, &view, size);
        scroll(cx, &view, "transcript", 0, 0.);
        redraw(cx, &view);
        let k = scale(size);
        let at = format!("{size} pt");
        let b = drawn(cx, "transcript-jump-to-end").unwrap();
        near(f32::from(b.size.width), 32. * k.max(1.), &at);
        near(f32::from(b.size.height), 32. * k.max(1.), &at);
        let list = view.read_with(cx, |v, _| v.lists["transcript"].state.viewport_bounds());
        near(
            f32::from(list.bottom() - b.bottom()),
            16. * k,
            &format!("{at}: below it"),
        );
    }
}

#[gpui_kit::test]
fn settings_follow_the_text_size(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    action(cx, &view, json!("show_settings"), None);
    for size in SIZES {
        set_size(cx, &view, size);
        let k = scale(size);
        let at = format!("{size} pt");
        let tree = drawn_tree(cx, &view);
        rows_hold_their_children(&tree, &at);
        let label = place(&tree, "settings-mono-font-label-box");
        near(label[2], 130. * k, &format!("{at}: a label"));
        // The sheet is 440 wide, its padding and border off.
        let row = place(&tree, "settings-mono-font-row");
        near(
            row[2],
            400. * k - 2.,
            &format!("{at}: the sheet's contents"),
        );
    }
}

/// The close button stays beside the image it is over.
#[gpui_kit::test]
fn the_image_preview_follows_the_text_size(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    open_preview(cx, &view, (4000., 4000.));
    for size in SIZES {
        set_size(cx, &view, size);
        let k = scale(size);
        let at = format!("{size} pt");
        let close = drawn(cx, "image-preview-close").unwrap();
        near(
            f32::from(close.size.height),
            28. * k.max(1.),
            &format!("{at}: the button"),
        );
        let tree = drawn_tree(cx, &view);
        let room = place(&tree, "image-preview-image");
        let margin = 48. * k.max(1.);
        // A square image as large as the height leaves.
        assert!(
            f32::from(close.bottom()) <= room[1] + margin,
            "{at}: {close:?}"
        );
        let image = view.read_with(cx, |v, _| v.viewers["image-preview-image"].fitted_size());
        near(image.1, room[3] - 2. * margin, &format!("{at}: the image"));
    }
}

/// The session column's width, not the device, decides what the status line
/// shortens; what extensions say stays in both.
#[gpui_kit::test]
fn the_status_line_follows_the_width_on_any_device(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = open_window(cx, &fake, None);
    live_s1(cx, &view, &fake);
    let id = fake.log(|l| {
        l.writes
            .iter()
            .rfind(|w| w["type"] == "get_session_stats")
            .map(|w| w["id"].clone())
    });
    for line in [
        json!({"type": "extension_ui_request", "id": "w1", "method": "setStatus",
            "statusKey": "s", "statusText": "status text that an extension made long enough for a line"}),
        json!({"type": "response", "command": "get_session_stats", "id": id, "success": true,
            "data": {"tokens": {"input": 10, "output": 20}, "cost": 0.25,
                "contextUsage": {"contextWindow": 200_000, "percent": 25.07}}}),
    ] {
        fake.output(&line);
    }
    settle(cx, &view, "the footer", |v, _| {
        let text = v.data()["current"]["footer"]["text"].as_str();
        text.is_some_and(|t| t.contains("25.1%") && t.contains("status text"))
    });
    for (touch, window, narrow) in [
        (false, 1300., false),
        (true, 1300., false),
        (false, 760., true),
        (true, 760., true),
        (true, 390., true),
    ] {
        let at = format!("touch {touch}, {window} wide");
        view.update(cx, |v, _| v.touch = touch);
        cx.simulate_resize(gpui_kit::size(px(window), px(800.)));
        redraw(cx, &view);
        redraw(cx, &view);
        assert_eq!(data(cx, &view)["view"]["narrow"], narrow, "{at}");
        let tree = drawn_tree(cx, &view);
        let nodes = nodes_of(&tree);
        let has = |id: &str| nodes.iter().any(|n| n["id"] == id);
        assert_eq!(has("status-narrow-stats"), narrow, "{at}");
        assert_eq!(has("status-spans"), !narrow, "{at}");
        let spans = if narrow {
            "status-narrow-spans"
        } else {
            "status-spans"
        };
        let said = nodes
            .iter()
            .find(|n| n["id"] == spans)
            .expect(&at)
            .to_string();
        assert!(said.contains("status text"), "{at}: {said}");
        assert_eq!(said.contains("25.1%"), !narrow, "{at}: said once: {said}");
        let line = place(&tree, "status-line");
        assert!(line[3] < 50., "{at}: one line, not {line:?}");
    }
}

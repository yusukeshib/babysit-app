//! The app's menus, a row's context menu (a `pressable`'s `context_menu`)
//! and a `menu_button`'s menu, drawn as a macOS menu: menu material, 6 pt corners, a hairline border and a soft shadow,
//! 13 pt items 22 pt high whose highlight is a rounded accent band with
//! white text, inset separators, and Finder's row of color dots.
//!
//! On iOS the same menu takes iOS's sizes (see [`Metrics`]).
//!
//! gpui 0.3 has no native context menu (its platform layer builds only the
//! application and Dock menus), and GPUI Kit's popup menu has its own
//! look (its theme's popover colors, not the system's menu), so the app
//! draws every menu itself.

use std::rc::Rc;

use babysit_app_core::tags::TagColor;
use babysit_app_core::ui::path;
use babysit_app_core::ui::{ActionProp, MenuEntry};
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::*;
use serde_json::Value;

use crate::interpret::Env;
use crate::style::{Palette, ui_font};
use crate::window::{Download, WindowView};

/// An open context menu.
pub struct ContextMenuState {
    /// Where it was opened (window coordinates).
    pub at: Point<Pixels>,
    /// The menu's corner at `at`: top left for a context menu; for a
    /// button's menu on a touch screen, the corner nearest the button.
    pub corner: gpui::Anchor,
    pub entries: Vec<MenuEntry>,
    /// The template item of the row it belongs to.
    pub item: Option<Rc<Value>>,
    /// The highlighted row (pointer or arrow keys).
    pub highlighted: Option<usize>,
    /// The app's own items, before the definition's `entries` (Download
    /// on an image or a file).
    pub commands: Vec<(String, MenuCommand)>,
    /// A searchable menu's filter (what was typed; `None`: not
    /// searchable). While it is not empty, only the items whose label has
    /// it (any case) show, under their group's header.
    pub filter: Option<String>,
}

/// What a menu item does.
#[derive(Clone)]
pub enum MenuCommand {
    /// A definition's action, run with the item's template item.
    Action(ActionProp),
    /// Download an image or a file (to ~/Downloads).
    Download(Download),
    /// Choose `value` in select `id` (a pop-up button's menu on a touch
    /// screen); `current`: it is chosen now (checked).
    Select {
        id: String,
        value: String,
        current: bool,
    },
}

/// A row of the menu, its entries resolved.
#[derive(Clone)]
pub enum Row {
    Item {
        label: String,
        action: Option<MenuCommand>,
        /// The element of the entry's `for_each` it was made for (its
        /// action runs with it), else the menu's item.
        item: Option<Rc<Value>>,
        checked: bool,
    },
    Header(String),
    Separator,
    Tags {
        set: Option<TagColor>,
        action: Option<ActionProp>,
    },
}

impl ContextMenuState {
    /// The rows shown now: hidden entries left out, separators only
    /// between shown rows, a header before each group of a grouped
    /// `for_each`, and only the items the filter matches.
    pub fn rows(&self, env: &Env) -> Vec<Row> {
        let rows = self.all_rows(env);
        match self.filter.as_deref().filter(|f| !f.is_empty()) {
            Some(f) => filtered(rows, f),
            None => rows,
        }
    }

    fn all_rows(&self, env: &Env) -> Vec<Row> {
        let mut env = env.clone();
        env.item = self.item.clone();
        let mut rows: Vec<Row> = self
            .commands
            .iter()
            .map(|(label, command)| Row::Item {
                label: label.clone(),
                action: Some(command.clone()),
                item: None,
                checked: matches!(command, MenuCommand::Select { current: true, .. }),
            })
            .collect();
        let mut separator = !rows.is_empty();
        for e in &self.entries {
            // An entry with `for_each`: one item per element.
            if let Some(f) = &e.for_each {
                let elements: Vec<Value> = path::eval(f, env.scope())
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let mut group: Option<String> = None;
                for el in elements {
                    let mut scoped = env.clone();
                    let el = Rc::new(el);
                    scoped.item = Some(el.clone());
                    if e.visible.is_some() && !scoped.condition(&e.visible) {
                        continue;
                    }
                    if let Some(l) = &e.label {
                        if std::mem::take(&mut separator) {
                            rows.push(Row::Separator);
                        }
                        if let Some(g) = &e.group {
                            let name = match path::eval(g, scoped.scope()) {
                                Value::String(s) => s.clone(),
                                Value::Null => String::new(),
                                other => other.to_string(),
                            };
                            if group.as_ref() != Some(&name) {
                                if !name.is_empty() {
                                    rows.push(Row::Header(name.clone()));
                                }
                                group = Some(name);
                            }
                        }
                        rows.push(Row::Item {
                            label: scoped.text(l),
                            action: e.action.clone().map(MenuCommand::Action),
                            item: Some(el),
                            checked: e.checked.is_some() && scoped.condition(&e.checked),
                        });
                    }
                }
                continue;
            }
            if e.visible.is_some() && !env.condition(&e.visible) {
                continue;
            }
            if e.separator {
                separator = !rows.is_empty();
                continue;
            }
            if std::mem::take(&mut separator) {
                rows.push(Row::Separator);
            }
            if let Some(h) = &e.header {
                rows.push(Row::Header(env.text(h)));
            } else if let Some(t) = &e.tag {
                let set = path::eval(t, env.scope())
                    .as_str()
                    .and_then(TagColor::parse);
                rows.push(Row::Tags {
                    set,
                    action: e.action.clone(),
                });
            } else if let Some(l) = &e.label {
                rows.push(Row::Item {
                    label: env.text(l),
                    action: e.action.clone().map(MenuCommand::Action),
                    item: self.item.clone(),
                    checked: e.checked.is_some() && env.condition(&e.checked),
                });
            }
        }
        rows
    }
}

/// The items of `rows` whose label has `filter` (any case), each under the
/// header it was under; separators and tag rows go.
fn filtered(rows: Vec<Row>, filter: &str) -> Vec<Row> {
    let filter = filter.to_lowercase();
    let mut out = Vec::new();
    let mut header = None;
    for r in rows {
        match r {
            Row::Header(_) => header = Some(r),
            Row::Item { ref label, .. } if label.to_lowercase().contains(&filter) => {
                out.extend(header.take());
                out.push(r);
            }
            _ => {}
        }
    }
    if out.is_empty() {
        out.push(Row::Item {
            label: "No Results".into(),
            action: None,
            item: None,
            checked: false,
        });
    }
    out
}

/// Whether row `r` can be highlighted (an item with an action).
pub fn selectable(r: &Row) -> bool {
    matches!(
        r,
        Row::Item {
            action: Some(_),
            ..
        }
    )
}

/// Sizes of the menu: a macOS menu, or on iOS 26 its menus (measured on
/// the Human Interface Guidelines' Calendar screenshot: a 250 pt panel,
/// 24 pt corners, 42 pt rows of 17 pt text, no lines between items, a
/// hairline in a 20 pt gap between groups, a gray highlight).
struct Metrics {
    item_height: f32,
    panel_padding: f32,
    panel_padding_x: f32,
    item_inset: f32,
    panel_radius: f32,
    highlight_radius: f32,
    dot: f32,
    dot_gap: f32,
    text: f32,
    header_text: f32,
    min_width: f32,
    /// Side of a checkmark, and its gap to the label.
    check: f32,
    check_gap: f32,
    /// Widest the panel gets (iOS menus have one width).
    max_width: f32,
    /// A hairline between items (iOS).
    item_lines: bool,
    /// Height of a group separator.
    separator: f32,
}

const METRICS: Metrics = if cfg!(target_os = "ios") {
    Metrics {
        item_height: 42.,
        panel_padding: 9.,
        panel_padding_x: 0.,
        item_inset: 13.,
        panel_radius: 24.,
        highlight_radius: 0.,
        dot: 26.,
        dot_gap: 12.,
        text: 17.,
        header_text: 13.,
        min_width: 250.,
        max_width: 250.,
        check: 16.,
        check_gap: 12.,
        item_lines: true,
        separator: 20.,
    }
} else {
    Metrics {
        item_height: 22.,
        panel_padding: 5.,
        panel_padding_x: 5.,
        item_inset: 9.,
        panel_radius: 6.,
        highlight_radius: 4.,
        dot: 12.,
        dot_gap: 8.,
        text: 13.,
        header_text: 11.,
        min_width: 180.,
        max_width: 10_000.,
        check: 12.,
        check_gap: 4.,
        item_lines: false,
        separator: 11.,
    }
};

/// The menu over the window: a transparent layer that closes it on a click
/// outside, and the menu at its position (kept inside the window, its items
/// scrolling when they are taller than it; on a touch screen inside its
/// safe area, scrolling when it is taller than the room on its side, as
/// iOS's menus do). A searchable menu shows what was typed at its top.
pub fn render(
    state: &ContextMenuState,
    env: &Env,
    viewport: Size<Pixels>,
    cx: &mut Context<WindowView>,
) -> AnyElement {
    let p = *Palette::global(cx);
    let m = &METRICS;
    let rows = state.rows(env);
    let item = state.item.clone();
    let mut panel = div()
        .id("context-menu")
        .flex()
        .flex_col()
        .min_w(px(m.min_width))
        .max_w(px(m.max_width))
        .py(px(m.panel_padding))
        .px(px(m.panel_padding_x))
        .rounded(px(m.panel_radius))
        .overflow_hidden()
        // iOS draws no blur behind it: an opaque panel keeps the text
        // behind from showing through.
        .bg(if m.item_lines {
            p.menu.opacity(1.)
        } else {
            p.menu
        })
        .border_1()
        .border_color(p.menu_border)
        .shadow(vec![
            BoxShadow {
                color: hsla(0., 0., 0., 0.25),
                offset: point(px(0.), px(8.)),
                blur_radius: px(24.),
                spread_radius: px(0.),
                inset: false,
            },
            BoxShadow {
                color: hsla(0., 0., 0., 0.12),
                offset: point(px(0.), px(0.)),
                blur_radius: px(1.),
                spread_radius: px(0.),
                inset: false,
            },
        ])
        .font_family(ui_font())
        .text_size(px(menu_text(m)))
        .line_height(px((menu_text(m) * 1.25).round()))
        .text_color(p.label)
        // Clicks inside do not reach the layer that closes the menu.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation());
    let margin = px(8.);
    let room = if env.touch {
        // The room between the safe area's edge and the menu's anchored
        // edge, a margin apart.
        let s = env.safe_area;
        let downward = matches!(state.corner, gpui::Anchor::TopLeft | gpui::Anchor::TopRight);
        if downward {
            viewport.height - s.bottom - margin - state.at.y
        } else {
            state.at.y - s.top - margin
        }
    } else {
        // The window: the menu moves to fit in it, and scrolls only when
        // it is taller (a long list, such as models).
        viewport.height - margin * 2.
    };
    let filter_row = state.filter.as_ref().map(|f| {
        let (text, color) = if f.is_empty() {
            ("Type to search".to_owned(), p.tertiary)
        } else {
            (f.clone(), p.label)
        };
        div()
            .h(px(m.item_height))
            .px(px(m.item_inset))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(m.check_gap))
            .text_color(color)
            .child(
                Icon::new(IconName::Search)
                    .with_size(px(m.check))
                    .text_color(p.secondary),
            )
            .child(div().flex_1().min_w_0().truncate().child(text))
    });
    let chrome = px(m.panel_padding * 2.)
        + if filter_row.is_some() {
            px(m.item_height)
        } else {
            px(0.)
        };
    let mut list = div()
        .id("context-menu-rows")
        .flex()
        .flex_col()
        .max_h((room - chrome).max(px(m.item_height * 3.)))
        .overflow_y_scroll();
    panel = panel.children(filter_row);
    let has_checks = state
        .entries
        .iter()
        .any(|e| e.checked.is_some() && e.label.is_some())
        || state
            .commands
            .iter()
            .any(|(_, c)| matches!(c, MenuCommand::Select { .. }));
    for (i, row) in rows.into_iter().enumerate() {
        // Rows keep their height: a menu taller than its room scrolls.
        let row_el: AnyElement = match row {
            // iOS: a hairline across the gap, inset as the items.
            Row::Separator if m.item_lines => div()
                .h(px(m.separator))
                .px(px(m.item_inset))
                .flex()
                .items_center()
                .child(div().h(px(0.5)).w_full().bg(p.menu_separator))
                .into_any_element(),
            Row::Separator => div()
                .h(px(m.separator))
                .px(px(m.item_inset))
                .flex()
                .items_center()
                .child(div().h(px(1.)).w_full().bg(p.menu_separator))
                .into_any_element(),
            Row::Header(text) => div()
                .h(px(m.item_height))
                .px(px(m.item_inset))
                .flex()
                .items_center()
                .text_size(px(header_text(m)))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.secondary)
                .child(text)
                .into_any_element(),
            Row::Item {
                label,
                action,
                item: row_item,
                checked,
            } => {
                let on = state.highlighted == Some(i) && action.is_some();
                let mut d = div()
                    .id(SharedString::from(format!("context-menu-item-{i}")))
                    .h(px(m.item_height))
                    .px(px(m.item_inset))
                    .flex()
                    .items_center()
                    .gap(px(m.check_gap))
                    .rounded(px(m.highlight_radius));
                // A menu with checkable items keeps room for the checkmark
                // in front of every item, as the system's menus do.
                if has_checks {
                    let mark = div().w(px(m.check)).flex_none().flex().items_center();
                    d = d.child(if checked {
                        mark.child(
                            Icon::new(IconName::Check)
                                .with_size(px(m.check))
                                .text_color(p.label),
                        )
                    } else {
                        mark
                    });
                }
                // A long label ends in an ellipsis (the panel's width is
                // fixed on iOS).
                d = d.child(div().flex_1().min_w_0().truncate().child(label));
                match action {
                    None => d = d.text_color(p.tertiary),
                    Some(a) => {
                        if on && m.item_lines {
                            // iOS highlights a pressed item in gray.
                            d = d.bg(p.menu_separator);
                        } else if on {
                            d = d.bg(p.accent).text_color(p.on_accent);
                        }
                        let item = row_item.clone();
                        d = d
                            .on_hover(cx.listener(move |v, hovered: &bool, _, cx| {
                                v.highlight_menu_row(i, *hovered, cx)
                            }))
                            .on_click(cx.listener(move |v, _: &ClickEvent, window, cx| {
                                v.close_context_menu(cx);
                                v.run_menu_command(&a, item.as_deref(), window, cx);
                            }));
                    }
                }
                d.test_support().into_any_element()
            }
            Row::Tags { set, action } => {
                let dots = TagColor::ALL.into_iter().map(|c| {
                    let checked = set == Some(c);
                    let mut dot = div()
                        .id(SharedString::from(format!("tag-{}", c.as_str())))
                        .size(px(m.dot))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(p.tag(c))
                        .border_1()
                        .border_color(hsla(0., 0., 0., 0.12))
                        .hover(move |s| s.border_color(p.label.opacity(0.6)));
                    if checked {
                        dot = dot.child(
                            Icon::new(IconName::Check)
                                .with_size(px(m.dot * 0.75))
                                .text_color(hsla(0., 0., 1., 1.)),
                        );
                    }
                    if let Some(a) = &action {
                        let a = a.with_value(c.as_str());
                        let item = item.clone();
                        dot = dot.on_click(cx.listener(move |v, _: &ClickEvent, window, cx| {
                            v.close_context_menu(cx);
                            v.run_action(&a, None, item.as_deref(), window, cx);
                        }));
                    }
                    dot.test_support().into_any_element()
                });
                div()
                    .h(px(m.item_height + 4.))
                    .px(px(m.item_inset))
                    .flex()
                    .items_center()
                    .gap(px(m.dot_gap))
                    .children(dots.collect::<Vec<_>>())
                    .into_any_element()
            }
        };
        list = list.child(div().flex_none().child(row_el));
    }
    let panel = panel.child(list);
    let close = cx.listener(|v, _: &MouseDownEvent, _, cx| v.close_context_menu(cx));
    let close_right = cx.listener(|v, _: &MouseDownEvent, _, cx| v.close_context_menu(cx));
    deferred(
        div()
            .id("context-menu-layer")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            // Nothing under the menu takes the pointer or a scroll (a
            // swipe in a scrolling menu would scroll the list too).
            .occlude()
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Left, close)
            .on_mouse_down(MouseButton::Right, close_right)
            .child(
                anchored()
                    .position(state.at)
                    .anchor(state.corner)
                    .snap_to_window_with_margin(px(4.))
                    .child(panel),
            ),
    )
    .with_priority(2)
    .into_any_element()
}

/// The next selectable row after (or before) `from`, wrapping.
pub fn step(rows: &[Row], from: Option<usize>, down: bool) -> Option<usize> {
    let n = rows.len();
    if n == 0 {
        return None;
    }
    let mut i = from.unwrap_or(if down { n - 1 } else { 0 });
    for _ in 0..n {
        i = if down { (i + 1) % n } else { (i + n - 1) % n };
        if selectable(&rows[i]) {
            return Some(i);
        }
    }
    None
}

/// The items' text size: Body of Dynamic Type on iOS (17 pt at the
/// default setting), 13 pt on the Mac.
/// A section title's size: Footnote of Dynamic Type on iOS (13 pt at the
/// default setting), 11 pt on the Mac.
fn header_text(m: &Metrics) -> f32 {
    #[cfg(target_os = "ios")]
    {
        let _ = m;
        crate::style::dynamic_type::sizes().footnote
    }
    #[cfg(not(target_os = "ios"))]
    {
        m.header_text
    }
}

fn menu_text(m: &Metrics) -> f32 {
    if cfg!(target_os = "ios") {
        crate::style::control_text_size(1.)
    } else {
        m.text
    }
}

#[cfg(test)]
mod tests {
    use super::{ActionProp, MenuCommand, Row, filtered, step};

    fn labels(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|r| match r {
                Row::Item { label, action, .. } if action.is_some() => label.clone(),
                Row::Item { label, .. } => format!("({label})"),
                Row::Header(h) => format!("# {h}"),
                Row::Separator => "-".into(),
                Row::Tags { .. } => "tags".into(),
            })
            .collect()
    }

    /// Typing keeps the items that have the text (any case), under their
    /// headers; nothing left says so.
    #[test]
    fn the_filter_keeps_matching_items_under_their_headers() {
        let rows = vec![
            Row::Header("anthropic".into()),
            item("Claude Opus"),
            item("Claude Haiku"),
            Row::Separator,
            Row::Header("openai".into()),
            item("GPT"),
        ];
        assert_eq!(
            labels(&filtered(rows.clone(), "haiku")),
            ["# anthropic", "Claude Haiku"]
        );
        assert_eq!(
            labels(&filtered(rows.clone(), "p")),
            ["# anthropic", "Claude Opus", "# openai", "GPT"]
        );
        assert_eq!(labels(&filtered(rows, "zz")), ["(No Results)"]);
    }

    fn item(l: &str) -> Row {
        Row::Item {
            label: l.into(),
            action: Some(MenuCommand::Action(ActionProp::parse("x".into()))),
            item: None,
            checked: false,
        }
    }

    #[test]
    fn arrows_skip_separators_and_wrap() {
        let rows = vec![
            item("a"),
            item("b"),
            Row::Separator,
            Row::Tags {
                set: None,
                action: None,
            },
        ];
        assert_eq!(step(&rows, None, true), Some(0));
        assert_eq!(step(&rows, Some(0), true), Some(1));
        assert_eq!(step(&rows, Some(1), true), Some(0));
        assert_eq!(step(&rows, None, false), Some(1));
        assert_eq!(step(&rows, Some(0), false), Some(1));
        assert_eq!(step(&[], None, true), None);
    }
}

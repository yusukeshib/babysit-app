//! The app's menus, a row's context menu (a `pressable`'s `context_menu`)
//! and a `menu_button`'s menu, drawn as a macOS menu: menu material, 6 pt corners, a hairline border and a soft shadow,
//! 13 pt items 22 pt high (at the default text size) whose highlight is a rounded accent band with
//! white text and inset separators.
//!
//! On iOS the same menu takes iOS's sizes (see [`Metrics`]).
//!
//! gpui 0.3 has no native context menu (its platform layer builds only the
//! application and Dock menus), and GPUI Kit's popup menu has its own
//! look (its theme's popover colors, not the system's menu), so the app
//! draws every menu itself.

use std::rc::Rc;

use babysit_app_core::ui::{ActionProp, MenuButtonProps, MenuEntry, Symbol};
use gpui_kit::component::Sizable as _;
use gpui_kit::*;
use serde_json::Value;

use crate::interpret::{Env, symbol_icon};
use crate::style::{Palette, ui_font};
use crate::window::WindowView;

/// An open context menu.
pub struct ContextMenuState {
    /// Where it was opened (window coordinates).
    pub at: Point<Pixels>,
    /// The menu's corner at `at`: top left for a context menu; for a
    /// button's menu on a touch screen, the corner nearest the button.
    pub corner: gpui::Anchor,
    pub entries: Vec<MenuEntry>,
    /// The list item of the row it belongs to.
    pub item: Option<Rc<Value>>,
    /// The highlighted row (pointer or arrow keys).
    pub highlighted: Option<usize>,
    /// The options of a select, in place of `entries`.
    pub commands: Vec<(String, MenuCommand)>,
    /// A searchable menu's filter (what was typed; `None`: not
    /// searchable). While it is not empty, only the items whose label has
    /// it (any case) show, under their group's header.
    pub filter: Option<String>,
    /// The words and symbol of a searchable menu.
    pub search: Search,
    /// It is about a file of the open session: it closes when another
    /// session opens.
    pub of_session: bool,
}

/// What a searchable menu says, and its field's symbol.
#[derive(Clone)]
pub struct Search {
    /// In the empty search field.
    pub placeholder: SharedString,
    /// When no item has what was typed.
    pub no_results: SharedString,
    pub icon: Symbol,
}

impl Default for Search {
    fn default() -> Self {
        Self {
            placeholder: "Type to search".into(),
            no_results: "No Results".into(),
            icon: Symbol::Search,
        }
    }
}

impl Search {
    /// As the `menu_button` says it, what it leaves out as the default.
    pub fn of(p: &MenuButtonProps) -> Self {
        let plain = Self::default();
        Self {
            placeholder: p
                .search_placeholder
                .clone()
                .map_or(plain.placeholder, Into::into),
            no_results: p.no_results.clone().map_or(plain.no_results, Into::into),
            icon: p.search_icon.unwrap_or(plain.icon),
        }
    }
}

/// What a menu item does.
#[derive(Clone)]
pub enum MenuCommand {
    /// A plugin's action, run with the item's list item.
    Action(ActionProp),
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
        /// The menu's item (the entry's action runs with it).
        item: Option<Rc<Value>>,
        /// The symbol of its checkmark, when it is checked.
        checked: Option<Symbol>,
        /// The engine refuses the entry's action now (`$.actions`, see
        /// [`MenuEntry::is_disabled`]): shown dimmed, it runs nothing.
        disabled: bool,
    },
    Header(String),
    Separator,
}

/// The rows of a menu of `entries` for `item`, as [`ContextMenuState::rows`]
/// makes them when it opens (unfiltered).
pub fn entry_rows(entries: &[MenuEntry], item: Option<Rc<Value>>, env: &Env) -> Vec<Row> {
    ContextMenuState {
        at: Point::default(),
        corner: gpui::Anchor::TopLeft,
        entries: entries.to_vec(),
        item,
        highlighted: None,
        commands: Vec::new(),
        filter: None,
        search: Search::default(),
        of_session: false,
    }
    .all_rows(env)
}

impl ContextMenuState {
    /// The rows shown now: hidden entries left out, separators only
    /// between shown rows, a header before each group, and only the items the filter matches.
    pub fn rows(&self, env: &Env) -> Vec<Row> {
        let rows = self.all_rows(env);
        match self.filter.as_deref().filter(|f| !f.is_empty()) {
            Some(f) => filtered(rows, f, &self.search),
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
                checked: matches!(command, MenuCommand::Select { current: true, .. })
                    .then_some(Symbol::Check),
                disabled: false,
            })
            .collect();
        let mut separator = !rows.is_empty();
        // Heads the first of a run of entries of one group.
        let mut group: Option<String> = None;
        let head = |rows: &mut Vec<Row>, group: &mut Option<String>, e: &MenuEntry| {
            let Some(g) = &e.group else {
                return;
            };
            if group.as_ref() != Some(g) {
                if !g.is_empty() {
                    rows.push(Row::Header(g.clone()));
                }
                *group = Some(g.clone());
            }
        };
        for e in &self.entries {
            if e.visible == Some(false) {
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
                rows.push(Row::Header(h.to_owned()));
            } else if let Some(l) = &e.label {
                head(&mut rows, &mut group, e);
                rows.push(Row::Item {
                    label: l.to_owned(),
                    action: e.action.clone().map(MenuCommand::Action),
                    item: self.item.clone(),
                    checked: (e.checked == Some(true))
                        .then(|| e.check_icon.unwrap_or(Symbol::Check)),
                    disabled: e.is_disabled(env.scope()),
                });
            }
        }
        rows
    }
}

/// The items of `rows` whose label has `filter` (any case), each under the
/// header it was under; separators go.
fn filtered(rows: Vec<Row>, filter: &str, search: &Search) -> Vec<Row> {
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
            label: search.no_results.to_string(),
            action: None,
            item: None,
            checked: None,
            disabled: false,
        });
    }
    out
}

/// Whether row `r` can be highlighted (an item with an action the engine
/// does not refuse now).
pub fn selectable(r: &Row) -> bool {
    matches!(
        r,
        Row::Item {
            action: Some(_),
            disabled: false,
            ..
        }
    )
}

/// Sizes of the menu at the default text size: a macOS menu, or on iOS 26 its menus (measured on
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

impl Metrics {
    /// The sizes with the text `scale` times its default size (always 1 on
    /// iOS, whose text follows Dynamic Type): all but the corners and the
    /// widest width grow with it, and the heights never shrink.
    fn at(&self, scale: f32) -> Self {
        let height = |v: f32| (v * scale.max(1.)).round();
        Self {
            item_height: height(self.item_height),
            separator: height(self.separator),
            panel_padding: self.panel_padding * scale,
            panel_padding_x: self.panel_padding_x * scale,
            item_inset: self.item_inset * scale,
            text: self.text * scale,
            header_text: self.header_text * scale,
            min_width: self.min_width * scale,
            check: self.check * scale,
            check_gap: self.check_gap * scale,
            ..*self
        }
    }
}

const METRICS: Metrics = if cfg!(target_os = "ios") {
    Metrics {
        item_height: 42.,
        panel_padding: 9.,
        panel_padding_x: 0.,
        item_inset: 13.,
        panel_radius: 24.,
        highlight_radius: 0.,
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
    let m = &METRICS.at(env.scale);
    let rows = state.rows(env);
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
            (state.search.placeholder.clone(), p.tertiary)
        } else {
            (f.clone().into(), p.label)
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
                symbol_icon(state.search.icon)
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
                disabled,
            } => {
                let action = action.filter(|_| !disabled);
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
                    d = d.child(if let Some(symbol) = checked {
                        mark.child(
                            symbol_icon(symbol)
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
    .with_priority(crate::interpret::priority::MENU)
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

/// A section title's size: Footnote of Dynamic Type on iOS (13 pt at the
/// default setting, as the native iOS menu's), 11 pt on the Mac: the
/// Caption step of the type scale.
fn header_text(m: &Metrics) -> f32 {
    if cfg!(target_os = "ios") {
        crate::style::type_size(crate::style::type_scale::CAPTION)
    } else {
        m.header_text
    }
}

/// The items' text size: the controls' (the Body step: Body of Dynamic
/// Type on iOS, 17 pt at the default setting, as the native menu's
/// items), 13 pt on the Mac at the default text size.
fn menu_text(m: &Metrics) -> f32 {
    if cfg!(target_os = "ios") {
        crate::style::control_text_size(1.)
    } else {
        m.text
    }
}

#[cfg(test)]
mod tests {
    use super::{ActionProp, MenuCommand, Row, Search, filtered, step};

    fn labels(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|r| match r {
                Row::Item { label, action, .. } if action.is_some() => label.clone(),
                Row::Item { label, .. } => format!("({label})"),
                Row::Header(h) => format!("# {h}"),
                Row::Separator => "-".into(),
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
        let said = Search {
            no_results: "Nichts".into(),
            ..Search::default()
        };
        assert_eq!(
            labels(&filtered(rows.clone(), "haiku", &said)),
            ["# anthropic", "Claude Haiku"]
        );
        assert_eq!(
            labels(&filtered(rows.clone(), "p", &said)),
            ["# anthropic", "Claude Opus", "# openai", "GPT"]
        );
        assert_eq!(labels(&filtered(rows, "zz", &said)), ["(Nichts)"]);
    }

    fn item(l: &str) -> Row {
        Row::Item {
            label: l.into(),
            action: Some(MenuCommand::Action(ActionProp::parse("x".into()))),
            item: None,
            checked: None,
            disabled: false,
        }
    }

    #[test]
    fn arrows_skip_separators_and_wrap() {
        let rows = vec![item("a"), item("b"), Row::Separator];
        assert_eq!(step(&rows, None, true), Some(0));
        assert_eq!(step(&rows, Some(0), true), Some(1));
        assert_eq!(step(&rows, Some(1), true), Some(0));
        assert_eq!(step(&rows, None, false), Some(1));
        assert_eq!(step(&rows, Some(0), false), Some(1));
        assert_eq!(step(&[], None, true), None);
    }
}

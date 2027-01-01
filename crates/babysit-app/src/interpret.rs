//! The UI interpreter: turns nodes into GPUI elements.
//!
//! Every concrete look comes from the design system ([`crate::style`]);
//! nodes only name roles.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use babysit_app_core::ui::path::Scope;
use babysit_app_core::ui::script;
use babysit_app_core::ui::{
    ActionProp, Align, ButtonVariant, CollapsibleProps, ContainerProps, Direction, Edge, Justify,
    Length, Mark, MenuButtonProps, Node, NodeKind, Picture, PressStyle, Resizable, ResizeEdge,
    SelectProps, SheetProps, Surface, Symbol, TextStyle, TextareaVariant, Tint, ToastProps,
    ToastStackProps, markdown, select_option,
};
use gpui_kit::base::{SelectableText, TextSelection};
use gpui_kit::component::collapsible::Collapsible;
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::select::Select;
use gpui_kit::component::text::{TextView, TextViewStyle};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::*;
use serde_json::{Value, json};

use crate::style::{
    Palette, RADIUS, ROW_HEIGHT, TITLEBAR_HEIGHT, TextSize, control_text_size, mono_font,
    text_metrics, touch, type_scale, ui_font,
};
use crate::syntax;
use crate::window::{Download, OptionSelect, WindowView, viewer};

/// What is drawn over what, as priorities of deferred elements. The list
/// drawer and the toasts are at 0.
pub(crate) mod priority {
    pub const SHEET: usize = 1;
    pub const LAYER: usize = 2;
    pub const TOASTS_OVER_LAYER: usize = 3;
    pub const MENU: usize = 4;
}

/// A list state and the items it was last synced to.
pub type ListSnapshot = (ListState, Rc<Vec<Value>>);

/// Everything a node needs to render. Cheap to clone.
#[derive(Clone)]
pub struct Env {
    pub data: Rc<Value>,
    /// Live input values (`$.input`), kept apart from `data` so rendering
    /// does not copy the data model.
    pub input: Rc<Value>,
    pub item: Option<Rc<Value>>,
    /// What the keys of the components drawn for items start with: two
    /// sessions shown side by side have the same items.
    pub scope: SharedString,
    /// The views of `session_view` nodes, by node id.
    pub panes: Rc<HashMap<String, Entity<WindowView>>>,
    /// Element-id prefix (per list item).
    pub prefix: SharedString,
    pub view: Option<WeakEntity<WindowView>>,
    pub inputs: Rc<HashMap<String, Entity<TextareaState>>>,
    /// The text fields of textareas in list items, one per list item,
    /// by element id (see [`crate::deck`]'s item inputs).
    pub item_inputs: Rc<HashMap<String, Entity<TextareaState>>>,
    pub selects: Rc<HashMap<String, Entity<OptionSelect>>>,
    /// What the `image_viewer` nodes look like now, by node id.
    pub viewers: Rc<HashMap<String, viewer::Frame>>,
    /// In a `layer`, outside its controls: what takes the mouse or a touch
    /// keeps it from what the layer shows under it (see [`Shield`]).
    pub in_layer: bool,
    pub lists: Rc<HashMap<String, ListSnapshot>>,
    /// Collapsibles the user toggled: element id → open.
    pub expanded: Rc<HashMap<SharedString, bool>>,
    /// The virtual list and index of the item being rendered.
    pub list_item: Option<(SharedString, usize)>,
    /// Inside a selected row of an active window: text is drawn on the
    /// accent color.
    pub on_accent: bool,
    /// Inside a dimmed row: text is drawn in the tertiary color.
    pub dimmed: bool,
    /// The window is the key window (selection uses the accent color).
    pub window_active: bool,
    /// Element id of the pressable the pointer
    /// is over (kept by the view).
    pub hovered: Option<SharedString>,
    /// Inside the hovered container: `hover_only` buttons are shown.
    pub in_hover: bool,
    /// Widths the user gave `resizable` containers, by node id.
    pub widths: Rc<HashMap<String, f32>>,
    /// The window's text size relative to the default (⌘+ / ⌘-).
    pub scale: f32,
    /// A touch screen (`$.view.touch`): controls take touch sizes
    /// ([`crate::style::touch`]) and `hover_only` buttons always show.
    pub touch: bool,
    /// Text here can be selected in place and copied (not inside
    /// pressables, which stay rows to click, and not on a touch screen
    /// while something covers it: UIKit's selection lies over the window).
    pub selectable: bool,
    /// [`Self::selectable`] inside a sheet, which covers the rest.
    pub sheet_selectable: bool,
    /// A page drawn only while it slides away (a compact window's stack
    /// navigation; then `view` is `None`, so nothing in it reacts): its
    /// text fields and selects are stand-ins, as their live states belong
    /// to the page shown.
    pub inert: bool,
    /// Inside a `toast_stack`: toasts are placed by the stack.
    pub in_toast_stack: bool,
    /// Drawing a page: a `toast_stack` is left out, since the window draws
    /// it once over every page and the list (see [`find_toast_stack`]).
    pub in_page: bool,
    /// A touch screen in a compact width (an iPhone): sheets come up from
    /// the bottom edge.
    pub compact: bool,
    /// The window's safe area insets (the status bar, the home indicator
    /// and the keyboard; zero on the Mac): a sheet's backdrop covers them,
    /// and a bottom sheet keeps its content above them.
    pub safe_area: Edges<Pixels>,
    /// The window's width: a `resizable` container leaves its `leave`
    /// for the rest of the window.
    pub window_width: f32,
    /// Inside a collapsible's header: the collapsible's toggle, whose
    /// target node ([`Toggle::target`]) is drawn as a button toggling it.
    pub toggle: Option<Rc<Toggle>>,
    /// The window's clock for `busy` icons (see [`crate::busy`]).
    pub busy: Rc<crate::busy::Ticker>,
    /// Set only in a frame drawn for the control socket's `view` or
    /// `screenshot`: each node drawn is recorded (see [`crate::inspect`]).
    pub record: Option<Rc<crate::inspect::Recorder>>,
    /// The recorded node the nodes drawn here are children of.
    pub record_parent: Option<usize>,
}

/// The toggle of a collapsible being drawn: its chevron and its target (a
/// node of its header) are buttons that open or close it.
pub struct Toggle {
    /// The collapsible's element id (its open state's key in the view).
    key: SharedString,
    open: bool,
    /// The JSON pointer of the target node (the chevron's partner), if any.
    target: Option<String>,
    /// The node id under which the session keeps the toggle (`remember`).
    remember: Option<String>,
}

impl Toggle {
    /// `child` as a button toggling the collapsible, with element id `id`:
    /// a click (not a drag or a double click that selects text) toggles
    /// it.
    fn button(&self, id: SharedString, child: impl IntoElement, env: &Env) -> Stateful<Div> {
        let mut d = div()
            .id(id)
            .flex()
            .flex_row()
            .items_center()
            .min_w_0()
            .cursor_pointer()
            .child(child);
        if let Some(view) = env.view.clone() {
            let key = self.key.clone();
            let open = self.open;
            let remember = self.remember.clone();
            let list_item = env.list_item.clone();
            d = d.on_click(move |e: &ClickEvent, window: &mut Window, cx: &mut App| {
                // A drag (or double click) on the target selects its text.
                if selects_text(e, window, cx) {
                    return;
                }
                let _ = view.update(cx, |v, cx| {
                    v.set_expanded(key.clone(), !open, list_item.clone(), cx);
                    if let Some(node) = &remember {
                        v.remember_collapsible(node.clone(), !open, cx);
                    }
                });
            });
        }
        d
    }

    /// The target `el` (drawn from a node that grows with `grow`) as the
    /// header's toggle button, element id `{key}-toggle-label`. Only the
    /// element's own box is the button: in a column or block it is not
    /// stretched across the header.
    fn label(&self, el: AnyElement, grow: bool, env: &Env) -> AnyElement {
        let mut button = self
            .button(format!("{}-toggle-label", self.key).into(), el, env)
            .test_support();
        let mut slot = div().flex().flex_row().items_center().min_w_0();
        if grow {
            button = button.flex_1();
            slot = slot.flex_1();
        }
        slot.child(button).into_any_element()
    }
}

impl Env {
    pub(crate) fn scope(&self) -> Scope<'_> {
        let s = Scope::new(&self.data).with_input(&self.input);
        match &self.item {
            Some(i) => s.with_item(i),
            None => s,
        }
    }
    pub(crate) fn element_id(&self, id: &str) -> SharedString {
        format!("{}{}", self.prefix, id).into()
    }
    /// `size` points at the window's text size.
    fn size(&self, size: f32) -> Pixels {
        px(size * self.scale)
    }
    /// The height of a control, `size` points at the default text size: it
    /// grows with the text and does not shrink with it.
    fn control(&self, size: f32) -> Pixels {
        px((size * self.scale.max(1.)).round())
    }
    /// A width, gap or padding a node gives. With [`Self::height`], the way
    /// a [`Length`] is drawn.
    fn len(&self, length: Length) -> Pixels {
        px(length.at(self.scale))
    }
    /// A height a node gives.
    fn height(&self, length: Length) -> Pixels {
        px(length.height_at(self.scale))
    }
    /// A click handler running `action` with `item`.
    fn handler_for(
        &self,
        action: &ActionProp,
        item: Option<Rc<Value>>,
    ) -> Option<impl Fn(&ClickEvent, &mut Window, &mut App) + 'static> {
        let view = self.view.clone()?;
        let action = action.clone();
        let list_item = self.list_item.clone();
        Some(move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
            let _ = view.update(cx, |v, cx| {
                if let (ActionProp::Handler(_), Some((list, ix))) = (&action, &list_item) {
                    // Its state may change the row's height.
                    v.remeasure_item(list, *ix);
                }
                v.run_action(&action, None, item.as_deref(), window, cx)
            });
        })
    }
    /// A click handler running `action` with this node's `item`.
    fn on_action(
        &self,
        action: &ActionProp,
    ) -> Option<impl Fn(&ClickEvent, &mut Window, &mut App) + 'static> {
        self.handler_for(action, self.item.clone())
    }
    /// The color of text in role `style` (or `tint`) here.
    fn text_color(&self, style: TextStyle, tint: Option<Tint>, cx: &App) -> Hsla {
        let p = Palette::global(cx);
        if self.on_accent {
            p.on_accent
        } else if let Some(t) = tint {
            p.tint(t)
        } else if self.dimmed && !matches!(style, TextStyle::Error | TextStyle::CodeError) {
            p.tertiary
        } else {
            p.text_color(style)
        }
    }
}

/// Stops a mouse-down from reaching a title-bar area under it (which would
/// start moving the window).
fn keep_mouse_down<E: InteractiveElement>(e: E) -> E {
    e.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

/// An enabled control `d` as one the keyboard reaches on the Mac: a Tab
/// stop, with the accent focus ring while it has focus from the keyboard.
/// GPUI presses a focused element with a click handler on Space or
/// Return. A click does not focus it ([`keep_mouse_down`] stops the
/// mouse-down first), so the composer keeps focus, as macOS buttons do.
/// No Tab stops on a touch screen.
fn keyboard_control(d: Stateful<Div>, touch: bool, cx: &App) -> Stateful<Div> {
    if touch {
        return d;
    }
    let ring = Palette::global(cx).accent.opacity(0.5);
    d.tab_index(0).focus_visible(move |s| {
        s.shadow(vec![BoxShadow {
            color: ring,
            offset: point(px(0.), px(0.)),
            blur_radius: px(0.),
            spread_radius: px(3.),
            inset: false,
        }])
    })
}

/// Opens a row's context menu at a point in the window.
type OpenMenu = Rc<dyn Fn(Point<Pixels>, &mut App)>;

/// Covers a row on a touch screen: a long press that starts on it runs
/// `open` where it started (the row's context menu, as a right click on the
/// Mac). Claiming the press keeps its release from being a tap, so the row's
/// `action` does not run too.
fn long_press_target(open: OpenMenu) -> impl IntoElement {
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            let open = open.clone();
            window.on_mouse_event(move |e: &LongPressEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble
                    || e.phase != TouchPhase::Started
                    || window.default_prevented()
                    || !hitbox.is_hovered(window)
                {
                    return;
                }
                window.prevent_default();
                cx.stop_propagation();
                open(e.start_position, cx);
            });
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// How far the pointer may move between press and release for a click to
/// toggle a block (farther is a drag that selects text).
const CLICK_SLOP: f32 = 4.;

/// Whether `e` was a drag rather than a click, or made a text selection
/// (a drag or a double click on text): such a click does not toggle.
fn selects_text(e: &ClickEvent, window: &mut Window, cx: &mut App) -> bool {
    let dragged = match e {
        ClickEvent::Mouse(m) => {
            let d = m.up.position - m.down.position;
            f32::from(d.x).abs() > CLICK_SLOP || f32::from(d.y).abs() > CLICK_SLOP
        }
        _ => false,
    };
    dragged || TextSelection::has_selection(window, cx)
}

const LAPTOP_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M18 5a2 2 0 0 1 2 2v8.526a2 2 0 0 0 .212.897l1.068 2.127a1 1 0 0 1-.9 1.45H3.62a1 1 0 0 1-.9-1.45l1.068-2.127A2 2 0 0 0 4 15.526V7a2 2 0 0 1 2-2z"/><path d="M20.054 15.987H3.946"/></svg>"#;
const FILTER_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 6h18"/><path d="M7 12h10"/><path d="M10 18h4"/></svg>"#;
/// One fade out and back in of an icon with `pulse`.
const PULSE: std::time::Duration = std::time::Duration::from_millis(1600);

const DOT_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="currentColor"><circle cx="12" cy="12" r="5"/></svg>"#;
const PENCIL_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21.174 6.812a1 1 0 0 0-3.986-3.987L3.842 16.174a2 2 0 0 0-.5.83l-1.321 4.352a.5.5 0 0 0 .623.622l4.353-1.32a2 2 0 0 0 .83-.497z"/><path d="m15 5 4 4"/></svg>"#;
/// Lucide `workflow`: a parent node linked down to a child node.
const SUBAGENT_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect width="8" height="8" x="3" y="3" rx="2"/><path d="M7 11v4a2 2 0 0 0 2 2h4"/><rect width="8" height="8" x="13" y="13" rx="2"/></svg>"#;
/// A filled circle with a checkmark cut out of it.
const CHECK_CIRCLE_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><defs><mask id="m"><rect width="24" height="24" fill="white"/><path d="m7.5 12.3 3 3 6-6.3" fill="none" stroke="black" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"/></mask></defs><circle cx="12" cy="12" r="11" fill="white" mask="url(#m)"/></svg>"#;
/// A filled circle with a downward arrow cut out of it.
const DOWNLOAD_CIRCLE_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><defs><mask id="m"><rect width="24" height="24" fill="white"/><path d="M12 6.5v10M7.5 12.5l4.5 4.5 4.5-4.5" fill="none" stroke="black" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"/></mask></defs><circle cx="12" cy="12" r="11" fill="white" mask="url(#m)"/></svg>"#;
/// A filled circle with an `i` cut out of it.
const INFO_CIRCLE_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><defs><mask id="m"><rect width="24" height="24" fill="white"/><path d="M12 11v6" fill="none" stroke="black" stroke-width="2.4" stroke-linecap="round"/><circle cx="12" cy="7.5" r="1.5" fill="black"/></mask></defs><circle cx="12" cy="12" r="11" fill="white" mask="url(#m)"/></svg>"#;
/// Lucide `loader-circle`: an open arc (the spinner, still).
const LOADER_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12a9 9 0 1 1-6.219-8.56"/></svg>"#;
/// Lucide `x`: the close mark of a toast.
const CLOSE_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round" stroke-linejoin="round"><path d="M18 6 6 18"/><path d="m6 6 12 12"/></svg>"#;
/// Lucide `list`: three dots, each with a line to its right (as SF
/// Symbols' `list.bullet`).
const LIST_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 5h.01"/><path d="M3 12h.01"/><path d="M3 19h.01"/><path d="M8 5h13"/><path d="M8 12h13"/><path d="M8 19h13"/></svg>"#;
/// Lucide `settings`: a gear.
const SETTINGS_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M9.671 4.136a2.34 2.34 0 0 1 4.659 0 2.34 2.34 0 0 0 3.319 1.915 2.34 2.34 0 0 1 2.33 4.033 2.34 2.34 0 0 0 0 3.831 2.34 2.34 0 0 1-2.33 4.033 2.34 2.34 0 0 0-3.319 1.915 2.34 2.34 0 0 1-4.659 0 2.34 2.34 0 0 0-3.32-1.915 2.34 2.34 0 0 1-2.33-4.033 2.34 2.34 0 0 0 0-3.831A2.34 2.34 0 0 1 6.35 6.051a2.34 2.34 0 0 0 3.319-1.915"/><circle cx="12" cy="12" r="3"/></svg>"#;
/// Lucide `minus`.
const MINUS_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12h14"/></svg>"#;
/// Lucide `file-text`.
const FILE_TEXT_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="M10 9H8"/><path d="M16 13H8"/><path d="M16 17H8"/></svg>"#;
/// Lucide `file-pen`.
const FILE_PEN_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12.5 22H18a2 2 0 0 0 2-2V7l-5-5H6a2 2 0 0 0-2 2v9.5"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="M13.378 15.626a1 1 0 1 0-3.004-3.004l-5.01 5.012a2 2 0 0 0-.506.854l-.837 2.87a.5.5 0 0 0 .62.62l2.87-.837a2 2 0 0 0 .854-.506z"/></svg>"#;
/// Lucide `file-plus`.
const FILE_PLUS_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="M9 15h6"/><path d="M12 18v-6"/></svg>"#;
/// Lucide `folder`.
const FOLDER_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"/></svg>"#;
/// Lucide `wrench`.
const TOOL_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.77-3.77a6 6 0 0 1-7.94 7.94l-6.91 6.91a2.12 2.12 0 0 1-3-3l6.91-6.91a6 6 0 0 1 7.94-7.94l-3.76 3.76z"/></svg>"#;
/// Lucide `message-square`.
const MESSAGE_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M22 17a2 2 0 0 1-2 2H6.828a2 2 0 0 0-1.414.586l-2.202 2.202A.71.71 0 0 1 2 21.286V5a2 2 0 0 1 2-2h16a2 2 0 0 1 2 2z"/></svg>"#;
/// Lucide `puzzle`.
const EXTENSION_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M15.39 4.39a1 1 0 0 0 1.68-.474 2.5 2.5 0 1 1 3.014 3.015 1 1 0 0 0-.474 1.68l1.683 1.682a2.414 2.414 0 0 1 0 3.414L19.61 15.39a1 1 0 0 1-1.68-.474 2.5 2.5 0 1 0-3.014 3.015 1 1 0 0 1 .474 1.68l-1.683 1.682a2.414 2.414 0 0 1-3.414 0L8.61 19.61a1 1 0 0 0-1.68.474 2.5 2.5 0 1 1-3.014-3.015 1 1 0 0 0 .474-1.68l-1.683-1.682a2.414 2.414 0 0 1 0-3.414L4.39 8.61a1 1 0 0 1 1.68.474 2.5 2.5 0 1 0 3.014-3.015 1 1 0 0 1-.474-1.68l1.683-1.682a2.414 2.414 0 0 1 3.414 0z"/></svg>"#;
/// Lucide `scroll-text`.
const SUMMARY_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M15 12h-5"/><path d="M15 8h-5"/><path d="M19 17V5a2 2 0 0 0-2-2H4"/><path d="M8 21h12a2 2 0 0 0 2-2v-1a1 1 0 0 0-1-1H11a1 1 0 0 0-1 1v1a2 2 0 1 1-4 0V5a2 2 0 1 0-4 0v2a1 1 0 0 0 1 1h3"/></svg>"#;
/// Lucide `paperclip`.
const PAPERCLIP_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m16 6-8.414 8.586a2 2 0 0 0 2.829 2.829l8.414-8.586a4 4 0 1 0-5.657-5.657l-8.379 8.551a6 6 0 1 0 8.485 8.485l8.379-8.551"/></svg>"#;
const STOP_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="currentColor"><rect x="6" y="6" width="12" height="12" rx="2"/></svg>"#;

pub(crate) fn symbol_icon(s: Symbol) -> Icon {
    match s {
        Symbol::Agent => Icon::new(IconName::Bot),
        Symbol::Subagent => Icon::default().data(SUBAGENT_SVG),
        Symbol::Terminal => Icon::new(IconName::SquareTerminal),
        Symbol::Laptop => Icon::default().data(LAPTOP_SVG),
        Symbol::Globe => Icon::new(IconName::Globe),
        Symbol::Plus => Icon::new(IconName::Plus),
        Symbol::Check => Icon::new(IconName::Check),
        Symbol::Close => Icon::new(IconName::Close),
        Symbol::Minus => Icon::default().data(MINUS_SVG),
        Symbol::Filter => Icon::default().data(FILTER_SVG),
        Symbol::Search => Icon::new(IconName::Search),
        Symbol::ChevronLeft => Icon::new(IconName::ChevronLeft),
        Symbol::ChevronRight => Icon::new(IconName::ChevronRight),
        Symbol::ChevronDown => Icon::new(IconName::ChevronDown),
        Symbol::Stop => Icon::default().data(STOP_SVG),
        Symbol::Warning => Icon::new(IconName::TriangleAlert),
        Symbol::Ellipsis => Icon::new(IconName::Ellipsis),
        Symbol::Dot => Icon::default().data(DOT_SVG),
        Symbol::Pencil => Icon::default().data(PENCIL_SVG),
        Symbol::CheckCircle => Icon::default().data(CHECK_CIRCLE_SVG),
        Symbol::DownloadCircle => Icon::default().data(DOWNLOAD_CIRCLE_SVG),
        Symbol::ArrowUp => Icon::new(IconName::ArrowUp),
        Symbol::ArrowDown => Icon::new(IconName::ArrowDown),
        Symbol::Sidebar => Icon::new(IconName::PanelLeft),
        Symbol::List => Icon::default().data(LIST_SVG),
        Symbol::Settings => Icon::default().data(SETTINGS_SVG),
        Symbol::Info => Icon::default().data(INFO_CIRCLE_SVG),
        Symbol::Spinner => Icon::default().data(LOADER_SVG),
        // Its last step, when drawn as a still symbol.
        Symbol::Busy => Icon::default().data(crate::busy::FRAMES[2]),
        Symbol::FileText => Icon::default().data(FILE_TEXT_SVG),
        Symbol::FilePen => Icon::default().data(FILE_PEN_SVG),
        Symbol::FilePlus => Icon::default().data(FILE_PLUS_SVG),
        Symbol::Folder => Icon::default().data(FOLDER_SVG),
        Symbol::Tool => Icon::default().data(TOOL_SVG),
        Symbol::Message => Icon::default().data(MESSAGE_SVG),
        Symbol::Extension => Icon::default().data(EXTENSION_SVG),
        Symbol::Summary => Icon::default().data(SUMMARY_SVG),
        Symbol::Paperclip => Icon::default().data(PAPERCLIP_SVG),
        Symbol::Svg(svg) => Icon::default().data(svg.as_bytes()),
    }
}

/// The text size of a list row on a touch screen: the Body step (17 pt
/// on iOS at the default setting, as Slack's sidebar rows).
fn list_text_size() -> f32 {
    crate::style::type_size(crate::style::type_scale::BODY)
}

fn icon_el(s: Symbol, color: Hsla, size: f32) -> Icon {
    symbol_icon(s).with_size(px(size)).text_color(color)
}

fn surface(d: Div, s: Option<Surface>, cx: &App) -> Div {
    let Some(s) = s else { return d };
    let p = Palette::global(cx);
    let d = d.bg(p.surface(s));
    match s {
        Surface::Card => d
            .border_1()
            .border_color(p.separator)
            .rounded(px(RADIUS + 2.)),
        Surface::Attention => d.border_1().border_color(p.orange).rounded(px(RADIUS + 2.)),
        Surface::Code | Surface::Band | Surface::AccentBand => d.rounded(px(RADIUS)),
        _ => d,
    }
}

/// The face of a text role: monospaced or the UI font.
fn font_of(mono: bool) -> SharedString {
    if mono { mono_font() } else { ui_font() }
}

fn container(base: Div, props: &ContainerProps, env: &Env, cx: &App) -> Div {
    let p = Palette::global(cx);
    let mut d = base;
    if let Some(g) = props.gap {
        d = d.gap(env.len(g));
    }
    if let Some(v) = props.padding {
        d = d.p(env.len(v));
    }
    if let Some(v) = props.padding_x {
        d = d.px(env.len(v));
    }
    if let Some(v) = props.padding_y {
        d = d.py(env.len(v));
    }
    let fill = props.fill;
    if props.grow || fill {
        d = d.flex_1().min_h_0().min_w_0();
    }
    if props.wrap {
        d = d.flex_wrap();
    }
    if let Some(w) = props.width.filter(|_| !fill) {
        // The user divides the window with a `resizable` one (see
        // [`container_node`]): its width does not follow the text.
        let w = match props.resizable {
            Some(_) => px(w.unscaled()),
            None => env.len(w),
        };
        d = d.w(w).flex_none().min_h_0();
    }
    if let Some(w) = props.min_width {
        d = d.min_w(env.len(w));
    }
    if let Some(h) = props.height {
        d = d.h(env.height(h)).flex_none();
    }
    d = match props.align {
        Some(Align::Start) => d.items_start(),
        Some(Align::Center) => d.items_center(),
        Some(Align::End) => d.items_end(),
        Some(Align::Stretch) | None => d,
    };
    d = match props.justify {
        Some(Justify::Start) => d.justify_start(),
        Some(Justify::Center) => d.justify_center(),
        Some(Justify::End) => d.justify_end(),
        Some(Justify::Between) => d.justify_between(),
        None => d,
    };
    for e in &props.separator {
        d = match e {
            Edge::Top => d.border_t_1(),
            Edge::Bottom => d.border_b_1(),
            Edge::Left => d.border_l_1(),
            Edge::Right => d.border_r_1(),
        };
    }
    if !props.separator.is_empty() {
        d = d.border_color(p.separator);
    }
    d = surface(d, props.surface, cx);
    if props.mono {
        d = d.font_family(mono_font());
    }
    // Laid out, not painted: GPUI paints nothing of a hidden element and
    // registers none of its listeners.
    if props.hidden {
        d = d.invisible();
    }
    if props.overlay {
        d = d.absolute().top_0().left_0().size_full();
    }
    if props.drag {
        d = d.on_mouse_down(MouseButton::Left, |e: &MouseDownEvent, window, cx| {
            // On text, a press selects it instead.
            if TextSelection::is_selectable_at(e.position, window, cx) {
                return;
            }
            if e.click_count == 2 {
                window.titlebar_double_click();
            } else {
                window.start_window_move();
            }
        });
    }
    if let (Some(input), Some(view)) = (&props.drop_files, env.view.clone()) {
        let input = input.clone();
        // Background only: a border would move the contents.
        let highlight = p.accent.opacity(0.1);
        d = d
            .drag_over::<ExternalPaths>(move |s, _, _, _| s.bg(highlight))
            .on_drop(move |paths: &ExternalPaths, window, cx| {
                let _ = view.update(cx, |v, cx| v.drop_paths(&input, paths.paths(), window, cx));
            });
    }
    d
}

/// Width of the drag handle on the edge of a `resizable` container.
const RESIZE_HANDLE: f32 = 6.;

/// The value of an edge drag: the node id of the container.
struct ResizeDrag(String);

/// The value of the drag of a `pressable` with `drag`: its type name, its
/// `drag_item` or list item (`$.drag` where it is dropped) and the item's
/// label, shown under the pointer.
pub struct ItemDrag {
    pub kind: String,
    pub item: Rc<Value>,
    pub label: SharedString,
}

/// What a row's drag shows under the pointer: its label.
struct ItemDragPreview {
    label: SharedString,
}

impl Render for ItemDragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::global(cx);
        let scale = TextSize::global(cx).scale();
        div()
            .px(px(8. * scale))
            .py(px(3. * scale))
            .rounded(px(RADIUS))
            .bg(p.control)
            .border_1()
            .border_color(p.control_border)
            .text_color(p.label)
            .text_size(px(control_text_size(scale)))
            .opacity(0.9)
            .child(self.label.clone())
    }
}

/// What an edge drag shows under the pointer: nothing.
struct NoDragPreview;

impl Render for NoDragPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

/// A `row` or `column` container. A `resizable` one has the user's width
/// (clamped to its limits) and an invisible drag handle on its right edge,
/// above its children. The width is view state, so layout and paint agree.
fn container_node(
    base: Div,
    node: &Node,
    props: &ContainerProps,
    env: &Env,
    cx: &App,
) -> AnyElement {
    let mut d = container(base, props, env, cx);
    let mut handle = None;
    let fill = props.fill;
    if let (Some(limits), Some(default), false) = (props.resizable, props.width, fill) {
        // The user's width stays saved; a narrower window narrows the
        // container only while it is that narrow.
        let width = limits.clamp(
            env.widths
                .get(&node.id)
                .copied()
                .unwrap_or(default.unscaled()),
            env.window_width,
        );
        d = d.w(px(width)).relative();
        handle = env
            .view
            .clone()
            .map(|view| resize_handle(node, width, limits, view, env));
    }
    let measure = props
        .measured
        .then(|| env.view.clone())
        .flatten()
        .map(|view| {
            canvas(
                move |bounds, _, cx| {
                    let width = f32::from(bounds.size.width);
                    let _ = view.update(cx, |v, cx| v.measure_main(width, cx));
                },
                |_, _, _, _| {},
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full()
        });
    let d = if measure.is_some() { d.relative() } else { d };
    let d = d
        .children(children(node, env, cx))
        .children(handle)
        .children(measure);
    // Window tests find containers by node id to compare where they are.
    #[cfg(test)]
    let d = d.id(env.element_id(&node.id)).test_support();
    d.into_any_element()
}

/// A `scroll`: a frame with the node's size, background and separators,
/// which stay in place, around the children and the scrollbar over them.
fn scroll(node: &Node, props: &ContainerProps, env: &Env, cx: &App) -> AnyElement {
    let inner = ContainerProps {
        gap: props.gap,
        padding: props.padding,
        padding_x: props.padding_x,
        padding_y: props.padding_y,
        wrap: props.wrap,
        align: props.align,
        justify: props.justify,
        ..Default::default()
    };
    let outer = ContainerProps {
        gap: None,
        padding: None,
        padding_x: None,
        padding_y: None,
        wrap: false,
        align: None,
        justify: None,
        ..props.clone()
    };
    let id = env.element_id(&node.id);
    container(div().flex().flex_col(), &outer, env, cx)
        .relative()
        .overflow_hidden()
        .child(ScrollArea {
            id,
            area: container(div().flex().flex_col(), &inner, env, cx)
                .children(children(node, env, cx)),
        })
        .into_any_element()
}

/// What a `scroll` scrolls, with its scrollbar. The position is the
/// window's state under the node's element id.
#[derive(IntoElement)]
struct ScrollArea {
    id: SharedString,
    area: Div,
}

impl RenderOnce for ScrollArea {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let handle = window
            .use_keyed_state(
                SharedString::from(format!("{}-scroll", self.id)),
                cx,
                |_, _| ScrollHandle::new(),
            )
            .read(cx)
            .clone();
        let bar = gpui_kit::component::scroll::Scrollbar::vertical(&handle)
            .id(SharedString::from(format!("{}-scrollbar", self.id)));
        div()
            .flex()
            .flex_col()
            .flex_auto()
            .min_h_0()
            .child(
                self.area
                    .id(self.id)
                    .flex_auto()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&handle),
            )
            .child(bar)
    }
}

fn resize_handle(
    node: &Node,
    width: f32,
    limits: Resizable,
    view: WeakEntity<WindowView>,
    env: &Env,
) -> Stateful<Div> {
    let id = node.id.clone();
    let press = {
        let (view, id) = (view.clone(), id.clone());
        move |e: &MouseDownEvent, _: &mut Window, cx: &mut App| {
            // Not a window move or a click on what is under the edge.
            cx.stop_propagation();
            let _ = view.update(cx, |v, _| {
                v.press_resize_edge(id.clone(), e.position.x, width)
            });
        }
    };
    let drag = {
        let (view, id) = (view.clone(), id.clone());
        move |e: &DragMoveEvent<ResizeDrag>, window: &mut Window, cx: &mut App| {
            if e.drag(cx).0 != id {
                return;
            }
            let x = e.event.position.x;
            let window_width = f32::from(window.viewport_size().width);
            let _ = view.update(cx, |v, cx| {
                v.drag_resize_edge(&id, x, limits, window_width, cx)
            });
        }
    };
    let release = move |_: &MouseUpEvent, window: &mut Window, cx: &mut App| {
        let _ = view.update(cx, |v, cx| v.release_resize_edge(window, cx));
    };
    let at_edge = match limits.edge {
        ResizeEdge::Left => div().left_0(),
        ResizeEdge::Right => div().right_0(),
    };
    at_edge
        .id(env.element_id(&format!("{}-resize-edge", node.id)))
        .absolute()
        .top_0()
        .bottom_0()
        .w(px(RESIZE_HANDLE))
        .cursor_col_resize()
        // What is under the edge is not hovered (rows under it do not
        // highlight), but it still scrolls.
        .block_mouse_except_scroll()
        .on_mouse_down(MouseButton::Left, press)
        .on_drag(ResizeDrag(id), |_, _, _, cx| cx.new(|_| NoDragPreview))
        // Called for every move while this edge is dragged, wherever the
        // pointer is.
        .on_drag_move(drag)
        .on_mouse_up(MouseButton::Left, release.clone())
        .on_mouse_up_out(MouseButton::Left, release)
}

/// Makes `d` (a pressable) report the pointer
/// entering and leaving it to the view, and returns the environment for its
/// children, where `hover_only` buttons are shown while it is hovered. The
/// view re-renders on a change, so a button is laid out and painted in the
/// same frame (a hover style that changed layout made GPUI paint an element
/// it had not prepainted).
fn track_hover(d: impl IntoStateful, node: &Node, env: &Env) -> (Stateful<Div>, Env) {
    let id = env.element_id(&node.id);
    let mut inner = env.clone();
    inner.in_hover = env.hovered.as_ref() == Some(&id);
    let mut d = d.into_stateful(id.clone());
    if let Some(view) = env.view.clone() {
        d = d.on_hover(move |hovered: &bool, _window: &mut Window, cx: &mut App| {
            let _ = view.update(cx, |v, cx| v.set_hovered(id.clone(), *hovered, cx));
        });
    }
    (d, inner)
}

/// A div that may already have an element id.
trait IntoStateful {
    fn into_stateful(self, id: SharedString) -> Stateful<Div>;
}

impl IntoStateful for Div {
    fn into_stateful(self, id: SharedString) -> Stateful<Div> {
        self.id(id)
    }
}

impl IntoStateful for Stateful<Div> {
    fn into_stateful(self, _id: SharedString) -> Stateful<Div> {
        self
    }
}

/// The visible children (hidden ones take no space, not even a gap).
fn children(node: &Node, env: &Env, cx: &App) -> Vec<AnyElement> {
    node.children
        .iter()
        .filter(|c| shown_or_recorded(c, env, cx))
        .map(|c| render_node(c, env, cx))
        .collect()
}

/// Whether `node` is shown; while a `view` with hidden nodes is recorded, a hidden
/// node is recorded as such.
fn shown_or_recorded(node: &Node, env: &Env, cx: &App) -> bool {
    let s = node.visible;
    if !s && let Some(rec) = &env.record {
        rec.hidden(node, env, cx);
    }
    s
}

pub(crate) fn pretty_json(v: &Value, max_lines: Option<u32>, more: Option<&str>) -> String {
    let text = serde_json::to_string_pretty(v).unwrap_or_default();
    match max_lines {
        Some(max) => {
            let lines: Vec<&str> = text.lines().collect();
            let max = max as usize;
            if lines.len() > max {
                let more = more
                    .unwrap_or("… ({n} more lines)")
                    .replace("{n}", &(lines.len() - max).to_string());
                format!("{}\n{more}", lines[..max].join("\n"))
            } else {
                text
            }
        }
        None => text,
    }
}

fn raw_json(
    id: SharedString,
    v: &Value,
    max_lines: Option<u32>,
    more: Option<&str>,
    env: &Env,
    cx: &App,
) -> AnyElement {
    let p = Palette::global(cx);
    // The raw record is set a step under code, at the Caption step
    // (monospaced), on every platform.
    let size = crate::style::type_size(crate::style::type_scale::CAPTION);
    let text = pretty_json(v, max_lines, more);
    let d = div()
        .font_family(mono_font())
        .text_size(env.size(size))
        .text_color(p.secondary)
        .bg(p.code)
        .rounded(px(RADIUS))
        .px(env.size(8.))
        .py(env.size(6.));
    if env.selectable {
        d.child(SelectableText::new(id, text)).into_any_element()
    } else {
        d.child(text).into_any_element()
    }
}

/// A `text` node with a `file` (Mac): `d` (the text's styled box) as
/// text that is not selectable and shows it can be pressed: underlined
/// with the pointing hand under the pointer. A click downloads the file
/// and opens it; it is also downloadable from its context menu and by
/// dragging (see [`downloadable`]). With `grow`, an outer box takes the
/// remaining room and only the text is the file, as with a link.
fn file_text(
    id: SharedString,
    text: String,
    file: String,
    d: Div,
    grow: bool,
    view: WeakEntity<WindowView>,
) -> AnyElement {
    let of: DownloadOf = Rc::new(move |v: &WindowView| v.session_file(&file));
    let (click_view, click_of) = (view.clone(), of.clone());
    let el = downloadable(
        d.id(id)
            .min_w_0()
            .cursor_pointer()
            .hover(|s| s.underline())
            .child(text)
            .on_click(move |_, _, cx| {
                // The click is the file's alone.
                cx.stop_propagation();
                let _ = click_view.update(cx, |v, cx| {
                    if let Some(d) = click_of(v) {
                        v.open_download(d, cx);
                    }
                });
            }),
        view,
        of,
    )
    .test_support();
    if grow {
        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_w_0()
            .child(el)
            .into_any_element()
    } else {
        el.into_any_element()
    }
}

/// What an element downloads, asked when it is pressed (the open session
/// may have changed since it was drawn).
pub type DownloadOf = Rc<dyn Fn(&WindowView) -> Option<Download>>;

/// Makes `d` downloadable on the Mac: its context menu is the component
/// `DownloadMenu`'s, and a press dragged out of the window drops the file
/// where it lands. Other clicks still reach `d` and what is under it.
pub fn downloadable(
    d: Stateful<Div>,
    view: WeakEntity<WindowView>,
    of: DownloadOf,
) -> Stateful<Div> {
    if cfg!(not(target_os = "macos")) {
        return d;
    }
    let (menu_view, menu_of) = (view.clone(), of.clone());
    d.on_mouse_down(MouseButton::Right, move |e, _, cx| {
        cx.stop_propagation();
        let _ = menu_view.update(cx, |v, cx| {
            if let Some(d) = menu_of(v) {
                v.open_download_menu(e.position, d, cx);
            }
        });
    })
    .on_mouse_down(MouseButton::Left, move |e, _, cx| {
        let _ = view.update(cx, |v, _| {
            if let Some(d) = of(v) {
                v.press_download(e.position, d);
            }
        });
    })
}

/// The image blocks of a pi content array, each scaled down to the
/// available width and `max_height`. A click on one runs `action`, or opens
/// it.
fn images(
    node: &Node,
    v: &Value,
    max_height: f32,
    action: Option<&ActionProp>,
    env: &Env,
) -> AnyElement {
    let blocks = v.as_array().map(Vec::as_slice).unwrap_or_default();
    div()
        .flex()
        .flex_col()
        .gap(env.size(8.))
        .children(
            blocks
                .iter()
                .filter_map(content_image)
                .enumerate()
                .map(|(i, picture)| {
                    let size = picture.size();
                    let image = viewer::image_of(&picture).expect("made by `ImageCache`");
                    // Only the picture takes clicks: its box is as wide as it
                    // is, not stretched over the pane.
                    let d = div()
                        .id(env.element_id(&format!("{}-{i}", node.id)))
                        .flex_none()
                        .self_start()
                        .max_w_full();
                    let el = img(image).rounded(px(RADIUS));
                    let mut d = match size {
                        // One image pixel per point, scaled down (never up) to
                        // `max_height`; the aspect ratio keeps the height when the
                        // width is limited by the pane.
                        Some((w, h)) if w > 0. && h > 0. => {
                            let scale = (max_height / h).min(1.);
                            d.w(px(w * scale)).aspect_ratio(w / h).child(el.size_full())
                        }
                        _ => d.child(
                            el.max_w_full()
                                .max_h(px(max_height))
                                .object_fit(ObjectFit::ScaleDown),
                        ),
                    };
                    if let Some(view) = env.view.clone() {
                        let dl = picture.clone();
                        d = downloadable(
                            d,
                            view.clone(),
                            Rc::new(move |_| Some(Download::Image(dl.clone()))),
                        );
                        let (action, item) = (action.cloned(), env.item.clone());
                        let list_item = env.list_item.clone();
                        d = d.cursor_pointer().on_click(move |_, window, cx| {
                            let _ = view.update(cx, |v, cx| {
                                if let (Some(ActionProp::Handler(_)), Some((list, ix))) =
                                    (&action, &list_item)
                                {
                                    // Its state may change the row's height.
                                    v.remeasure_item(list, *ix);
                                }
                                let item = item.as_deref();
                                v.press_image(action.as_ref(), &picture, item, window, cx)
                            });
                        });
                    }
                    d.test_support()
                }),
        )
        .into_any_element()
}

/// The image of a pi `{"type": "image", "data", "mimeType"}` block (an
/// `Arc<Image>`, see [`viewer::image_of`]). Images are cached
/// ([`ImageCache`]), so a redraw does not decode them again.
fn content_image(block: &Value) -> Option<Picture> {
    use std::cell::RefCell;

    thread_local! {
        static CACHE: RefCell<ImageCache> = RefCell::new(ImageCache::new(IMAGE_CACHE_LIMIT));
    }

    if block.get("type").and_then(Value::as_str) != Some("image") {
        return None;
    }
    let data = block.get("data").and_then(Value::as_str)?;
    let format = match block.get("mimeType").and_then(Value::as_str)? {
        "image/png" => ImageFormat::Png,
        "image/jpeg" | "image/jpg" => ImageFormat::Jpeg,
        "image/webp" => ImageFormat::Webp,
        "image/gif" => ImageFormat::Gif,
        "image/svg+xml" => ImageFormat::Svg,
        "image/bmp" => ImageFormat::Bmp,
        "image/tiff" => ImageFormat::Tiff,
        _ => return None,
    };
    CACHE.with_borrow_mut(|cache| cache.get(format, data))
}

/// Images kept decoded; past this the least recently drawn goes.
const IMAGE_CACHE_LIMIT: usize = 64;

/// Decoded images by their base64 text. Every frame draws each visible
/// image (up to about 30 frames a second while a transcript streams), and
/// a screenshot's text is megabytes: a lookup hashes only the text's length
/// and its first and last [`ImageCache::SAMPLE`] bytes, then compares the
/// whole text with the cached one, which is much faster than hashing it.
struct ImageCache {
    limit: usize,
    hasher: std::hash::RandomState,
    entries: Vec<CachedImage>,
    /// Counts lookups, for [`CachedImage::used`].
    clock: u64,
}

struct CachedImage {
    fingerprint: u64,
    format: ImageFormat,
    data: String,
    image: Picture,
    /// The lookup that last found it.
    used: u64,
}

impl ImageCache {
    const SAMPLE: usize = 4096;

    fn new(limit: usize) -> Self {
        Self {
            limit,
            hasher: std::hash::RandomState::new(),
            entries: Vec::new(),
            clock: 0,
        }
    }

    fn fingerprint(&self, format: ImageFormat, data: &str) -> u64 {
        use std::hash::BuildHasher as _;
        let bytes = data.as_bytes();
        let head = &bytes[..bytes.len().min(Self::SAMPLE)];
        let tail = &bytes[bytes.len().saturating_sub(Self::SAMPLE)..];
        self.hasher.hash_one((format, bytes.len(), head, tail))
    }

    /// The image of base64 `data` in `format`, decoded once; `None` when
    /// it is not base64.
    fn get(&mut self, format: ImageFormat, data: &str) -> Option<Picture> {
        use base64::Engine as _;
        self.clock += 1;
        let fingerprint = self.fingerprint(format, data);
        if let Some(e) = self
            .entries
            .iter_mut()
            .find(|e| e.fingerprint == fingerprint && e.format == format && e.data == data)
        {
            e.used = self.clock;
            return Some(e.image.clone());
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .ok()?;
        let size = imagesize::blob_size(&bytes)
            .ok()
            .map(|s| (s.width as f32, s.height as f32));
        let data_of = Arc::new(Image::from_bytes(format, bytes));
        let image = Picture::new(format.mime_type(), size, data_of);
        if self.entries.len() >= self.limit
            && let Some(oldest) = (0..self.entries.len()).min_by_key(|&i| self.entries[i].used)
        {
            self.entries.swap_remove(oldest);
        }
        self.entries.push(CachedImage {
            fingerprint,
            format,
            data: data.to_owned(),
            image: image.clone(),
            used: self.clock,
        });
        Some(image)
    }
}

/// A collapsible block: `header(toggle)` always, then `body(open)` (the
/// body while open, a preview or nothing while closed). The chevron before
/// the header (element id `{key}-toggle`) and the header's toggle target
/// (drawn by `header` with [`Toggle::label`]) toggle the open state kept by
/// the view under `key`; the rest of the header (element id `{key}-head`)
/// does not, so it can be read, selected and clicked around safely.
#[allow(clippy::too_many_arguments)]
fn collapsible(
    key: SharedString,
    open: bool,
    target: Option<String>,
    remember: Option<String>,
    props: &babysit_app_core::ui::CollapsibleProps,
    header: impl FnOnce(Rc<Toggle>) -> AnyElement,
    body: impl FnOnce(bool) -> Vec<AnyElement>,
    env: &Env,
    cx: &App,
) -> AnyElement {
    let p = Palette::global(cx);
    let symbol = if open {
        props.open_icon.unwrap_or(Symbol::ChevronDown)
    } else {
        props.closed_icon.unwrap_or(Symbol::ChevronRight)
    };
    let size = 11. * env.scale;
    // The chevron's button, and the indent of the body under it.
    let indent = px(size + 5.);
    let toggle = Rc::new(Toggle {
        key: key.clone(),
        open,
        target,
        remember,
    });
    // The chevron's button spans the header's height and the space up to
    // the header, so it meets a leading target.
    let chevron = toggle
        .button(
            format!("{key}-toggle").into(),
            icon_el(symbol, p.tertiary, size),
            env,
        )
        .flex_none()
        .self_stretch()
        .w(indent)
        .pr(px(4.))
        .test_support();
    let head = div()
        .id(SharedString::from(format!("{key}-head")))
        .flex()
        .flex_row()
        .items_center()
        .min_w_0()
        .child(chevron)
        .child(div().flex_1().min_w_0().child(header(toggle)));
    let mut c = Collapsible::new().open(open).child(head.test_support());
    for b in body(open) {
        let b = div().pl(indent).child(b);
        // Closed, the collapsible hides its content: a preview is a child.
        c = if open { c.content(b) } else { c.child(b) };
    }
    c = c.gap(env.len(props.gap.unwrap_or(Length::Text(4.))));
    if let Some(v) = props.padding {
        c = c.p(env.len(v));
    }
    if let Some(s) = props.surface {
        c = c.bg(p.surface(s)).rounded(px(RADIUS));
        match s {
            Surface::Card => c = c.border_1().border_color(p.separator),
            Surface::Attention => c = c.border_1().border_color(p.orange),
            _ => {}
        }
    }
    c.into_any_element()
}

/// Items no component draws: a collapsed raw-JSON row.
fn unknown_item(item: &Value, env: &Env, cx: &App) -> AnyElement {
    let kind = item.get("kind").and_then(Value::as_str).unwrap_or("item");
    let key = env.element_id("unknown_item");
    let open = env.expanded.get(&key).copied().unwrap_or(false);
    let header = text_with(
        env.element_id("unknown_item-text"),
        format!("{kind} (unknown kind)"),
        TextStyle::CodeTertiary,
        None,
        false,
        true,
        false,
        None,
        None,
        None,
        &[],
        env,
        cx,
    );
    let props = babysit_app_core::ui::CollapsibleProps::default();
    collapsible(
        key,
        open,
        None,
        None,
        &props,
        // The label is the target (as a plugin's leading element).
        |toggle| toggle.label(header, false, env),
        |open| {
            if !open {
                return Vec::new();
            }
            vec![raw_json(
                env.element_id("unknown_item-json"),
                item,
                Some(40),
                None,
                env,
                cx,
            )]
        },
        env,
        cx,
    )
}

/// Element-id fragment for a list item: its `key` (strings without quotes).
pub(crate) fn item_key(item: &Value) -> String {
    match item.get("key") {
        Some(Value::String(s)) => s.clone(),
        Some(k) => k.to_string(),
        None => String::new(),
    }
}

/// A text run: selectable (with element id `id`) where `env` allows it.
fn text_run(id: SharedString, text: String, env: &Env) -> AnyElement {
    if env.selectable {
        SelectableText::new(id, text).into_any_element()
    } else {
        text.into_any_element()
    }
}

/// [`text_run`] with `styles` (byte ranges of `text`, in order and
/// without overlap).
fn highlighted_run(
    id: SharedString,
    text: String,
    styles: Vec<(Range<usize>, HighlightStyle)>,
    env: &Env,
) -> AnyElement {
    if env.selectable {
        SelectableText::new(id, text)
            .highlights(styles)
            .into_any_element()
    } else {
        StyledText::new(text)
            .with_highlights(styles)
            .into_any_element()
    }
}

/// Text `colors` and `backgrounds` (each by byte ranges, in order and
/// without overlap among themselves) as one list of styles for
/// [`highlighted_run`]: cut where either changes.
fn merge_styles(
    colors: &[(Range<usize>, Hsla)],
    backgrounds: &[(Range<usize>, Hsla)],
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut cuts: Vec<usize> = colors
        .iter()
        .chain(backgrounds)
        .flat_map(|(r, _)| [r.start, r.end])
        .collect();
    cuts.sort_unstable();
    cuts.dedup();
    let at = |v: &[(Range<usize>, Hsla)], i: usize| {
        v.iter().find(|(r, _)| r.contains(&i)).map(|(_, c)| *c)
    };
    cuts.windows(2)
        .filter_map(|w| {
            let (color, background) = (at(colors, w[0]), at(backgrounds, w[0]));
            (color.is_some() || background.is_some()).then(|| {
                let style = HighlightStyle {
                    color,
                    background_color: background,
                    ..Default::default()
                };
                (w[0]..w[1], style)
            })
        })
        .collect()
}

/// `styles` (in order and without overlap) with `marks` over them.
fn marked(
    text: &str,
    styles: Vec<(Range<usize>, HighlightStyle)>,
    marks: &[Mark],
    p: &Palette,
) -> Vec<(Range<usize>, HighlightStyle)> {
    // Whole characters of the text.
    let marks: Vec<(Range<usize>, &Mark)> = marks
        .iter()
        .map(|m| {
            let from = text.floor_char_boundary(m.from.saturating_sub(1));
            (from..text.ceil_char_boundary(m.to.min(text.len())), m)
        })
        .filter(|(r, _)| r.start < r.end)
        .collect();
    let mut cuts: Vec<usize> = styles
        .iter()
        .map(|(r, _)| r)
        .chain(marks.iter().map(|(r, _)| r))
        .flat_map(|r| [r.start, r.end])
        .collect();
    cuts.sort_unstable();
    cuts.dedup();
    let mut before = styles.iter().peekable();
    let mut out = Vec::new();
    for w in cuts.windows(2) {
        let at = w[0];
        while before.next_if(|(r, _)| r.end <= at).is_some() {}
        let under = before.peek().filter(|(r, _)| r.contains(&at));
        let mut style = under.map(|(_, s)| *s).unwrap_or_default();
        for (_, m) in marks.iter().filter(|(r, _)| r.contains(&at)) {
            if let Some(t) = m.tint {
                style.color = Some(p.tint(t));
            }
            if let Some(t) = m.background {
                style.background_color = Some(p.tint(t));
            }
            if m.bold {
                style.font_weight = Some(FontWeight::BOLD);
            }
            if m.italic {
                style.font_style = Some(FontStyle::Italic);
            }
        }
        if style != HighlightStyle::default() {
            out.push((at..w[1], style));
        }
    }
    out
}

/// The colors of `roles` (see [`crate::syntax`]).
fn syntax_colors(roles: &[(Range<usize>, syntax::Role)], p: &Palette) -> Vec<(Range<usize>, Hsla)> {
    roles
        .iter()
        .map(|(r, role)| (r.clone(), p.syntax(*role)))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn text_with(
    id: SharedString,
    text: String,
    style: TextStyle,
    tint: Option<Tint>,
    italic: bool,
    truncate: bool,
    grow: bool,
    link: Option<TextLink>,
    file: Option<String>,
    language: Option<String>,
    marks: &[Mark],
    env: &Env,
    cx: &App,
) -> AnyElement {
    let (size, weight, mono) = text_metrics(style);
    let size = size * env.scale;
    let mut d = div()
        .text_size(px(size))
        .line_height(px((size * 1.35).round()))
        .font_weight(weight)
        .text_color(env.text_color(style, tint, cx));
    if style == TextStyle::Diff {
        // One element per line, as GitHub shows a diff: a removed line on
        // a faint red band with a red `-`, an added one on green with a
        // green `+`, the words that changed between a removed line and
        // the added one paired with it on a stronger band; context lines
        // plain. The code takes Xcode's colors in a language syntect knows.
        // A diff too large to highlight (see `crate::syntax`) has neither
        // colors nor changed words: its lines keep only their bands.
        let p = Palette::global(cx);
        let roles = language.as_deref().and_then(|l| syntax::diff(l, &text));
        let words = syntax::word_changes(&text);
        let lines = text.lines().enumerate().map(|(i, l)| {
            let color = if l.starts_with('+') {
                Some(p.green)
            } else if l.starts_with('-') {
                Some(p.red)
            } else {
                None
            };
            // An empty line still takes a line's height.
            let line = if l.is_empty() { " " } else { l };
            let line_id: SharedString = format!("{id}-{i}").into();
            let mut colors = Vec::new();
            if let Some(c) = color {
                colors.push((0..1, c));
            }
            if let Some(r) = roles.as_ref().and_then(|r| r.get(i)) {
                colors.extend(syntax_colors(r, p));
            }
            let emphasis = match (color, words.get(i)) {
                (Some(c), Some(w)) => w.iter().map(|r| (r.clone(), c.opacity(0.3))).collect(),
                _ => Vec::new(),
            };
            let band = color.map_or(transparent_black(), |c| c.opacity(0.12));
            div()
                .px(env.size(4.))
                .rounded(px(2.))
                .bg(band)
                .text_color(if color.is_some() {
                    p.label
                } else {
                    p.secondary
                })
                .child(highlighted_run(
                    line_id,
                    line.to_owned(),
                    merge_styles(&colors, &emphasis),
                    env,
                ))
        });
        return d
            .font_family(mono_font())
            .flex()
            .flex_col()
            .children(lines.collect::<Vec<_>>())
            .into_any_element();
    }
    // The role decides the face, also inside a `mono` container (a
    // dialog's title and message in the transcript are UI text).
    d = d.font_family(font_of(mono));
    if style == TextStyle::Numeric {
        // Tabular (monospaced) digits.
        d = d.font_features(FontFeatures(Arc::new(vec![("tnum".into(), 1)])));
    }
    if italic {
        d = d.italic();
    }
    // One line: the first line of the text, cut at the end.
    let text = if truncate {
        d = d.truncate().min_w_0();
        match text.trim_start().split_once('\n') {
            Some((first, _)) => format!("{first} …"),
            None => text,
        }
    } else {
        text
    };
    if let Some(link) = link {
        return link_text(id, text, link, d, grow, env, cx);
    }
    if let (Some(file), Some(view), true) = (file, &env.view, cfg!(target_os = "macos")) {
        return file_text(id, text, file, d, grow, view.clone());
    }
    if grow {
        d = d.flex_1().min_w_0();
    }
    // Code of a file: in Xcode's colors when syntect knows its language
    // and the text is not too large to highlight (see `crate::syntax`).
    let roles = language
        .as_deref()
        .filter(|_| mono)
        .and_then(|l| syntax::code(l, &text));
    let p = Palette::global(cx);
    let mut colors = Vec::new();
    if let Some(roles) = roles {
        let mut start = 0;
        for (line, line_roles) in text.split('\n').zip(roles.iter()) {
            colors.extend(
                syntax_colors(line_roles, p)
                    .into_iter()
                    .map(|(r, c)| (r.start + start..r.end + start, c)),
            );
            start += line.len() + 1;
        }
    }
    let mut styles = merge_styles(&colors, &[]);
    if !marks.is_empty() {
        styles = marked(&text, styles, marks, p);
    }
    if !styles.is_empty() {
        return d
            .child(highlighted_run(id, text, styles, env))
            .into_any_element();
    }
    d.child(text_run(id, text, env)).into_any_element()
}

type ClickHandler = dyn Fn(&ClickEvent, &mut Window, &mut App);

/// What a click on a `text` node's link does.
enum TextLink {
    /// Opens the URL (see [`open_link`]); it is the tooltip.
    Url(String),
    /// Runs the node's `action`.
    Action(Rc<ClickHandler>),
}

impl TextLink {
    /// The link of text node `p` here: its `url` when it is not empty, else
    /// its `action`.
    fn of(p: &babysit_app_core::ui::TextProps, env: &Env) -> Option<Self> {
        let url = p
            .url
            .as_deref()
            .map(|u| u.to_owned())
            .filter(|u| !u.is_empty());
        match url {
            Some(u) => Some(Self::Url(u)),
            None => {
                let handler = env.on_action(p.action.as_ref()?)?;
                Some(Self::Action(Rc::new(handler)))
            }
        }
    }
}

/// A `text` node with a `url` or an `action`: `d` (the text's styled box)
/// as a link in the accent color, with a URL as its tooltip. A click opens
/// the URL or runs the action and does nothing else. With `grow`, an outer box takes the remaining room
/// and the link is only as wide as its text (cut when the room is too
/// narrow), so a click beside it still reaches what is under it (a
/// collapsible's toggle target toggles).
fn link_text(
    id: SharedString,
    text: String,
    target: TextLink,
    d: Div,
    grow: bool,
    env: &Env,
    cx: &App,
) -> AnyElement {
    let accent = if env.on_accent {
        Palette::global(cx).on_accent
    } else {
        Palette::global(cx).accent
    };
    let view = env.view.clone();
    let mut link = d.id(id).min_w_0().text_color(accent).cursor_pointer();
    if let TextLink::Url(url) = &target {
        let tip = url.clone();
        link = link.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx));
    }
    let link = link
        .on_click(move |e, window, cx| {
            // The click is the link's alone (a collapsible's toggle target
            // under it does not toggle).
            cx.stop_propagation();
            match &target {
                TextLink::Url(url) => open_link(url, view.as_ref(), cx),
                TextLink::Action(run) => run(e, window, cx),
            }
        })
        .child(text)
        .test_support();
    if grow {
        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_w_0()
            .child(link)
            .into_any_element()
    } else {
        link.into_any_element()
    }
}

/// A round accent button with a symbol (an iOS composer's send button):
/// 24 pt drawn (30 on a touch screen) in a target of at least 44 pt there.
#[allow(clippy::too_many_arguments)]
fn round_button(
    id: SharedString,
    icon: Option<Symbol>,
    tooltip: Option<String>,
    disabled: bool,
    on_click: Option<impl Fn(&ClickEvent, &mut Window, &mut App) + 'static>,
    fg: Hsla,
    env: &Env,
    cx: &App,
) -> Stateful<Div> {
    let p = Palette::global(cx);
    let touch = env.touch;
    let (drawn, target, icon_size) = if touch {
        (px(30.), px(touch::TARGET), 18.)
    } else {
        (env.control(24.), env.control(24.), 14. * env.scale)
    };
    let mut disc = div()
        .size(drawn)
        .rounded_full()
        .bg(p.accent)
        .flex()
        .items_center()
        .justify_center();
    if let Some(s) = icon {
        disc = disc.child(icon_el(s, fg, icon_size));
    }
    let mut d = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(target)
        .child(disc);
    if disabled {
        d = d.opacity(0.4);
    } else {
        d = d.active(|s| s.opacity(0.6));
        if let Some(h) = on_click {
            d = keyboard_control(d.cursor_pointer().on_click(h), touch, cx);
        }
    }
    // No hover on a touch screen: a tap would leave the tooltip up.
    if let Some(t) = tooltip.filter(|_| !touch) {
        d = d.tooltip(move |window, cx| Tooltip::new(t.clone()).build(window, cx));
    }
    keep_mouse_down(d)
}

/// A round button that floats over content
/// ([`ButtonVariant::Floating`]): 32 pt, 40 on a touch screen. Not a Tab
/// stop, unlike the other buttons.
fn floating_button(
    id: SharedString,
    icon: Option<Symbol>,
    tooltip: Option<String>,
    disabled: bool,
    on_click: Option<impl Fn(&ClickEvent, &mut Window, &mut App) + 'static>,
    env: &Env,
    cx: &App,
) -> Stateful<Div> {
    let p = Palette::global(cx);
    let touch = env.touch;
    let (size, icon_size) = if touch {
        (px(40.), 18.)
    } else {
        (env.control(32.), 14.4 * env.scale)
    };
    let mut d = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(size)
        .rounded_full()
        .bg(p.window)
        .border_1()
        .border_color(p.separator)
        .shadow_md()
        .children(icon.map(|s| icon_el(s, p.secondary, icon_size)));
    if disabled {
        d = d.opacity(0.4);
    } else if let Some(h) = on_click {
        d = d.cursor_pointer().on_click(move |e, window, cx| {
            cx.stop_propagation();
            h(e, window, cx);
        });
    }
    // No hover on a touch screen: a tap would leave the tooltip up.
    if let Some(t) = tooltip.filter(|_| !touch) {
        d = d.tooltip(move |window, cx| Tooltip::new(t.clone()).build(window, cx));
    }
    keep_mouse_down(d)
}

/// A round button over an image (see [`ButtonVariant::Overlay`]): 28 pt,
/// on a touch screen 30 pt in a 44 pt target.
fn overlay_button(
    id: SharedString,
    icon: Option<Symbol>,
    tooltip: Option<String>,
    disabled: bool,
    on_click: Option<impl Fn(&ClickEvent, &mut Window, &mut App) + 'static>,
    env: &Env,
    cx: &App,
) -> Stateful<Div> {
    let p = Palette::global(cx);
    let touch = env.touch;
    let center = |d: Div| d.flex().flex_none().items_center().justify_center();
    let (target, disc, fg, icon_size) = if touch {
        let disc = div().size(px(30.)).bg(hsla(0., 0., 0.2, 0.75));
        (px(touch::TARGET), disc, white(), 14.)
    } else {
        let size = env.control(28.);
        let disc = div().size(size).bg(p.window).shadow_sm();
        let disc = disc.border_1().border_color(p.separator);
        (size, disc, p.secondary, 14. * env.scale)
    };
    let disc = center(disc.rounded_full()).children(icon.map(|s| icon_el(s, fg, icon_size)));
    let mut d = center(div().size(target)).id(id).child(disc);
    if disabled {
        d = d.opacity(0.4);
    } else if let Some(h) = on_click {
        d = keyboard_control(d.cursor_pointer().on_click(h), touch, cx);
    }
    if let Some(t) = tooltip.filter(|_| !touch) {
        d = d.tooltip(move |window, cx| Tooltip::new(t.clone()).build(window, cx));
    }
    keep_mouse_down(d)
}

/// A macOS push / borderless button.
#[allow(clippy::too_many_arguments)]
fn button(
    id: SharedString,
    label: Option<String>,
    icon: Option<Symbol>,
    tooltip: Option<String>,
    variant: ButtonVariant,
    disabled: bool,
    on_click: Option<impl Fn(&ClickEvent, &mut Window, &mut App) + 'static>,
    env: &Env,
    cx: &App,
) -> Stateful<Div> {
    if variant == ButtonVariant::Overlay {
        return overlay_button(id, icon, tooltip, disabled, on_click, env, cx);
    }
    let touch = env.touch;
    let p = Palette::global(cx);
    let (fg, bg, border) = match variant {
        ButtonVariant::Default => (p.on_accent, Some(p.accent), None),
        ButtonVariant::Bordered => (p.label, Some(p.control), Some(p.control_border)),
        ButtonVariant::Destructive => (p.red, Some(p.control), Some(p.control_border)),
        ButtonVariant::Borderless => (p.secondary, None, None),
        ButtonVariant::Tinted => (p.accent, None, None),
        ButtonVariant::Plain => (p.label, None, None),
        ButtonVariant::Round | ButtonVariant::Overlay => (p.on_accent, Some(p.accent), None),
        ButtonVariant::Floating => {
            return floating_button(id, icon, tooltip, disabled, on_click, env, cx);
        }
    };
    let icon_only = label.is_none();
    if variant == ButtonVariant::Round {
        return round_button(id, icon, tooltip, disabled, on_click, fg, env, cx);
    }
    // A touch screen: a 44 pt target for an icon, a taller button with a
    // label (Apple's Human Interface Guidelines).
    let (height, icon_size, text_size) = match (touch, icon_only) {
        (true, true) => (px(touch::TARGET), touch::ICON, 0.),
        (true, false) => (px(touch::BUTTON_HEIGHT), touch::ICON, control_text_size(1.)),
        (false, true) => (env.control(24.), 14. * env.scale, 13. * env.scale),
        (false, false) => (env.control(22.), 14. * env.scale, 13. * env.scale),
    };
    let mut d = div()
        .id(id)
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(env.size(4.))
        .h(height)
        .rounded(px(if touch { 8. } else { RADIUS - 1. }))
        .text_size(px(text_size))
        .text_color(fg);
    d = match (touch, icon_only) {
        (true, true) => d.w(px(touch::TARGET)),
        // A bar button: text only, its target as tall as the bar.
        (true, false) if matches!(variant, ButtonVariant::Tinted | ButtonVariant::Plain) => {
            d.h(px(touch::TARGET)).px(px(8.))
        }
        // A sheet's confirming button (iOS 26): a 42 pt capsule, its
        // label semibold, black on the accent in dark mode as the
        // system's.
        (true, false) if variant == ButtonVariant::Default => {
            let dark = p.window.l < 0.5;
            let d = d
                .h(px(42.))
                .px(px(14.))
                .rounded_full()
                .font_weight(FontWeight::SEMIBOLD);
            if dark { d.text_color(gpui::black()) } else { d }
        }
        (true, false) => d.px(px(16.)).min_w(px(64.)).font_weight(FontWeight::MEDIUM),
        (false, true) => d.w(env.control(26.)),
        (false, false) => d.px(env.size(10.)).min_w(env.size(64.)),
    };
    if let Some(bg) = bg {
        d = d.bg(bg).shadow_xs();
    }
    if let Some(b) = border {
        d = d.border_1().border_color(b);
    }
    if let Some(s) = icon {
        let color = if variant == ButtonVariant::Borderless {
            p.secondary
        } else {
            fg
        };
        // An iOS bar button's symbol is larger than a row's.
        let size = if touch && variant == ButtonVariant::Tinted {
            touch::BAR_ICON
        } else {
            icon_size
        };
        d = d.child(icon_el(s, color, size));
    }
    if let Some(l) = label {
        d = d.child(l);
    }
    if disabled {
        d = d.opacity(0.4);
    } else {
        let hover = p.hover;
        d = match variant {
            ButtonVariant::Borderless if !touch => d.hover(move |s| s.bg(hover)),
            ButtonVariant::Borderless | ButtonVariant::Tinted | ButtonVariant::Plain => {
                d.active(|s| s.opacity(0.4))
            }
            _ => d.active(|s| s.opacity(0.85)),
        };
        if let Some(h) = on_click {
            d = keyboard_control(d.cursor_pointer().on_click(h), touch, cx);
        }
    }
    // No hover on a touch screen: a tap would leave the tooltip up.
    if let Some(t) = tooltip.filter(|_| !touch) {
        d = d.tooltip(move |window, cx| Tooltip::new(t.clone()).build(window, cx));
    }
    keep_mouse_down(d)
}

/// Lucide `chevrons-up-down`: a pop-up button's mark (SF Symbols'
/// `chevron.up.chevron.down`).
const CHEVRONS_UP_DOWN_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m7 15 5 5 5-5"/><path d="m7 9 5-5 5 5"/></svg>"#;

/// A `select` on a touch screen: an iOS pop-up button in a grouped row
/// (Calendar's Repeat): its `placeholder` as the label, the chosen
/// option's label and the up/down mark on the trailing side; a tap opens
/// the app's own menu of the options, the chosen one checked. Without a
/// `placeholder` the select's label is a node beside it (the Settings
/// sheet's fonts), so the row is the field alone: the chosen option's
/// label starts at its leading edge, as a field's text and the Mac's
/// pop-up do, with the mark still trailing.
fn popup_row(
    node: &Node,
    p: &SelectProps,
    state: &Entity<crate::window::OptionSelect>,
    env: &Env,
    cx: &App,
) -> AnyElement {
    let pal = Palette::global(cx);
    // The chosen option's label, as the window's options have it.
    let value = state
        .read(cx)
        .selected_value()
        .and_then(|chosen| {
            let options = p.options.eval(env.scope()).as_array()?;
            options.iter().find_map(|o| {
                let (value, label) = select_option(o);
                (value == *chosen).then_some(label)
            })
        })
        .unwrap_or_default();
    let size = control_text_size(1.);
    // Labeled: the label takes the room and the value sits at the
    // trailing side in the secondary color. Unlabeled: the value is the
    // row's content and takes the room itself; an empty label there would
    // push it to the trailing edge.
    let (label, value) = match p.placeholder.clone() {
        Some(label) => (
            Some(div().flex_1().min_w_0().text_color(pal.label).child(label)),
            div().text_color(pal.secondary).truncate().child(value),
        ),
        None => (
            None,
            div()
                .flex_1()
                .min_w_0()
                .text_color(pal.label)
                .truncate()
                .child(value),
        ),
    };
    let mut row = div()
        .id(env.element_id(&node.id))
        .relative()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .h(px(48.))
        .px(px(16.))
        .rounded(px(26.))
        .bg(pal.sheet_row)
        .font_family(ui_font())
        .text_size(px(size))
        .children(label)
        .child(value)
        .child(
            p.icon
                .map_or_else(|| Icon::default().data(CHEVRONS_UP_DOWN_SVG), symbol_icon)
                .with_size(px(15.))
                .text_color(pal.secondary),
        );
    if p.grow {
        row = row.flex_1().min_w_0();
    }
    let Some(view) = env.view.clone() else {
        return row.into_any_element();
    };
    let bounds = Rc::new(Cell::new(None::<Bounds<Pixels>>));
    let painted = bounds.clone();
    let id = node.id.clone();
    row.child(
        canvas(move |b, _, _| painted.set(Some(b)), |_, _, _, _| {})
            .absolute()
            .size_full(),
    )
    // Menus open on mouse down, as the system's do.
    .on_mouse_down(MouseButton::Left, move |e, window, cx| {
        cx.stop_propagation();
        let b = bounds
            .get()
            .unwrap_or_else(|| Bounds::new(e.position, Size::default()));
        // As iOS 26 opens a pop-up button's menu (Calendar's Repeat): over
        // the row, its trailing edge 30 pt in from the row's, 7 pt in from
        // the row's edge on the side it grows from, toward the side with
        // more room.
        let below = window.viewport_size().height - b.bottom() >= b.top();
        let x = b.right() - px(30.);
        let (at, corner) = if below {
            (point(x, b.top() + px(7.)), Anchor::TopRight)
        } else {
            (point(x, b.bottom() - px(7.)), Anchor::BottomRight)
        };
        let id = id.clone();
        let _ = view.update(cx, |v, cx| v.open_select_menu(at, corner, &id, cx));
    })
    .into_any_element()
}

/// A button that opens a menu: the app's own menu (see [`crate::menu`]),
/// the one a row's context menu is, so both look the same.
fn menu_button(node: &Node, p: &MenuButtonProps, env: &Env, cx: &App) -> AnyElement {
    let pal = Palette::global(cx);
    let active = p.active;
    let color = if active { pal.accent } else { pal.secondary };
    let touch = env.touch;
    let b = if let Some(text) = &p.text {
        // Text in its role, one line cut at the end, a fill on hover (a
        // touch screen has no hover: the text is the target, padded).
        let style = p.style.unwrap_or(TextStyle::Caption);
        let (size, weight, mono) = text_metrics(style);
        let size = size * env.scale;
        let mut b = div()
            .id(env.element_id(&node.id))
            .flex()
            .flex_row()
            .items_center()
            .min_w_0()
            .overflow_hidden()
            .px(env.size(4.))
            .rounded(px(RADIUS - 1.))
            .whitespace_nowrap()
            .text_size(px(size))
            .line_height(px((size * 1.35).round()))
            .font_weight(weight)
            .font_family(font_of(mono))
            .text_color(if active {
                pal.accent
            } else {
                env.text_color(style, None, cx)
            })
            .hover(move |s| s.bg(pal.hover))
            .child(div().min_w_0().truncate().child(text.to_owned()));
        if style == TextStyle::Numeric {
            b = b.font_features(FontFeatures(Arc::new(vec![("tnum".into(), 1)])));
        }
        if touch {
            b = b.py(px(6.));
        }
        if let Some(t) = p.tooltip.as_ref().filter(|_| !touch) {
            let t = t.to_owned();
            b = b.tooltip(move |window, cx| Tooltip::new(t.clone()).build(window, cx));
        }
        b
    } else if touch {
        // A 44 pt button in tint.
        let b = button(
            env.element_id(&node.id),
            None,
            p.icon,
            None,
            ButtonVariant::Tinted,
            false,
            None::<fn(&ClickEvent, &mut Window, &mut App)>,
            env,
            cx,
        );
        if active { b.text_color(color) } else { b }
    } else {
        // A borderless toolbar button: its symbol in secondary (in accent
        // while the menu's choice is not the default), a fill on hover.
        let mut b = div()
            .id(env.element_id(&node.id))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .w(env.control(26.))
            .h(env.control(24.))
            .rounded(px(RADIUS - 1.))
            .hover(move |s| s.bg(pal.hover));
        if let Some(icon) = p.icon {
            b = b.child(icon_el(icon, color, 14. * env.scale));
        }
        if let Some(t) = &p.tooltip {
            let t = t.to_owned();
            b = b.tooltip(move |window, cx| Tooltip::new(t.clone()).build(window, cx));
        }
        b
    };
    let Some(view) = env.view.clone() else {
        return keep_mouse_down(b).into_any_element();
    };
    // The button's bounds (window coordinates), taken as it is painted, to
    // open the menu against its edges.
    let bounds = Rc::new(Cell::new(None::<Bounds<Pixels>>));
    let painted = bounds.clone();
    let entries = p.items.clone();
    let item = env.item.clone();
    let upward = p.upward;
    // Typing filters a searchable menu on the Mac (no keyboard on a touch
    // screen).
    let search = (p.searchable && !touch).then(|| crate::menu::Search::of(p));
    // Space or Return on the focused button opens the menu under it, as
    // a press does (a mouse press opens it on mouse down, below).
    let keyboard = {
        let (bounds, entries, item, view, search) = (
            bounds.clone(),
            entries.clone(),
            item.clone(),
            view.clone(),
            search.clone(),
        );
        move |e: &ClickEvent, window: &mut Window, cx: &mut App| {
            if !e.is_keyboard() {
                return;
            }
            let Some(b) = bounds.get() else { return };
            let (at, corner) = menu_placement(b, window.viewport_size(), upward, touch);
            let (entries, item) = (entries.clone(), item.clone());
            let _ = view.update(cx, |v, cx| {
                v.open_menu_at(at, corner, entries, item, cx);
                v.set_menu_searchable(search.clone(), cx);
            });
        }
    };
    let b = keyboard_control(b.on_click(keyboard), touch, cx);
    let b = b
        .relative()
        .child(
            canvas(move |b, _, _| painted.set(Some(b)), |_, _, _, _| {})
                .absolute()
                .size_full(),
        )
        // Menus open on mouse down, as the system's do.
        .on_mouse_down(MouseButton::Left, move |e, window, cx| {
            cx.stop_propagation();
            let b = bounds
                .get()
                .unwrap_or_else(|| Bounds::new(e.position, Size::default()));
            let (at, corner) = menu_placement(b, window.viewport_size(), upward, touch);
            let (entries, item) = (entries.clone(), item.clone());
            let _ = view.update(cx, |v, cx| {
                v.open_menu_at(at, corner, entries, item, cx);
                v.set_menu_searchable(search.clone(), cx);
            });
        });
    b.into_any_element()
}

/// Where a menu button's menu opens: the point and the menu's corner at it.
///
/// On the Mac, a pull-down menu: under the button (over it when `upward`),
/// its leading edge at the button's, a little apart. On a touch screen, an
/// iOS pull-down menu, aligned with the button: below it (above it when
/// `upward` or in the lower half of the window), its trailing edge at the
/// button's in the right half.
pub(crate) fn menu_placement(
    button: Bounds<Pixels>,
    window: Size<Pixels>,
    upward: bool,
    touch: bool,
) -> (Point<Pixels>, Anchor) {
    if !touch {
        let gap = px(4.);
        return if upward {
            (point(button.left(), button.top() - gap), Anchor::BottomLeft)
        } else {
            (point(button.left(), button.bottom() + gap), Anchor::TopLeft)
        };
    }
    let center = button.center();
    let right = center.x > window.width / 2.;
    let below = !upward && center.y < window.height / 2.;
    let x = if right { button.right() } else { button.left() };
    let y = if below { button.bottom() } else { button.top() };
    let corner = match (below, right) {
        (true, false) => Anchor::TopLeft,
        (true, true) => Anchor::TopRight,
        (false, false) => Anchor::BottomLeft,
        (false, true) => Anchor::BottomRight,
    };
    (point(x, y), corner)
}

/// A `spans` node: one line of runs, cut at the end, with the node's
/// `separator` (tertiary) between them; runs with a `url` are links in the
/// link (accent) color.
fn spans(node: &Node, p: &babysit_app_core::ui::SpansProps, env: &Env, cx: &App) -> AnyElement {
    let style = p.style.unwrap_or(TextStyle::Caption);
    let (size, weight, mono) = text_metrics(style);
    let size = size * env.scale;
    let pal = Palette::global(cx);
    let runs = p
        .value
        .eval(env.scope())
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut d = div()
        .flex()
        .flex_row()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_size(px(size))
        .line_height(px((size * 1.35).round()))
        .font_weight(weight)
        .text_color(env.text_color(style, None, cx))
        .font_family(font_of(mono));
    if style == TextStyle::Numeric {
        d = d.font_features(FontFeatures(Arc::new(vec![("tnum".into(), 1)])));
    }
    if p.grow {
        d = d.flex_1();
    }
    // Keeps the line's height while it has no runs.
    d = d.child(div().w(px(0.)).child("\u{200b}"));
    let mut first = true;
    for (i, run) in runs.iter().enumerate() {
        let Some(text) = run.get("text").and_then(Value::as_str) else {
            continue;
        };
        if let Some(sep) = p.separator.as_deref().filter(|_| !first) {
            d = d.child(
                div()
                    .flex_none()
                    .text_color(pal.tertiary)
                    .child(SharedString::from(sep.to_owned())),
            );
        }
        first = false;
        let tint = run
            .get("tint")
            .and_then(|t| serde_json::from_value::<Tint>(t.clone()).ok());
        let mut s = div().flex_none().child(SharedString::from(text.to_owned()));
        if let Some(t) = tint {
            s = s.text_color(pal.tint(t));
        } else if run.get("quiet").and_then(Value::as_bool) == Some(true) {
            s = s.text_color(pal.tertiary);
        }
        match run.get("url").and_then(Value::as_str) {
            Some(url) if !url.is_empty() => {
                let url = url.to_owned();
                let view = env.view.clone();
                d = d.child(
                    s.id(SharedString::from(format!(
                        "{}-{}-{i}",
                        env.element_id(&node.id),
                        "run"
                    )))
                    .text_color(pal.accent)
                    .cursor_pointer()
                    .on_click(move |_, _, cx| {
                        // The click is the link's alone (a collapsible's
                        // toggle target under it does not toggle).
                        cx.stop_propagation();
                        open_link(&url, view.as_ref(), cx);
                    })
                    .test_support(),
                );
            }
            _ => d = d.child(s),
        }
    }
    d.into_any_element()
}

/// Opens a link of a `link` or `spans` node: a `babysit://open` URL opens
/// its session in this window, its `local` host meaning the host of the
/// open session, whose view shows it (see [`WindowView::open_link`]); any
/// other URL is opened by the system. A file path (see
/// [`link::file_path`]) is a file on the open session's host: it downloads
/// and opens as a file a tool names does.
fn open_link(url: &str, view: Option<&WeakEntity<WindowView>>, cx: &mut App) {
    use babysit_app_core::link::{self, Link, LinkError};
    if let Some(path) = link::file_path(url) {
        let Some(view) = view else {
            return eprintln!("babysit-app: not opening {url}: no session to read it from");
        };
        let _ = view.update(cx, |v, cx| {
            if let Some(d) = v.session_file(&path) {
                v.open_download(d, cx);
            }
        });
        return;
    }
    if !link::is_openable(url) {
        return eprintln!(
            "babysit-app: not opening {url}: only http, https and babysit links open"
        );
    }
    match (link::parse(url), view) {
        (Ok(Link::Open(session)), Some(view)) => {
            let _ = view.update(cx, |v, cx| v.open_link(session, true, cx));
        }
        (Ok(Link::Plugins), Some(view)) => {
            let _ = view.update(cx, |v, cx| v.mend_plugins(cx));
        }
        // A web link (or a babysit link without a window to show it in).
        (Ok(_), None) | (Err(LinkError::Scheme(_)), _) => cx.open_url(url),
        (Err(e), _) => eprintln!("babysit-app: ignoring URL {url}: {e}"),
    }
}

/// The source a `markdown` node gives its view: nothing in it is left out
/// (`markdown::literal_markup`), and with `breaks` line breaks stay. Kept per
/// text, as finding what to escape parses it and a node is built every frame.
fn markdown_source(text: String, breaks: bool) -> SharedString {
    const KEPT: usize = 256;
    type Sources = HashMap<(String, bool), SharedString>;
    thread_local! {
        static SOURCES: RefCell<Sources> = RefCell::default();
    }
    SOURCES.with_borrow_mut(|sources| {
        let key = (text, breaks);
        if let Some(source) = sources.get(&key) {
            return source.clone();
        }
        let literal = markdown::literal_markup(&key.0);
        let source: SharedString = if breaks {
            markdown::hard_breaks(&literal).into()
        } else {
            literal.into_owned().into()
        };
        if sources.len() >= KEPT {
            sources.clear();
        }
        sources.insert(key, source.clone());
        source
    })
}

/// Whether a click on a markdown link opens it, as GPUI Kit's default
/// handler decides: a left or middle click, a key press, or a tap that is
/// not a long press (a right click is the context menu's).
fn opens_link(event: &gpui::ClickEvent) -> bool {
    match event {
        gpui::ClickEvent::Mouse(click) => {
            matches!(
                click.up.button,
                gpui::MouseButton::Left | gpui::MouseButton::Middle
            )
        }
        gpui::ClickEvent::Keyboard(_) => true,
        gpui::ClickEvent::Touch(click) => !click.long_press,
    }
}

fn sheet(node: &Node, p: &SheetProps, env: &Env, cx: &App) -> AnyElement {
    if env.touch && env.compact {
        return bottom_sheet(node, p, env, cx);
    }
    let pal = Palette::global(cx);
    let mut backdrop = sheet_backdrop(node, p, env, cx)
        .items_center()
        // A narrow window keeps the sheet inside it.
        .px(px(12.));
    // A sheet taller than the window scrolls inside it (many hidden
    // hosts in Settings, say) instead of running off its bottom.
    backdrop = backdrop
        .pt(env.safe_area.top)
        .pb(env.safe_area.bottom + px(12.));
    let card = div()
        .id(env.element_id(&format!("{}-card", node.id)))
        .mt(px(TITLEBAR_HEIGHT))
        .w(env.len(p.width.unwrap_or(Length::Text(440.))))
        .max_w(relative(1.))
        .flex_shrink_1()
        .min_h_0()
        .flex()
        .flex_col();
    // iOS (an iPad's form sheet): the sheet's own bar (Cancel, title,
    // action) is its top edge; an elevated grouped background, as the
    // system's sheets have.
    let card = if env.touch {
        card.pt(px(2.))
            .px(px(16.))
            .pb(px(20.))
            .bg(pal.card)
            .rounded(px(12.))
    } else {
        card.p(env.size(20.)).bg(pal.window).rounded(px(10.))
    };
    let card = card
        .border_1()
        .border_color(pal.separator)
        .shadow_lg()
        // Clicks inside the sheet do not dismiss it.
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(sheet_content(node, p, env, cx));
    // Over the session list drawer (priority 0), under layers and menus.
    deferred(keep_mouse_down(backdrop.child(card)))
        .with_priority(priority::SHEET)
        .into_any_element()
}

/// A sheet's dimmed backdrop over the whole window, the safe area too
/// (it runs the sheet's `dismiss` when clicked).
fn sheet_backdrop(node: &Node, p: &SheetProps, env: &Env, cx: &App) -> Stateful<Div> {
    let pal = Palette::global(cx);
    let s = env.safe_area;
    let mut backdrop = div()
        .id(env.element_id(&node.id))
        .absolute()
        .top(-s.top)
        .bottom(-s.bottom)
        .left(-s.left)
        .right(-s.right)
        .flex()
        .flex_col()
        .bg(pal.backdrop);
    if let Some(a) = &p.dismiss
        && let Some(h) = env.on_action(a)
    {
        backdrop = backdrop.on_click(h);
    }
    backdrop
}

/// An iPhone sheet's geometry, as iOS 26 draws a sheet at its medium
/// detent (measured on an iPhone 17 Pro): it floats 9 pt from the sides
/// and the bottom of the screen, its top corners 28 pt and its bottom ones
/// 47 pt (concentric with the screen's), at least about half the screen
/// high (its top at 47.6 %), a 36 × 5 pt grabber 5 pt below its top.
mod bottom {
    pub const INSET: f32 = 9.;
    pub const TOP_RADIUS: f32 = 28.;
    pub const BOTTOM_RADIUS: f32 = 47.;
    pub const MIN_HEIGHT: f32 = 0.514;
    pub const GRABBER: (f32, f32) = (36., 5.);
    pub const GRABBER_TOP: f32 = 5.;
    /// A swipe down this far (or the sheet's height / 4) dismisses it.
    pub const DISMISS_DRAG: f32 = 100.;
}

/// A swipe down on an iPhone sheet: where it started and how far it has
/// gone (the sheet follows it). One at a time: one sheet shows at once.
#[derive(Default)]
struct SheetDrag(Option<(Pixels, Pixels)>);

impl gpui::Global for SheetDrag {}

/// The scroll position of the sheet shown (one shows at once): a swipe
/// down dismisses an iPhone sheet only from the top of its content, as
/// iOS's does; elsewhere it scrolls back.
pub(crate) fn sheet_scroll() -> ScrollHandle {
    thread_local! {
        static SCROLL: ScrollHandle = ScrollHandle::new();
    }
    SCROLL.with(Clone::clone)
}

/// A sheet's children, one under the other, scrolling when they are
/// taller than the room the sheet has.
fn sheet_content(node: &Node, p: &SheetProps, env: &Env, cx: &App) -> AnyElement {
    let env = Env {
        selectable: env.sheet_selectable,
        ..env.clone()
    };
    let d = div()
        .id(env.element_id(&format!("{}-content", node.id)))
        .flex()
        .flex_col()
        .flex_shrink_1()
        .min_h_0()
        .gap(env.len(p.gap.unwrap_or(Length::Text(12.))))
        .overflow_y_scroll()
        .track_scroll(&sheet_scroll())
        .children(children(node, &env, cx));
    // Window tests find it to check that it fits the window.
    #[cfg(test)]
    let d = d.test_support();
    d.into_any_element()
}

fn sheet_drag_offset(cx: &App) -> Pixels {
    cx.try_global::<SheetDrag>()
        .and_then(|d| d.0)
        .map(|(_, dy)| dy.max(px(0.)))
        .unwrap_or(px(0.))
}

/// An iPhone's sheet (iOS's at its medium detent, see [`bottom`]): it
/// comes up from the bottom edge (300 ms, ease-out; at once with reduced
/// motion) and floats over the dimmed window, its grabber on top, its
/// content above the keyboard. A swipe down dismisses it (its `dismiss`).
fn bottom_sheet(node: &Node, p: &SheetProps, env: &Env, cx: &App) -> AnyElement {
    let pal = Palette::global(cx);
    let s = env.safe_area;
    let inset = px(bottom::INSET);
    // The keyboard (the safe area's bottom beyond the home indicator's)
    // pushes the sheet up.
    let lift = if s.bottom > px(40.) { s.bottom } else { px(0.) };
    let dismiss = p.dismiss.as_ref().and_then(|a| env.on_action(a));
    let dismiss = dismiss.map(Rc::new);
    let mut backdrop = sheet_backdrop(node, p, env, cx)
        .justify_end()
        // Taller than the screen, it stops under the status bar and its
        // content scrolls.
        .pt(s.top + inset)
        .pl(s.left.max(inset))
        .pr(s.right.max(inset))
        .pb(lift + inset)
        // The swipe follows the finger anywhere and ends where it lifts.
        .on_mouse_move(|e, window, cx| {
            if let Some(SheetDrag(Some((start, _)))) = cx.try_global::<SheetDrag>() {
                let start = *start;
                cx.set_global(SheetDrag(Some((start, e.position.y - start))));
                window.refresh();
            }
        });
    let end = move |e: &MouseUpEvent, window: &mut Window, cx: &mut App| {
        let Some(SheetDrag(Some((_, dy)))) = cx.try_global::<SheetDrag>() else {
            return;
        };
        let dy = *dy;
        cx.set_global(SheetDrag(None));
        window.refresh();
        if dy > px(bottom::DISMISS_DRAG)
            && let Some(d) = &dismiss
        {
            d(&ClickEvent::default(), window, cx);
        }
        let _ = e;
    };
    backdrop = backdrop
        .on_mouse_up(MouseButton::Left, end.clone())
        .on_mouse_up_out(MouseButton::Left, end);
    let grabber = div()
        .absolute()
        .top(px(bottom::GRABBER_TOP))
        .left_0()
        .right_0()
        .flex()
        .justify_center()
        .child(
            div()
                .w(px(bottom::GRABBER.0))
                .h(px(bottom::GRABBER.1))
                .rounded_full()
                .bg(pal.tertiary),
        );
    let card = div()
        .id(env.element_id(&format!("{}-card", node.id)))
        .relative()
        .w_full()
        .min_h(relative(bottom::MIN_HEIGHT))
        .flex_shrink_1()
        .flex()
        .flex_col()
        .pt(px(13.))
        .px(px(16.))
        .pb(px(24.))
        .bg(pal.sheet)
        .rounded_t(px(bottom::TOP_RADIUS))
        .rounded_b(px(bottom::BOTTOM_RADIUS))
        .shadow_lg()
        .top(sheet_drag_offset(cx))
        .on_mouse_down(MouseButton::Left, |e, _, cx| {
            // Scrolled down, a swipe down scrolls back instead.
            if sheet_scroll().offset().y < px(-0.5) {
                return;
            }
            cx.set_global(SheetDrag(Some((e.position.y, px(0.)))));
        })
        // Clicks inside the sheet do not dismiss it.
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(grabber)
        .child(sheet_content(node, p, env, cx));
    let card = if cx.reduce_motion() {
        card.into_any_element()
    } else {
        card.with_animation(
            env.element_id(&format!("{}-rise", node.id)),
            Animation::new(std::time::Duration::from_millis(300)).with_easing(ease_out_quint()),
            |card, t| card.mt(px((1. - t) * 600.)).mb(px((t - 1.) * 600.)),
        )
        .into_any_element()
    };
    // Over the session list drawer (priority 0), under layers and menus.
    deferred(keep_mouse_down(backdrop.child(card)))
        .with_priority(priority::SHEET)
        .into_any_element()
}

/// How far below the top of its parent a toast floats: under the title
/// bar, over the content.
const TOAST_TOP: f32 = TITLEBAR_HEIGHT + 10.;

/// The layout's `toast_stack`, if it has one (`ui check` allows it only
/// outside any other stack). The window draws it once over everything it
/// shows (each page, the pages a push or a pop moves, the list), not in
/// the pages, so its toasts stay put while they move.
pub fn find_toast_stack(node: &Node) -> Option<&Node> {
    if matches!(node.kind, NodeKind::ToastStack(_)) {
        return Some(node);
    }
    node.children.iter().find_map(find_toast_stack)
}

/// What a select's menu says when no option has what was typed.
fn select_empty(words: String, cx: &App) -> Div {
    div()
        .flex()
        .justify_center()
        .py_6()
        .text_color(Palette::global(cx).tertiary)
        .child(words)
}

/// A `toast_stack`: its toasts one under the other, floating at the top
/// center of its parent (absolutely placed, so it takes no room).
fn toast_stack(node: &Node, p: &ToastStackProps, env: &Env, cx: &App) -> AnyElement {
    let mut inner = env.clone();
    inner.in_toast_stack = true;
    div()
        .absolute()
        .top(px(TOAST_TOP))
        .left_0()
        .right_0()
        .flex()
        .flex_col()
        .items_center()
        .gap(env.len(p.gap.unwrap_or(Length::Text(8.))))
        .px(px(16.))
        .children(children(node, &inner, cx))
        .into_any_element()
}

/// A `toast`: a pill on the toast material floating at the top center of
/// its parent (absolutely placed, so it takes no room), its children in a
/// row, then a round close button running `dismiss`. In a `toast_stack` it
/// is placed by the stack instead, and tells the window while the pointer
/// is on it (an info toast's time does not run meanwhile).
fn toast(node: &Node, p: &ToastProps, env: &Env, cx: &App) -> AnyElement {
    let pal = *Palette::global(cx);
    let mut pill = div()
        .id(env.element_id(&node.id))
        .flex()
        .flex_row()
        .items_center()
        .gap(env.len(p.gap.unwrap_or(Length::Text(10.))))
        .min_w_0()
        .max_w(env.len(p.max_width.unwrap_or(Length::Text(560.))))
        .min_h(env.control(36.))
        .pl(env.size(10.))
        .pr(env.size(if p.dismiss.is_some() { 8. } else { 16. }))
        .py(env.size(6.))
        // A capsule on one line (its minimum height); wrapped onto more
        // lines on a narrow screen, a rounded rectangle.
        .rounded(env.control(36.) / 2.)
        .bg(pal.toast)
        .border_1()
        .border_color(pal.toast_border)
        .shadow_lg()
        // The content under it gets neither clicks nor hover.
        .occlude()
        .children(children(node, env, cx));
    if let Some(a) = &p.dismiss {
        let label: SharedString = p
            .close_label
            .clone()
            .map_or_else(|| "Close".into(), Into::into);
        let mut close = div()
            .id(env.element_id(&format!("{}-dismiss", node.id)))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .size(env.control(20.))
            .rounded_full()
            .bg(pal.quaternary)
            .hover(move |s| s.bg(pal.tertiary))
            .child(
                p.close_icon
                    .map_or_else(|| Icon::default().data(CLOSE_SVG), symbol_icon)
                    .with_size(env.size(9.))
                    .text_color(pal.label),
            )
            .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx));
        if let Some(h) = env.on_action(a) {
            close = close.cursor_pointer().on_click(h);
        }
        // Observed, so in-process drivers and tests can find it by id.
        pill = pill.child(close.test_support());
    }
    if env.in_toast_stack {
        // Its timer pauses while the pointer is on it.
        let key = p.key.as_ref().map(|k| k.to_owned());
        if let (Some(key), Some(view)) = (key, env.view.clone()) {
            pill = pill.on_hover(move |hovered: &bool, _window: &mut Window, cx: &mut App| {
                let _ = view.update(cx, |v, cx| v.set_toast_hovered(&key, *hovered, cx));
            });
        }
        // A row as wide as the stack that centers the pill: the pill
        // shrinks to it (its text wraps) on a screen narrower than its
        // maximum width, rather than running off both edges.
        return div()
            .w_full()
            .flex()
            .flex_row()
            .justify_center()
            .child(keep_mouse_down(pill).test_support())
            .into_any_element();
    }
    // A full-width strip that centers the pill; only the pill takes clicks.
    div()
        .absolute()
        .top(px(TOAST_TOP))
        .left_0()
        .right_0()
        .flex()
        .flex_row()
        .justify_center()
        .px(px(16.))
        .child(keep_mouse_down(pill).test_support())
        .into_any_element()
}

/// An element as it is, over which nothing beneath gets the mouse or a
/// touch that starts on it: a control over the image of a `layer`. It lays
/// out as its child.
struct Shield(AnyElement);

impl Element for Shield {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.0.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        // Before the child's own, which are over it.
        window.insert_hitbox(bounds, HitboxBehavior::BlockMouse);
        self.0.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.0.paint(window, cx);
    }
}

/// Whether `node` takes clicks, touches or scrolls itself.
fn takes_input(node: &Node) -> bool {
    match &node.kind {
        NodeKind::Button(_)
        | NodeKind::MenuButton(_)
        | NodeKind::Pressable(_)
        | NodeKind::Textarea(_)
        | NodeKind::Select(_)
        | NodeKind::Collapsible(_)
        | NodeKind::Scroll(_)
        | NodeKind::VirtualList(_)
        | NodeKind::Images(_)
        | NodeKind::Markdown(_)
        | NodeKind::Spans(_)
        | NodeKind::SessionView(_) => true,
        NodeKind::Text(p) => p.url.is_some() || p.action.is_some() || p.file.is_some(),
        _ => false,
    }
}

/// A `layer` of the layout, over the window (see `LayerProps`).
pub(crate) fn layer(node: &Node, env: &Env, cx: &App) -> AnyElement {
    match env.record.clone() {
        Some(rec) => rec.node(node, env, cx, draw_layer),
        None => draw_layer(node, env, cx),
    }
}

fn draw_layer(node: &Node, env: &Env, cx: &App) -> AnyElement {
    let NodeKind::Layer(p) = &node.kind else {
        return Empty.into_any_element();
    };
    let (background, children) = node.children.split_at(usize::from(p.background));
    // Its darkness and its controls fade with an image dragged away.
    let (mut backdrop, mut progress) = (1f32, 0f32);
    each_viewer(node, &mut |id| {
        if let Some(f) = env.viewers.get(id) {
            backdrop = backdrop.min(f.backdrop);
            progress = progress.max(f.progress);
        }
    });
    let mut inner = env.clone();
    inner.in_layer = true;
    let s = env.safe_area;
    let view = env.view.clone();
    // The layer keeps the mouse from the window's own listener, which
    // drags a pressed image out.
    let drags = canvas(
        |_, _, _| (),
        move |_, (), window, _| {
            window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble
                    && e.pressed_button == Some(MouseButton::Left)
                    && let Some(view) = &view
                {
                    let _ = view.update(cx, |v, _| v.drag_download(e.position, window));
                }
            });
        },
    );
    let mut d = div()
        .id(env.element_id(&node.id))
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .overflow_hidden()
        .bg(hsla(0., 0., 0., p.dim * backdrop))
        .occlude()
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .on_pinch(|_, _, cx| cx.stop_propagation())
        .on_scroll(|_, _, cx| cx.stop_propagation())
        .child(drags.absolute().size_0())
        .children(background.iter().map(|b| {
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .flex_col()
                .child(render_node(b, &inner, cx))
        }))
        .child(
            div()
                .absolute()
                .top(s.top)
                .bottom(s.bottom)
                .left(s.left)
                .right(s.right)
                .flex()
                .flex_col()
                .opacity(1. - progress)
                .children(children.iter().map(|c| render_node(c, &inner, cx))),
        );
    if p.dismiss_outside
        && let Some(h) = p.dismiss.as_ref().and_then(|a| env.on_action(a))
    {
        d = d.on_click(h);
    }
    deferred(d.test_support())
        .with_priority(priority::LAYER)
        .into_any_element()
}

/// Calls `f` with the id of each `image_viewer` shown in `node`.
fn each_viewer(node: &Node, f: &mut impl FnMut(&str)) {
    if !node.visible {
        return;
    }
    if let NodeKind::ImageViewer(_) = node.kind {
        f(&node.id);
    }
    for c in &node.children {
        each_viewer(c, f);
    }
}

pub fn render_node(node: &Node, env: &Env, cx: &App) -> AnyElement {
    // Drawn over the window, once, by the window (see [`layer`]).
    if let NodeKind::Layer(_) = node.kind {
        return if env.item.is_some() && node.visible {
            unsupported("layer", "not in a list row", cx)
        } else {
            Empty.into_any_element()
        };
    }
    if let Some(rec) = env.record.clone() {
        return rec.node(node, env, cx, draw_node);
    }
    draw_node(node, env, cx)
}

fn draw_node(node: &Node, env: &Env, cx: &App) -> AnyElement {
    if !node.visible {
        return div().into_any_element();
    }
    if env.in_layer && takes_input(node) {
        let mut inner = env.clone();
        inner.in_layer = false;
        return Shield(draw_node(node, &inner, cx)).into_any_element();
    }
    // A collapsible's toggle target: drawn as a button (its content not,
    // so nothing inside it is a target again).
    if let Some(toggle) = env
        .toggle
        .as_ref()
        .filter(|t| t.target.as_deref() == Some(node.pointer.as_str()))
    {
        let toggle = toggle.clone();
        let mut inner = env.clone();
        inner.toggle = None;
        let el = render_shown(node, &inner, cx);
        return toggle.label(el, grows(node), env);
    }
    render_shown(node, env, cx)
}

/// Whether collapsible `node` is open.
pub(crate) fn collapsible_open(node: &Node, p: &CollapsibleProps, env: &Env) -> bool {
    let key = env.element_id(&node.id);
    // One the session keeps (`remember`, in the layout): its toggle as
    // saved, unless toggled here since.
    let remember = (p.remember && env.list_item.is_none()).then(|| node.id.clone());
    env.expanded
        .get(&key)
        .copied()
        .or_else(|| {
            remember
                .as_ref()
                .and_then(|id| env.data["session"]["collapsibles"][id.as_str()].as_bool())
        })
        // A phone screen is too small for transcript blocks open by
        // default (an edit's diff): on a touch screen every block in a
        // list starts closed and opens on a tap. One in the layout (the
        // running children, closed on a touch screen too) follows `open`.
        .unwrap_or_else(|| !(env.touch && env.list_item.is_some()) && p.open == Some(true))
}

/// Whether `node` takes the remaining room of its row or column.
fn grows(node: &Node) -> bool {
    match &node.kind {
        NodeKind::Row(p) | NodeKind::Column(p) => p.grow || p.fill,
        NodeKind::Text(p) => p.grow,
        NodeKind::Spans(p) => p.grow,
        _ => false,
    }
}

/// A shown node.
fn render_shown(node: &Node, env: &Env, cx: &App) -> AnyElement {
    let pal = Palette::global(cx);
    match &node.kind {
        NodeKind::Row(p) | NodeKind::Column(p) => {
            let base = match node.kind {
                NodeKind::Row(_) => div().flex().flex_row(),
                _ => div().flex().flex_col(),
            };
            container_node(base, node, p, env, cx)
        }
        NodeKind::Scroll(p) => scroll(node, p, env, cx),
        NodeKind::Sheet(p) => sheet(node, p, env, cx),
        NodeKind::Toast(p) => toast(node, p, env, cx),
        NodeKind::ToastStack(_) if env.in_page => Empty.into_any_element(),
        NodeKind::ToastStack(p) => toast_stack(node, p, env, cx),
        NodeKind::Pressable(p) => {
            let style = p.style.unwrap_or(PressStyle::Row);
            let selected = p.selected;
            let dimmed = p.dimmed;
            let levels = p.level.map_or(1., |l| 1. + l as f32);
            let padding_x = env.len(p.padding_x.unwrap_or(Length::Text(8.)));
            let mut d = match p.direction {
                Some(Direction::Column) => div().flex().flex_col(),
                Some(Direction::Row) | None => div().flex().flex_row().items_center(),
            }
            .id(env.element_id(&node.id))
            // The gap and indent scale with the text, as the icons do: a
            // row indented by its section's chevron and gap stays aligned
            // with the section's name at any text size.
            .gap(env.len(p.gap.unwrap_or(Length::Text(6.))))
            .px(padding_x)
            .pl(padding_x + p.indent.map_or(px(0.), |i| env.len(i) * levels))
            .min_w_0()
            .rounded(px(RADIUS));
            d = match p.align {
                Some(Align::Start) => d.items_start(),
                Some(Align::Center) => d.items_center(),
                Some(Align::End) => d.items_end(),
                Some(Align::Stretch) | None => d,
            };
            d = match p.justify {
                Some(Justify::Between) => d.justify_between(),
                Some(Justify::Center) => d.justify_center(),
                Some(Justify::End) => d.justify_end(),
                Some(Justify::Start) | None => d,
            };
            let compact = p.compact == Some(true);
            if style == PressStyle::Row || p.direction != Some(Direction::Column) {
                // Taller with larger text (rows are never shorter than at
                // the default size), and a touch target on a touch screen.
                let height = if env.touch && !compact {
                    px(touch::ROW_HEIGHT)
                } else {
                    env.control(ROW_HEIGHT)
                };
                d = d.h(height);
            }
            if env.touch {
                // An iOS list row: Body text (the transcript's size),
                // gray while pressed.
                let pressed = pal.hover;
                if !compact {
                    d = d.text_size(px(list_text_size()));
                }
                d = d.active(move |s| s.bg(pressed));
            }
            let (mut d, mut inner) = track_hover(d, node, env);
            inner.dimmed = dimmed;
            // A row is clicked, not selected from.
            inner.selectable = false;
            // The open session's row is highlighted on every platform: on
            // an iPhone the list is a drawer over the session, so it shows
            // where you are.
            if style == PressStyle::Row && selected {
                if env.window_active {
                    d = d.bg(pal.accent);
                    inner.on_accent = true;
                } else {
                    d = d.bg(pal.inactive_selection);
                }
            }
            if let Some(handler) = p.action.as_ref().and_then(|a| env.on_action(a)) {
                d = d.on_click(move |e: &ClickEvent, window: &mut Window, cx: &mut App| {
                    // The first click runs `action`; the further clicks
                    // of a double (or triple) click run nothing.
                    if e.click_count() <= 1 {
                        handler(e, window, cx);
                    }
                });
            }
            // A right click, or a long press on a touch screen, opens the
            // row's context menu (see `menu.rs`).
            let mut long_press = None;
            if let (Some(entries), Some(view)) = (&p.context_menu, env.view.clone()) {
                let entries = entries.clone();
                let item = env.item.clone();
                let open: OpenMenu = Rc::new(move |at, cx| {
                    let (entries, item) = (entries.clone(), item.clone());
                    let _ = view.update(cx, |v, cx| v.open_context_menu(at, entries, item, cx));
                });
                if env.touch {
                    long_press = Some(long_press_target(open.clone()));
                }
                d = d.on_mouse_down(MouseButton::Right, move |e, _, cx| {
                    cx.stop_propagation();
                    open(e.position, cx);
                });
            }
            // Dragging it onto another (with the mouse: on a touch screen
            // a press scrolls the list, and the context menu offers the
            // same).
            if !env.touch {
                let item = env.item.clone();
                if let Some(kind) = p.drag.as_ref().filter(|k| !k.trim().is_empty()) {
                    let own = p.drag_item.clone().map(Rc::new);
                    let dragged = own.or_else(|| item.clone()).unwrap_or_default();
                    let label: SharedString = dragged
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned()
                        .into();
                    let drag = ItemDrag {
                        kind: kind.trim().to_owned(),
                        item: dragged,
                        label,
                    };
                    d = d.on_drag(drag, |drag, _, _, cx| {
                        let label = drag.label.clone();
                        cx.new(|_| ItemDragPreview { label })
                    });
                }
                if let (false, Some(view)) = (p.drop.is_empty(), env.view.clone()) {
                    let targets: Rc<Vec<_>> = Rc::new(
                        p.drop
                            .iter()
                            .map(|t| (t.accepts.trim().to_owned(), t.action.clone()))
                            .collect(),
                    );
                    let highlight = pal.accent.opacity(0.18);
                    let accepts = targets.clone();
                    let can = targets.clone();
                    d = d
                        .drag_over::<ItemDrag>(move |s, drag, _, _| {
                            if accepts.iter().any(|(k, _)| *k == drag.kind) {
                                s.bg(highlight)
                            } else {
                                s
                            }
                        })
                        .can_drop(move |drag, _, _| {
                            drag.downcast_ref::<ItemDrag>()
                                .is_some_and(|d| can.iter().any(|(k, _)| *k == d.kind))
                        })
                        .on_drop(move |drag: &ItemDrag, window, cx| {
                            let Some((_, action)) = targets.iter().find(|(k, _)| *k == drag.kind)
                            else {
                                return;
                            };
                            let _ = view.update(cx, |v, cx| {
                                v.run_action_with_drag(
                                    action,
                                    None,
                                    item.as_deref(),
                                    Some(&drag.item),
                                    window,
                                    cx,
                                )
                            });
                        });
                }
            }
            // Observed, so in-process drivers and tests can find it by id.
            keep_mouse_down(d)
                .children(children(node, &inner, cx))
                .children(long_press)
                .test_support()
                .into_any_element()
        }
        NodeKind::Text(p) => text_with(
            env.element_id(&format!("{}-text", node.id)),
            p.text.clone(),
            p.style.unwrap_or(TextStyle::Body),
            p.tint,
            p.italic,
            p.truncate,
            p.grow,
            TextLink::of(p, env),
            p.file
                .as_deref()
                .map(|f| f.to_owned())
                .filter(|f| !f.trim().is_empty()),
            p.language
                .as_deref()
                .map(|l| l.to_owned())
                .filter(|l| !l.trim().is_empty()),
            &p.marks,
            env,
            cx,
        ),
        NodeKind::Icon(p) => {
            let style = p.style.unwrap_or(TextStyle::Secondary);
            let (size, _, _) = text_metrics(style);
            let color = env.text_color(style, p.tint, cx);
            let size = (size + 2.) * env.scale;
            let d = div().flex_none().flex().items_center();
            let symbol = p
                .value
                .as_deref()
                .and_then(|v| Symbol::from_name(v.to_owned().trim()))
                .unwrap_or(p.symbol);
            if symbol == Symbol::Spinner {
                // Turning, as an activity indicator does.
                d.child(
                    gpui_kit::component::spinner::Spinner::new()
                        .icon(symbol_icon(Symbol::Spinner))
                        .color(color)
                        .with_size(px(size)),
                )
                .into_any_element()
            } else if symbol == Symbol::Busy || !p.frames.is_empty() {
                // One, two, then three dots, or its own frames, stepped by
                // the window's clock; drawing it asks for the redraw at the
                // next step.
                let step = env.busy.step(cx.background_executor().now());
                let (icon, dots) = if p.frames.is_empty() {
                    let at = step % crate::busy::FRAMES.len();
                    (Icon::default().data(crate::busy::FRAMES[at]), at + 1)
                } else {
                    let at = step % p.frames.len();
                    (symbol_icon(p.frames[at]), at + 1)
                };
                let ticker = env.busy.clone();
                d.child(icon.with_size(px(size)).text_color(color))
                    .child(
                        canvas(
                            move |_, window, cx| ticker.redraw_at_next_step(window, cx),
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_0(),
                    )
                    // The step in the id, for window tests.
                    .id(env.element_id(&format!("{}-{dots}", node.id)))
                    .test_support()
                    .into_any_element()
            } else if p.pulse {
                // Breathing, as long as it shows.
                d.child(icon_el(symbol, color, size))
                    .with_animation(
                        env.element_id(&format!("{}-pulse", node.id)),
                        Animation::new(PULSE)
                            .repeat()
                            .with_easing(pulsating_between(0.25, 1.)),
                        |d, delta| d.opacity(delta),
                    )
                    .into_any_element()
            } else {
                d.child(icon_el(symbol, color, size)).into_any_element()
            }
        }
        NodeKind::Progress(p) => {
            let value = p.value;
            let bar = gpui_kit::component::progress::Progress::new(env.element_id(&node.id))
                .color(pal.accent)
                .loading(value.is_none())
                .value(value.unwrap_or(0.).clamp(0., 1.) as f32 * 100.);
            let d = div().flex().items_center().min_w_0();
            match p.width {
                Some(w) => d.flex_none().w(env.len(w)),
                None => d.flex_1(),
            }
            .child(bar)
            .into_any_element()
        }
        NodeKind::Markdown(p) => {
            let text = markdown_source(p.text.clone(), p.breaks);
            // Replies are text to read: the `body` role, as the user's
            // messages and thinking.
            let (size, _, _) = text_metrics(TextStyle::Body);
            // A table has no fill of its own: it shows what it is on (GPUI
            // Kit fills it with the theme's popover color, near black in
            // dark mode). Its header row is the label color, set apart by
            // weight (GPUI Kit's defaults are a fill and a dim color).
            let table = StyleRefinement {
                background: Some(gpui::transparent_black().into()),
                ..Default::default()
            };
            let table_head = StyleRefinement {
                background: Some(gpui::transparent_black().into()),
                ..Default::default()
            }
            .text_color(pal.label)
            .font_weight(FontWeight::SEMIBOLD);
            div()
                .text_size(env.size(size))
                .text_color(pal.label)
                .child(
                    TextView::markdown(env.element_id(&node.id), text)
                        .style(
                            TextViewStyle::default()
                                .table(table)
                                .table_head(table_head)
                                // The kit's own size does not follow the text.
                                .code_language_size(env.size(type_scale::CODE)),
                        )
                        .selectable(env.selectable)
                        // Links open as a `link` node's do: never by the
                        // system opener alone (GPUI Kit's default), which
                        // would launch an app for a `file:` URL or a
                        // custom scheme in a reply.
                        .on_link_click({
                            let view = env.view.clone();
                            move |url, event, _, cx| {
                                if opens_link(event) {
                                    open_link(url, view.as_ref(), cx);
                                }
                            }
                        }),
                )
                .into_any_element()
        }
        NodeKind::Collapsible(p) => {
            let key = env.element_id(&node.id);
            let remember = (p.remember && env.list_item.is_none()).then(|| node.id.clone());
            let open = collapsible_open(node, p, env);
            let target = node.toggle_target().map(|n| n.pointer.clone());
            // The toggle reaches the header alone (not the body, nor a
            // collapsible's header this one is in).
            let mut inner = env.clone();
            inner.toggle = None;
            let env = &inner;
            let mut kids = node.children.iter();
            let head = kids.next();
            collapsible(
                key,
                open,
                target,
                remember,
                p,
                |toggle| match head {
                    Some(h) => {
                        let mut env = env.clone();
                        env.toggle = Some(toggle);
                        render_node(h, &env, cx)
                    }
                    None => div().into_any_element(),
                },
                |open| {
                    // The first `preview` body children show while it is
                    // closed, the others while it is open.
                    let preview = p.preview.unwrap_or(0) as usize;
                    kids.enumerate()
                        .filter(|(i, _)| (*i < preview) != open)
                        .filter(|(_, c)| shown_or_recorded(c, env, cx))
                        .map(|(_, c)| render_node(c, env, cx))
                        .collect()
                },
                env,
                cx,
            )
        }
        NodeKind::RawJson(p) => raw_json(
            env.element_id(&format!("{}-json", node.id)),
            p.value.eval(env.scope()),
            p.max_lines,
            p.more_lines.as_deref(),
            env,
            cx,
        ),
        NodeKind::Images(p) => images(
            node,
            p.value.eval(env.scope()),
            p.max_height.map_or(300., Length::unscaled),
            p.action.as_ref(),
            env,
        ),
        // A textarea by its id; one in a list item by
        // its element id.
        NodeKind::Textarea(p) if env.inert => {
            let mut d = div()
                .min_h(px(touch::TARGET))
                .rounded(px(10.))
                .bg(pal.control);
            if p.grow {
                d = d.flex_1().min_w_0();
            }
            d.into_any_element()
        }
        NodeKind::Select(p) if env.inert => {
            let mut d = div().min_h(px(touch::TARGET));
            if p.grow {
                d = d.flex_1().min_w_0();
            }
            d.into_any_element()
        }
        NodeKind::Textarea(p) => match match &env.item {
            None => env.inputs.get(&node.id),
            Some(_) => env.item_inputs.get(env.element_id(&node.id).as_ref()),
        } {
            Some(state) => {
                let disabled = p.is_disabled(env.scope());
                let font = if p.code { mono_font() } else { ui_font() };
                let field = Textarea::new(state).disabled(disabled);
                let mut d = match p.variant.unwrap_or(TextareaVariant::Field) {
                    // Controls use the UI font, also in a `mono` container.
                    // iOS: a borderless field on a fill, rounded, in Body
                    // (the kit's large field is 1 rem, smaller than Body).
                    TextareaVariant::Field if env.touch => div()
                        .font_family(font)
                        .rounded(px(10.))
                        .bg(pal.control)
                        .px(px(4.))
                        .child(
                            field
                                .appearance(false)
                                .bordered(false)
                                .large()
                                .text_size(px(control_text_size(env.scale))),
                        ),
                    // Mac: the kit's small field is 0.875 rem, smaller
                    // than the transcript's Body; fields take the
                    // controls' size as the other controls do.
                    TextareaVariant::Field => div()
                        .font_family(font)
                        .child(field.small().text_size(px(control_text_size(env.scale)))),
                    TextareaVariant::Search => div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(env.size(4.))
                        .pl(env.size(6.))
                        .rounded(px(RADIUS))
                        .bg(pal.quaternary.opacity(0.6))
                        .child(icon_el(
                            p.icon.unwrap_or(Symbol::Search),
                            pal.secondary,
                            13. * env.scale,
                        ))
                        .child(div().flex_1().min_w_0().child({
                            let f = field.appearance(false).bordered(false);
                            if env.touch {
                                f.large().text_size(px(control_text_size(env.scale)))
                            } else {
                                f.small()
                            }
                        })),
                };
                if p.grow {
                    d = d.flex_1().min_w_0();
                }
                keep_mouse_down(d).into_any_element()
            }
            None => unsupported("textarea", "no text field state", cx),
        },
        NodeKind::Select(p) => match (env.item.is_none(), env.selects.get(&node.id)) {
            (true, Some(state)) if env.touch => popup_row(node, p, state, env, cx),
            (true, Some(state)) => {
                let mut s = Select::new(state).id(env.element_id(&node.id));
                if let Some(symbol) = p.icon {
                    s = s.icon(symbol_icon(symbol));
                }
                if let Some(hint) = &p.search_placeholder {
                    s = s.search_placeholder(hint.clone());
                }
                if let Some(none) = p.no_results.clone() {
                    s = s.empty(move |_, cx| select_empty(none.clone(), cx));
                }
                // A touch screen: a 44 pt control, as the system's.
                if env.touch {
                    s = s.large();
                }
                if let Some(ph) = &p.placeholder {
                    s = s.placeholder(ph.clone());
                }
                let mut d = div().child(s);
                if p.grow {
                    d = d.flex_1().min_w_0();
                }
                keep_mouse_down(d).into_any_element()
            }
            _ => unsupported("select", "only in the main layout", cx),
        },
        NodeKind::Button(p) => {
            let b = button(
                env.element_id(&node.id),
                p.label.as_deref().map(|l| l.to_owned()),
                p.icon,
                p.tooltip.as_deref().map(|t| t.to_owned()),
                p.variant.unwrap_or(ButtonVariant::Bordered),
                p.is_disabled(env.scope()),
                env.on_action(&p.action),
                env,
                cx,
            )
            .test_support();
            // Without hover (a touch screen) they always show.
            if p.hover_only && !env.in_hover && !env.touch {
                // Takes no room until the pointer is over its row, so the
                // row's text is not cut short for buttons nobody sees.
                div().into_any_element()
            } else {
                // Controls use the UI font, also in a `mono` container.
                div().font_family(ui_font()).child(b).into_any_element()
            }
        }
        NodeKind::MenuButton(p) => menu_button(node, p, env, cx),
        NodeKind::Spans(p) => spans(node, p, env, cx),
        NodeKind::VirtualList(p) => {
            let Some((state, items)) = env.lists.get(&node.id).cloned() else {
                return unsupported("virtual_list", "no list state", cx);
            };
            let item_env = env.clone();
            let gap = p.gap.map_or(px(0.), |g| env.len(g));
            let padding = p.padding.map_or(px(0.), |v| env.len(v));
            let list_id: SharedString = node.id.clone().into();
            let bar = gpui_kit::component::scroll::Scrollbar::vertical(&state);
            let jump = p
                .follow_tail
                .then(|| jump_to_end(&list_id, &state, env, cx))
                .flatten();
            let reach_start = p.on_reach_start.is_some();
            let l = list(state, move |ix, window, cx| {
                let Some(item) = items.get(ix) else {
                    return div().into_any_element();
                };
                // The first item is drawn: the list reached its start.
                if ix == 0
                    && reach_start
                    && let Some(view) = item_env.view.clone()
                {
                    let (handle, list) = (window.window_handle(), list_id.clone());
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, cx| {
                            view.update(cx, |v, cx| v.reach_start(&list, window, cx))
                        });
                    });
                }
                let start = std::time::Instant::now();
                let mut env = item_env.clone();
                env.prefix = format!("{list_id}-{}-", item_key(item)).into();
                env.item = Some(Rc::new(item.clone()));
                env.list_item = Some((list_id.clone(), ix));
                let body = match row_component(item) {
                    Some(component) => match scripted(component, &env) {
                        // A hidden item takes no space, not even the gap.
                        Some(node) if !node.visible => return div().into_any_element(),
                        Some(node) => {
                            let mut fields = Vec::new();
                            crate::window::layout::shown_textareas(&node, &mut fields);
                            if !fields.is_empty()
                                && let Some(view) = &env.view
                                && let Ok(states) = view.update(cx, |v, cx| {
                                    v.add_item_inputs(&list_id, item, fields, window, cx);
                                    v.item_input_states()
                                })
                            {
                                env.item_inputs = states;
                            }
                            render_node(&node, &env, cx)
                        }
                        None => unknown_item(item, &env, cx),
                    },
                    None => match env.record.clone() {
                        Some(rec) => rec.unknown_item(item, &env, unknown_item(item, &env, cx)),
                        None => unknown_item(item, &env, cx),
                    },
                };
                time("row", start.elapsed());
                // The gap goes above every item but the first. Only being
                // first changes an item's spacing, so the list remeasures
                // just the old and new first item when that changes, not
                // the last one on every append.
                div()
                    .px(padding)
                    .pt(if ix == 0 { px(0.) } else { gap })
                    .child(body)
                    .into_any_element()
            })
            .size_full()
            // The padding above the first item and below the last, which
            // scrolls with them.
            .pt(padding)
            .pb(padding);
            // Clipped: items scrolled out of the list must not draw over (or
            // take clicks from) the nodes around it.
            let mut d = div()
                .relative()
                .overflow_hidden()
                .child(l)
                .child(bar)
                .children(jump);
            if p.grow {
                d = d.flex_1().min_h_0();
            }
            d.into_any_element()
        }
        // Its tree is in its place by now.
        NodeKind::SessionView(p) => match env.panes.get(&node.id) {
            Some(pane) => div()
                .id(env.element_id(&node.id))
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .h_full()
                .child(pane.clone())
                .into_any_element(),
            None => unsupported("session_view", &p.session, cx),
        },
        NodeKind::ImageViewer(_) if env.inert => Empty.into_any_element(),
        NodeKind::ImageViewer(_) => match (env.viewers.get(&node.id), &env.view) {
            (Some(frame), Some(view)) if env.item.is_none() => viewer::render(
                &node.id,
                env.element_id(&node.id),
                frame.clone(),
                view.clone(),
            ),
            _ => unsupported("image_viewer", "not in a list row", cx),
        },
        NodeKind::Layer(_) => Empty.into_any_element(),
        NodeKind::Component(_) => unsupported("component", "not drawn", cx),
        NodeKind::Failed(name) => unsupported(name, "it failed", cx),
    }
}

/// Prints how long parts of drawing take, with `BABYSIT_APP_TIMES`: `row`
/// (one list row: its component and elements) and `layout` (the components
/// of everything else, for one frame).
pub(crate) fn time(what: &'static str, t: std::time::Duration) {
    type Times = std::cell::RefCell<HashMap<&'static str, Vec<std::time::Duration>>>;
    thread_local! {
        static TIMES: Option<Times> =
            std::env::var_os("BABYSIT_APP_TIMES").map(|_| Default::default());
    }
    TIMES.with(|times| {
        let Some(times) = times else { return };
        let mut times = times.borrow_mut();
        let times = times.entry(what).or_default();
        times.push(t);
        if times.len().is_multiple_of(50) {
            let mut sorted = times.clone();
            sorted.sort();
            let at = |q: f64| sorted[((sorted.len() - 1) as f64 * q) as usize];
            eprintln!(
                "{what} n={} p50={:.1?} p99={:.1?} max={:.1?} total={:.1?}",
                sorted.len(),
                at(0.5),
                at(0.99),
                at(1.),
                sorted.iter().sum::<std::time::Duration>()
            );
        }
    });
}

/// The component that draws list item `item`; an unknown kind has none.
pub(crate) fn row_component(item: &Value) -> Option<&'static str> {
    match item["kind"].as_str()? {
        "tool" => Some("ToolRow"),
        "request" => Some("DialogRow"),
        "user" => Some("UserRow"),
        "assistant" => Some("AssistantRow"),
        "message" => Some("MessageRow"),
        "notice" => Some("NoticeRow"),
        "raw" => Some("RawRow"),
        "log_line" => Some("LogRow"),
        "text" => Some("TextRow"),
        "earlier" => Some("EarlierRow"),
        "log_earlier" => Some("LogEarlierRow"),
        "host" => Some("HostRow"),
        "group" => Some("GroupRow"),
        "space" => Some("SpaceRow"),
        "session" => Some("SessionRow"),
        _ => None,
    }
}

/// The tree the Luau `component` gives for the item being drawn (see
/// `babysit_app_core::ui::script`): `None` without a script,
/// and when it failed.
fn scripted(component: &str, env: &Env) -> Option<Rc<Node>> {
    let item = env.item.as_ref()?;
    let script = script::current();
    script.set_input(&env.input);
    script.draw(
        component,
        &format!("{}{}", env.scope, env.prefix),
        item,
        &env.data,
    )
}

/// What the component `JumpToEnd` draws over the `follow_tail` list
/// `list_id`, told whether the list is at its end. A scroll redraws the
/// view, so this follows the scroll position.
fn jump_to_end(list_id: &str, state: &ListState, env: &Env, cx: &App) -> Option<AnyElement> {
    // Back at the end, the list follows again only at its next layout:
    // the position says so before then (`None` while items above are not
    // measured yet, as when scrolled far back).
    let at_end = state.is_following_tail() || state.is_scrolled_to_end() == Some(true);
    let mut env = env.clone();
    env.prefix = env.element_id(&format!("{list_id}-"));
    env.item = Some(Rc::new(json!({ "list": list_id, "at_end": at_end })));
    let node = scripted("JumpToEnd", &env)?;
    node.visible.then(|| render_node(&node, &env, cx))
}

fn unsupported(type_name: &str, reason: &str, cx: &App) -> AnyElement {
    let p = Palette::global(cx);
    div()
        .border_1()
        .border_dashed()
        .border_color(p.orange)
        .text_color(p.orange)
        .text_size(px(
            text_metrics(TextStyle::Caption).0 * TextSize::global(cx).scale()
        ))
        .p(px(4.))
        .child(format!("unsupported: {type_name} ({reason})"))
        .into_any_element()
}

#[cfg(test)]
mod image_cache_tests {
    // Not `super::*`: GPUI's `test` attribute would replace the standard one.

    use gpui_kit::ImageFormat;

    use super::ImageCache;

    /// Base64 text `len` long of `A`s, with `B`s from `at` on for `n`.
    #[test]
    fn marks_lie_over_the_colors_of_code() {
        use super::{Mark, Palette, Tint, marked, merge_styles};
        let p = Palette::new(false, crate::style::Accent::Blue);
        let mark = |from, to, tint| Mark {
            from,
            to,
            tint: Some(tint),
            background: None,
            bold: false,
            italic: false,
        };
        let code = merge_styles(&[(0..4, p.label)], &[]);
        // `é` takes two bytes; a mark within it covers it.
        let got = marked(
            "ab\u{e9}cd",
            code,
            &[mark(2, 3, Tint::Red), mark(6, 99, Tint::Blue)],
            &p,
        );
        let colors: Vec<_> = got.iter().map(|(r, s)| (r.clone(), s.color)).collect();
        assert_eq!(
            colors,
            [
                (0..1, Some(p.label)),
                (1..4, Some(p.red)),
                (5..6, Some(p.blue)),
            ]
        );
    }

    fn text(len: usize, at: usize, n: usize) -> String {
        let mut s = "A".repeat(len);
        s.replace_range(at..at + n, &"B".repeat(n));
        s
    }

    #[test]
    fn images_are_decoded_once_and_told_apart_by_their_whole_text() {
        let mut cache = ImageCache::new(8);
        let a = text(3 * ImageCache::SAMPLE, 0, 0);
        let first = cache.get(ImageFormat::Png, &a).unwrap();
        let again = cache.get(ImageFormat::Png, &a.clone()).unwrap();
        assert_eq!(first, again);
        // Same length, same start and end: only the middle differs.
        let b = text(3 * ImageCache::SAMPLE, ImageCache::SAMPLE + 8, 4);
        let other = cache.get(ImageFormat::Png, &b).unwrap();
        assert_ne!(first, other);
        // Another format of the same text is another image.
        let jpeg = cache.get(ImageFormat::Jpeg, &a).unwrap();
        assert_ne!(first, jpeg);
        assert!(cache.get(ImageFormat::Png, "not base64!").is_none());
    }

    #[test]
    fn the_least_recently_drawn_image_goes_first() {
        let mut cache = ImageCache::new(2);
        let (a, b, c) = ("AAAA", "BBBB", "CCCC");
        let first = cache.get(ImageFormat::Png, a).unwrap();
        cache.get(ImageFormat::Png, b).unwrap();
        // `a` drawn again, then a third image: `b` goes, `a` stays.
        cache.get(ImageFormat::Png, a).unwrap();
        cache.get(ImageFormat::Png, c).unwrap();
        assert_eq!(cache.entries.len(), 2);
        let kept = cache.get(ImageFormat::Png, a).unwrap();
        assert_eq!(first, kept);
        assert!(cache.entries.iter().all(|e| e.data != b));
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Anchor, Bounds, point, px, size};

    use super::menu_placement;

    #[test]
    fn a_mac_menu_opens_against_its_button() {
        let b = Bounds::new(point(px(10.), px(500.)), size(px(26.), px(24.)));
        let window = size(px(800.), px(600.));
        assert_eq!(
            menu_placement(b, window, true, false),
            (point(px(10.), px(496.)), Anchor::BottomLeft)
        );
        assert_eq!(
            menu_placement(b, window, false, false),
            (point(px(10.), px(528.)), Anchor::TopLeft)
        );
    }

    #[test]
    fn a_touch_menu_aligns_with_its_button() {
        let window = size(px(400.), px(800.));
        let top_right = Bounds::new(point(px(340.), px(50.)), size(px(44.), px(44.)));
        assert_eq!(
            menu_placement(top_right, window, false, true),
            (point(px(384.), px(94.)), Anchor::TopRight)
        );
        let bottom_left = Bounds::new(point(px(10.), px(700.)), size(px(44.), px(44.)));
        assert_eq!(
            menu_placement(bottom_left, window, false, true),
            (point(px(10.), px(700.)), Anchor::BottomLeft)
        );
        // Upward opens above even in the top half.
        let top_left = Bounds::new(point(px(10.), px(50.)), size(px(44.), px(44.)));
        assert_eq!(
            menu_placement(top_left, window, true, true),
            (point(px(10.), px(50.)), Anchor::BottomLeft)
        );
    }
}

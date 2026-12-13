//! The session list as a drawer in a compact window (an iPhone): the
//! session fills the window; `show_list` (the button at the right of the
//! navigation bar) slides the definition's `sidebar` in from the right
//! over the whole window. Opening a session, a swipe to the right on it or
//! the back gesture closes it. While no session is shown it stays open.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use babysit_app_core::ui::Node;
use gpui_kit::*;

use super::WindowView;
use crate::interpret::{Env, render_node};
use crate::style::Palette;

/// How long the drawer takes to slide in or out.
const SLIDE: Duration = Duration::from_millis(280);
/// How far a swipe to the right on the drawer goes before it closes it.
const SWIPE: f32 = 60.;
/// The id of the definition's node shown in the drawer.
const SIDEBAR: &str = "sidebar";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Closed,
    Open,
    /// Sliding out; removed when the slide ends.
    Closing,
}

/// The drawer's state; `gen` counts openings so each slide animates anew.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Drawer {
    phase: Phase,
    generation: u64,
}

impl WindowView {
    /// The drawer is on screen (open, or open because no session shows).
    pub(super) fn drawer_shown(&self) -> bool {
        self.compact && (self.drawer.phase == Phase::Open || self.current_session().is_none())
    }

    pub(super) fn open_drawer(&mut self, cx: &mut Context<Self>) {
        if !self.compact || self.drawer.phase == Phase::Open {
            return;
        }
        self.drawer = Drawer {
            phase: Phase::Open,
            generation: self.drawer.generation + 1,
        };
        cx.notify();
    }

    pub(super) fn close_drawer(&mut self, cx: &mut Context<Self>) {
        if self.drawer.phase != Phase::Open {
            return;
        }
        let generation = self.drawer.generation;
        self.drawer.phase = Phase::Closing;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SLIDE).await;
            let _ = this.update(cx, |v, cx| {
                // Unless it was opened again meanwhile.
                if v.drawer.phase == Phase::Closing && v.drawer.generation == generation {
                    v.drawer.phase = Phase::Closed;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The drawer over the layout; `bottom` is the
    /// inset at the bottom (home indicator, keyboard).
    pub(super) fn render_drawer(
        &self,
        env: &Env,
        bottom: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.compact {
            return None;
        }
        // No session: the drawer is the page, without a slide.
        let resting = self.current_session().is_none() && self.drawer.phase != Phase::Open;
        let closing = self.drawer.phase == Phase::Closing && !resting;
        if self.drawer.phase == Phase::Closed && !resting {
            return None;
        }
        let sidebar = find(&self.definition.layout, SIDEBAR)?;
        // The list is hidden in the page (`$.view.hide_list`); the drawer
        // shows it.
        let mut env = env.clone();
        let mut data = (*env.data).clone();
        data["view"]["hide_list"] = false.into();
        env.data = Rc::new(data);

        let p = *Palette::global(cx);
        let insets = window.insets();
        let width = window.viewport_size().width;
        let start = Rc::new(Cell::new(None::<Pixels>));
        let (down, up) = (start.clone(), start);
        let panel = div()
            .id("drawer-panel")
            .absolute()
            .top_0()
            .bottom_0()
            .w(width)
            .flex()
            .flex_col()
            .bg(p.sidebar)
            .shadow_lg()
            .pt(insets.safe_area.top)
            .pl(insets.safe_area.left)
            .pr(insets.safe_area.right)
            .pb(bottom)
            .child(render_node(sidebar, &env, cx))
            // A swipe to the right closes it (the list still scrolls).
            .on_mouse_down(MouseButton::Left, move |e, _, _| {
                down.set(Some(e.position.x))
            })
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |v, e: &MouseUpEvent, _, cx| {
                    if let Some(x) = up.take()
                        && e.position.x - x > px(SWIPE)
                    {
                        v.close_drawer(cx);
                    }
                }),
            );
        let layer = div().id("drawer").absolute().top_0().left_0().size_full();
        if resting {
            return Some(deferred(layer.child(panel)).into_any_element());
        }
        // Each opening and closing animates anew (its own element ids).
        let key = format!(
            "{}-{}",
            self.drawer.generation,
            if closing { "out" } else { "in" }
        );
        let shown = move |t: f32| if closing { 1. - t } else { t };
        let slide = || Animation::new(SLIDE).with_easing(ease_out_quint());
        // Over the layout, under its sheets (priority 1) and menus (2).
        Some(
            deferred(layer.child(panel.with_animation(
                SharedString::from(format!("drawer-slide-{key}")),
                slide(),
                move |d, t| d.left(width * (1. - shown(t))),
            )))
            .into_any_element(),
        )
    }
}

/// The node with `id` in the layout.
fn find<'a>(node: &'a Node, id: &str) -> Option<&'a Node> {
    if node.id == id {
        return Some(node);
    }
    node.children.iter().find_map(|c| find(c, id))
}

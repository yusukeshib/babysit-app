//! Views of other sessions beside the window's own (`session_view`): each
//! is a [`WindowView`] of its own that draws one component with the data
//! of its session. Its text fields, lists and drafts are so its own; the
//! window keeps the toasts, sheets, menus and what is there once.

use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use babysit_app_core::engine::Method;
use babysit_app_core::transport::SessionRef;
use babysit_app_core::ui::{ActionProp, DataUses, SessionViewProps};
use gpui_kit::*;
use serde_json::Value;

use super::WindowView;
use super::layout::session_views;

/// How long after a failed connection it is tried again.
const RETRY: Duration = Duration::from_secs(5);
/// Views within views stop here (a component that shows itself).
const MAX_DEPTH: usize = 4;

/// What makes a [`WindowView`] the view of a `session_view` node.
pub(super) struct Pane {
    parent: WeakEntity<WindowView>,
    pub(super) session: SessionRef,
    props: SessionViewProps,
    /// The component's props.
    pub(super) item: Rc<Value>,
    /// What its script keys start with.
    scope: String,
    depth: usize,
    /// A sheet, a menu or a preview covers the window.
    covered: bool,
    /// Connects its session.
    connecting: Option<Task<()>>,
}

impl WindowView {
    /// The view this one is in.
    pub(super) fn parent(&self) -> Option<Entity<WindowView>> {
        self.pane.as_ref()?.parent.upgrade()
    }

    pub(super) fn covered(&self) -> bool {
        self.pane.as_ref().is_some_and(|p| p.covered)
    }

    /// What the keys of its components start with.
    pub(super) fn scope(&self) -> &str {
        self.pane.as_ref().map_or("", |p| &p.scope)
    }

    /// The component it draws, its key and its props.
    pub(super) fn root(&self) -> (String, String, Rc<Value>) {
        match &self.pane {
            Some(p) => (
                p.props.view.clone().unwrap_or_else(|| "Main".into()),
                format!("{}app", p.scope),
                p.item.clone(),
            ),
            None => ("App".into(), "app".into(), Rc::new(Value::Null)),
        }
    }

    /// Focus is in a view of another session.
    pub(super) fn pane_focused(&self, window: &Window, cx: &App) -> bool {
        self.panes
            .values()
            .any(|p| p.read(cx).focus_handle.contains_focused(window, cx))
    }

    /// Whether a command does nothing for this view's session (Back): the
    /// window takes it.
    pub(super) fn left_to_window(&self, run: &ActionProp) -> bool {
        self.pane.is_some()
            && run
                .spec()
                .is_some_and(|spec| spec.refusal(&self.data).is_some())
    }

    /// Makes the views the layout names, and drops the others. A composer
    /// text not sent goes to the drafts, and comes from them.
    pub(super) fn sync_panes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut nodes = Vec::new();
        session_views(&self.layout, &mut nodes);
        if nodes.is_empty() && self.panes.is_empty() {
            return;
        }
        let depth = self.pane.as_ref().map_or(0, |p| p.depth) + 1;
        let mut old = (*self.panes).clone();
        let mut panes = HashMap::new();
        for (id, props) in nodes {
            let Some(session) = props.target().filter(|_| depth <= MAX_DEPTH) else {
                continue;
            };
            let kept = old.remove(&id).filter(|v| {
                v.read(cx)
                    .pane
                    .as_ref()
                    .is_some_and(|p| p.session == session)
            });
            if let Some(view) = kept {
                view.update(cx, |v, cx| v.set_pane_props(props, window, cx));
                panes.insert(id, view);
                continue;
            }
            // Another session in its place: the text of the one before.
            self.keep_pane_draft(&id, cx);
            let pane = Pane {
                parent: cx.weak_entity(),
                scope: format!("{}{id}:", self.scope()),
                item: Rc::new(props.props.clone().unwrap_or_default()),
                props,
                depth,
                covered: false,
                connecting: None,
                session: session.clone(),
            };
            let engine = self.engine.as_ref().map(|e| e.client());
            let definition = (*self.definition).clone();
            let draft = self.drafts.remove(&session);
            let view = cx.new(|cx| {
                let mut v = WindowView::build(definition, engine, Some(pane), window, cx);
                v.drafts.extend(draft.map(|d| (session, d)));
                v.connect_pane(window, cx);
                v
            });
            panes.insert(id, view);
        }
        for id in old.keys() {
            self.keep_pane_draft(id, cx);
        }
        self.panes = Rc::new(panes);
        // The window's own session may be the one whose view went.
        if let Some(session) = self.current_session()
            && let Some(composer) = self.composer_state()
            && composer.read(cx).value().is_empty()
            && let Some(draft) = self.drafts.remove(&session)
        {
            composer.update(cx, |s, cx| s.set_value(draft, window, cx));
        }
    }

    /// The composer text of pane `id`, which goes, is kept as a draft.
    fn keep_pane_draft(&mut self, id: &str, cx: &App) {
        let Some(view) = self.panes.get(id) else {
            return;
        };
        let v = view.read(cx);
        let text = v
            .composer_state()
            .map(|c| c.read(cx).value().to_string())
            .filter(|t| !t.is_empty());
        if let (Some(text), Some(pane)) = (text, &v.pane) {
            self.drafts.insert(pane.session.clone(), text);
        }
    }

    fn set_pane_props(
        &mut self,
        props: SessionViewProps,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.pane.as_mut().filter(|p| p.props != props) else {
            return;
        };
        pane.item = Rc::new(props.props.clone().unwrap_or_default());
        pane.props = props;
        self.refresh_layout(window, cx);
    }

    /// Connects the session of this view, again until it is, and follows
    /// its data.
    fn connect_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(engine), Some(pane)) = (self.engine.clone(), &mut self.pane) else {
            return;
        };
        let session = pane.session.clone();
        let clock = cx.background_executor().clone();
        pane.connecting = Some(cx.spawn_in(window, async move |this, cx| {
            let mut told = false;
            loop {
                let state = engine.call(Method::State {
                    uses: Some(DataUses::NONE),
                    min_rev: None,
                    session: Some(session.clone()),
                });
                let failed = state.await.err();
                let done = failed.is_none();
                let went = this.update_in(cx, |v, window, cx| match failed {
                    None => v.resubscribe(window, cx),
                    Some(e) if !told => v.set_local_notice(e, cx),
                    Some(_) => {}
                });
                if done || went.is_err() {
                    return;
                }
                told = true;
                clock.timer(RETRY).await;
            }
        }));
    }

    /// Before it is drawn: what covers the window covers its panes.
    pub(super) fn cover_panes(&mut self, cx: &mut Context<Self>) {
        if self.panes.is_empty() {
            return;
        }
        let covered = self.modal_shown(cx);
        for view in self.panes.values() {
            view.update(cx, |v, cx| {
                if let Some(p) = &mut v.pane {
                    p.covered = covered;
                }
                v.cover_panes(cx);
            });
        }
    }

    /// The menus and previews of the views in it, which lie over the whole
    /// window.
    pub(super) fn pane_overlays(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut out = Vec::new();
        for view in self.panes.values() {
            view.update(cx, |v, cx| {
                out.extend(v.overlays(window, cx));
                out.extend(v.pane_overlays(window, cx));
            });
        }
        out
    }
}

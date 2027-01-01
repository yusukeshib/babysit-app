//! Running the UI's actions: resolving their bindings, sending
//! engine actions and handling the answers, carrying out window-only
//! actions, and the window's own notices (toasts in `$.view.toasts`).

use babysit_app_core::engine::Action;
use babysit_app_core::link::Link;
use babysit_app_core::transport::SessionRef;
use babysit_app_core::ui::action::{self as ui_action, LocalAction, Resolved};
use babysit_app_core::ui::data::{NoticeKind, ToastLevel, ViewNotice};
use babysit_app_core::ui::path::Scope;
use babysit_app_core::ui::script::{self, Acts, Given, Reply, Request, Script};
use babysit_app_core::ui::{ActionProp, Picture};
use std::rc::Rc;

use gpui_kit::component::input::{Position, TextareaState};
use gpui_kit::*;
use serde_json::Value;

use super::stack::Move;
use super::{Download, WindowView};

/// What to do when the engine answers an action.
pub(super) enum Then {
    Nothing,
    /// The prompt `text` of textarea `input` (`state`) was sent: once the
    /// engine took it (into its outbox, or written on the live path), take
    /// it out of the textarea (see [`unsent_text`]).
    PromptSent {
        input: String,
        state: Entity<TextareaState>,
        text: String,
    },
    /// Put the texts taken from the queue (`abort`, `dequeue`) back in the
    /// composer; `dequeue` says when there were none.
    RestoreQueue {
        composer: Option<Entity<TextareaState>>,
        dequeue: bool,
    },
    /// Put the text of a cancelled outbox entry (`cancel_outbox`'s `text`,
    /// none for a dialog answer) back in the composer.
    RestoreCancelled {
        composer: Option<Entity<TextareaState>>,
    },
    /// Set controls to the values they bind to, once the data shows them.
    ReapplyWidgets,
    /// A list's `on_reach_start` action was answered.
    ReachedStart(String),
    /// A sheet was asked to open (again).
    SheetOpened,
}

impl WindowView {
    /// Has the engine connect again at once (every host's list and the
    /// open session), as when the iOS app comes back to the foreground.
    #[cfg(target_os = "ios")]
    pub fn reconnect(&mut self, cx: &mut Context<Self>) {
        self.send_action(Action::Reconnect, Then::Nothing, cx);
    }

    /// Tells the engine that the network path changed (the iOS path
    /// monitor): connections that wait to be tried again after a failure
    /// are tried at once; none is dropped.
    #[cfg(target_os = "ios")]
    pub fn network_changed(&mut self, cx: &mut Context<Self>) {
        self.send_action(Action::NetworkChanged, Then::Nothing, cx);
    }

    /// Has the engine write its store now (the iOS app going to the
    /// background, where it can be ended without notice). Not a user's
    /// action: a failure is the engine's notice.
    #[cfg(target_os = "ios")]
    pub fn flush_store(&self) {
        if let Some(engine) = &self.engine {
            // Sent now; the answer is not waited for.
            drop(engine.action(Action::Flush));
        }
    }

    /// Opens `session` (with the kind of its list row, once the list is
    /// loaded).
    pub fn open_session(&mut self, session: SessionRef, cx: &mut Context<Self>) {
        self.send_action(
            Action::OpenSession {
                host: session.host,
                id: session.id,
            },
            Then::Nothing,
            cx,
        );
    }

    /// Opens the session of a `babysit://open` link (`session` as the link
    /// names it). `in_view`: the link was clicked in the window, in the open
    /// session's view (its transcript, its status line), where `local`
    /// means that session's host; otherwise it came from outside (the
    /// system URL handler), where `local` is this machine.
    pub fn open_link(&mut self, session: SessionRef, in_view: bool, cx: &mut Context<Self>) {
        // The window shows one session's view: the open session's.
        let from = if in_view {
            self.current_session().map(|s| s.host)
        } else {
            None
        };
        // Opened from within the session shown: a push.
        if in_view && !self.drawer_shown() {
            self.arm_move(Move::Push);
        }
        self.send_action(
            Action::OpenLink {
                host: session.host,
                id: session.id,
                from,
            },
            Then::Nothing,
            cx,
        );
    }

    /// Follows a `babysit://` link from outside the window.
    pub fn follow_link(&mut self, link: Link, cx: &mut Context<Self>) {
        match link {
            Link::Open(session) => self.open_link(session, false, cx),
            Link::Plugins => self.mend_plugins(cx),
        }
    }

    /// Stops the plugins until Settings closes, and then opens it: one that
    /// broke the window can be mended there.
    pub fn mend_plugins(&mut self, cx: &mut Context<Self>) {
        if let Some(parent) = self.parent() {
            return parent.update(cx, |v, cx| v.mend_plugins(cx));
        }
        self.plugins_paused = true;
        self.show_plugins = true;
        cx.notify();
    }

    /// Reopens the session opened last, if it is still listed.
    pub fn restore_session(&mut self, cx: &mut Context<Self>) {
        self.send_action(Action::RestoreSession, Then::Nothing, cx);
    }

    /// Shows an error toast saying `text` (an action the window could not
    /// carry out). The same error shown already is not shown twice.
    pub(super) fn set_local_notice(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.show_once(ViewNotice::error(text), cx);
    }

    /// Shows `notice` as a toast, unless the same one is shown already.
    fn show_once(&mut self, notice: ViewNotice, cx: &mut Context<Self>) {
        if let Some(parent) = self.parent() {
            return parent.update(cx, |v, cx| v.show_once(notice, cx));
        }
        if !self.toasts.has_local(&notice) {
            self.show_local_notice(notice, cx);
        }
    }

    /// Shows `notice` as a toast; returns its id (see
    /// [`Self::replace_local_notice`]).
    pub(super) fn show_local_notice(&mut self, notice: ViewNotice, cx: &mut Context<Self>) -> u64 {
        if let Some(parent) = self.parent() {
            return parent.update(cx, |v, cx| v.show_local_notice(notice, cx));
        }
        let id = self.toasts.push(notice);
        self.compose();
        cx.notify();
        id
    }

    /// Replaces the toast of window notice `id` (e.g. an upload's progress
    /// by its result); returns the new one's id.
    pub(super) fn replace_local_notice(
        &mut self,
        id: u64,
        notice: ViewNotice,
        cx: &mut Context<Self>,
    ) -> u64 {
        if let Some(parent) = self.parent() {
            return parent.update(cx, |v, cx| v.replace_local_notice(id, notice, cx));
        }
        let id = self.toasts.replace(id, notice);
        self.compose();
        cx.notify();
        id
    }

    /// Sends a resolved action; `then` runs with the answer.
    pub(super) fn send_action(&mut self, action: Action, then: Then, cx: &mut Context<Self>) {
        self.expect_move(&action);
        if matches!(action, Action::HideSettings) {
            self.plugins_paused = false;
        }
        // Opening a session from the list slides its page in over the
        // list once it shows; the one shown already slides in now.
        match &action {
            Action::OpenSession { host, id, .. } | Action::OpenLink { host, id, .. }
                if self
                    .current_session()
                    .is_some_and(|s| s.id == *id && s.host == *host) =>
            {
                self.close_drawer(cx)
            }
            Action::OpenSession { .. }
            | Action::OpenLink { .. }
            | Action::OpenAdjacentSession { .. } => self.open_from_drawer(cx),
            _ => {}
        }
        let Some(engine) = &self.engine else {
            return self.set_local_notice("no engine: actions do nothing here", cx);
        };
        let reply = engine.action(action);
        #[cfg(test)]
        {
            self.in_flight.0 += 1;
        }
        let handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            let result = reply.await;
            let _ = cx.update_window(handle, |_, window, cx| {
                this.update(cx, |v, cx| v.action_done(result, then, window, cx))
            });
        })
        .detach();
        cx.notify();
    }

    /// Errors are shown by the engine (notices).
    fn action_done(
        &mut self,
        result: Result<Value, String>,
        then: Then,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(test)]
        {
            self.in_flight.0 -= 1;
            if let Some(rev) = result.as_ref().ok().and_then(|r| r["rev"].as_u64()) {
                self.in_flight.1 = self.in_flight.1.max(rev);
            }
        }
        match (then, result) {
            (Then::PromptSent { input, state, text }, result) => {
                self.prompts_in_flight.remove(&input);
                if result.is_err() {
                    return;
                }
                state.update(cx, |s, cx| {
                    let Some(rest) = unsent_text(&s.value(), &text) else {
                        return;
                    };
                    let end = text_end(&rest);
                    s.set_value(rest, window, cx);
                    s.set_cursor_position(end, window, cx);
                });
            }
            (Then::RestoreQueue { composer, dequeue }, Ok(r)) => {
                let texts = queued_texts(&r);
                if texts.is_empty() {
                    if dequeue {
                        let none = NoticeKind::NothingToRestore;
                        self.show_once(ViewNotice::of(none, ToastLevel::Error), cx);
                    }
                    return;
                }
                let Some(state) = composer else { return };
                state.update(cx, |s, cx| {
                    let text = restored_text(&texts, &s.value());
                    let end = text_end(&text);
                    s.set_value(text, window, cx);
                    s.set_cursor_position(end, window, cx);
                });
            }
            (Then::RestoreCancelled { composer }, Ok(r)) => {
                let (Some(text), Some(state)) = (r["text"].as_str(), composer) else {
                    return;
                };
                let texts = [text.to_owned()];
                state.update(cx, |s, cx| {
                    let text = restored_text(&texts, &s.value());
                    let end = text_end(&text);
                    s.set_value(text, window, cx);
                    s.set_cursor_position(end, window, cx);
                });
            }
            // A cancel that came too late, or of an entry that may have
            // been sent, says so (the engine's error is the action's only:
            // the entry shows it was sent, or that it may have been).
            (Then::RestoreCancelled { .. }, Err(e)) => self.set_local_notice(e, cx),
            (Then::ReapplyWidgets, Ok(r)) => {
                let rev = r["rev"].as_u64().unwrap_or(0);
                if self.rev >= rev {
                    self.reapply_widget_values(window, cx);
                } else {
                    self.reapply_at = Some(rev);
                }
            }
            (Then::ReachedStart(list), result) => {
                let rev = result.ok().and_then(|r| r["rev"].as_u64());
                if let Some(entry) = self.lists.get_mut(&list) {
                    entry.reach_answered(rev, self.rev);
                }
            }
            (Then::SheetOpened, Ok(r)) => {
                let rev = r["rev"].as_u64().unwrap_or(0);
                self.sheet_answered(rev, window, cx);
            }
            _ => {}
        }
    }

    /// Runs an action from the UI: resolves its bindings (`$.input`,
    /// `item`) here and sends the result to the engine, or carries out a
    /// window-only one (the sheets, reading the composer, updating). `item`
    /// is the list item the action was triggered from, if any. Nothing
    /// runs while the engine refuses the action (`$.actions`).
    pub fn run_action(
        &mut self,
        prop: &ActionProp,
        default_input: Option<&str>,
        item: Option<&Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_action_with_drag(prop, default_input, item, None, window, cx)
    }

    /// Runs what a handler asked for. What it waits for is done apart, and
    /// it goes on after that.
    fn run_acts(
        &mut self,
        script: &Rc<Script>,
        acts: Acts,
        item: Option<&Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for action in &acts.actions {
            self.run_action(action, None, item, window, cx);
        }
        script.save();
        let Some(job) = acts.job else {
            return;
        };
        let (of, item) = (Rc::downgrade(script), item.cloned());
        let (send, done) = futures::channel::oneshot::channel();
        let clock = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let reply = match job.request {
                Request::Sleep(t) => {
                    clock.timer(t).await;
                    Ok(Reply::Done)
                }
                // A thread of its own: it may wait for long.
                request => {
                    std::thread::spawn(move || drop(send.send(request.run())));
                    done.await.unwrap_or_else(|_| Err("it did not end".into()))
                }
            };
            let _ = this.update_in(cx, |v, window, cx| {
                // Its plugins may have been loaded again meanwhile.
                let script = script::current();
                if !of.upgrade().is_some_and(|s| Rc::ptr_eq(&s, &script)) {
                    return;
                }
                let mut input = v.input_values(cx);
                if let Some(item) = &item {
                    input = v.item_input_values(input, item, cx);
                }
                let acts = script.finish(job.id, reply, &v.data, input);
                v.run_acts(&script, acts, item.as_ref(), window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Runs the watches of what changed, and the timers that are due.
    /// Returns whether any ran.
    pub(super) fn tick_script(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let script = script::current();
        let now = std::time::Instant::now();
        let all = script.tick(now, &self.data, &self.input_values(cx));
        if all.is_empty() {
            return false;
        }
        for acts in all {
            self.run_acts(&script, acts, None, window, cx);
        }
        cx.notify();
        true
    }

    /// Follows the timers of the plugins that run now.
    pub(super) fn start_script_timers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.script_timers = script::current().next_timer().map(|_| {
            cx.spawn_in(window, async move |this, cx| {
                while let Some(due) = script::current().next_timer() {
                    let clock = cx.background_executor().clone();
                    let left = due.saturating_duration_since(std::time::Instant::now());
                    clock.timer(left).await;
                    if this
                        .update_in(cx, |v, window, cx| {
                            v.tick_script(window, cx);
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
        });
    }

    /// [`Self::run_action`] for a `drop` entry: `drag` (`$.drag`) is the
    /// item of the container dropped on the one of `item`.
    pub fn run_action_with_drag(
        &mut self,
        prop: &ActionProp,
        default_input: Option<&str>,
        item: Option<&Value>,
        drag: Option<&Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(prop, ActionProp::Handler(_)) {
            let arg = drag.cloned().unwrap_or_else(|| {
                let input = default_input.map(|id| self.input_values(cx)[id].clone());
                input.unwrap_or_default()
            });
            return self.run_action_about(prop, item, (&arg).into(), window, cx);
        }
        let Some(spec) = prop.spec() else {
            let reason = prop.invalid_reason().unwrap_or_default();
            return self.set_local_notice(reason, cx);
        };
        // Whatever ran it (a button, a key, a menu item, a row), an action
        // the engine refuses now (`$.actions`) runs nothing: its element
        // is drawn disabled and its keys are off (`ActionSpec::refusal`).
        if spec.refusal(&self.data).is_some() {
            return;
        }
        let mut input = self.input_values(cx);
        if let Some(item) = item {
            // The item's own text fields (textareas in its row).
            input = self.item_input_values(input, item, cx);
        }
        let mut scope = Scope::new(&self.data).with_input(&input);
        if let Some(item) = item {
            scope = scope.with_item(item);
        }
        let resolved = ui_action::resolve(
            spec,
            ui_action::Context {
                scope,
                header: &self.header,
                textarea: default_input,
            },
        );
        let action = match resolved {
            Err(e) => return self.set_local_notice(e, cx),
            Ok(Resolved::Nothing) => return,
            Ok(Resolved::Local(local)) => return self.run_local(local, window, cx),
            Ok(Resolved::Engine(action)) => action,
        };
        let then = match &action {
            // A sheet opened again starts again (its field, its selects),
            // even if it was open.
            Action::BeginNewSession { .. }
            | Action::BeginRename { .. }
            | Action::BeginRenameHost { .. } => Then::SheetOpened,
            // The Settings sheet lists the installed fonts again, so a
            // font installed since is there (and a chosen one that was
            // missing is used now).
            Action::ShowSettings => {
                self.list_fonts(cx);
                Then::SheetOpened
            }
            // Back: the window slides the page or opens its drawer.
            Action::GoBack { .. } => return self.go_back(cx),
            // A session opened from within the one shown (a child's row),
            // not from the list in the drawer: a push.
            Action::OpenSession { .. } => {
                if !self.drawer_shown() {
                    self.arm_move(Move::Push);
                }
                Then::Nothing
            }
            // Controls that show the filter take its values again.
            Action::ResetFilter => Then::ReapplyWidgets,
            // The queued messages go back to the textarea that ran it, or
            // the composer.
            Action::Abort { .. } | Action::Dequeue { .. } => Then::RestoreQueue {
                composer: default_input
                    .and_then(|id| self.inputs.get(id).cloned())
                    .or_else(|| self.composer_state()),
                dequeue: matches!(action, Action::Dequeue { .. }),
            },
            // A cancelled prompt goes back to the composer.
            Action::CancelOutbox { .. } => Then::RestoreCancelled {
                composer: self.composer_state(),
            },
            _ => Then::Nothing,
        };
        self.send_action(action, then, cx);
    }

    /// [`Self::run_action`] where a handler gets `about` as its second
    /// argument.
    pub(super) fn run_action_about(
        &mut self,
        prop: &ActionProp,
        item: Option<&Value>,
        about: Given<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ActionProp::Handler(id) = prop else {
            return self.run_action(prop, None, item, window, cx);
        };
        let mut input = self.input_values(cx);
        if let Some(item) = item {
            input = self.item_input_values(input, item, cx);
        }
        let script = script::current();
        let acts = script.press(*id, &self.data, input, about);
        // Its state may have changed.
        cx.notify();
        self.run_acts(&script, acts, item, window, cx);
    }

    /// A click on an image of an `images` node: its `action`, else the
    /// image opens.
    pub fn press_image(
        &mut self,
        action: Option<&ActionProp>,
        picture: &Picture,
        item: Option<&Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            Some(a) => self.run_action_about(a, item, Given::Picture(picture), window, cx),
            None => {
                script::current().open_image(picture);
                cx.notify();
            }
        }
    }

    /// Carries out a window-only action.
    pub(super) fn run_local(
        &mut self,
        action: LocalAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(parent) = self.parent()
            && matches!(action, LocalAction::ShowList | LocalAction::HideList)
        {
            return parent.update(cx, |v, cx| v.run_local(action, window, cx));
        }
        match action {
            LocalAction::SendPrompt { input } => self.send_prompt(&input, cx),
            LocalAction::DismissToast { key } => self.close_toast(&key, cx),
            LocalAction::AttachFiles { input, from } => self.attach_files(&input, from, window, cx),
            LocalAction::DownloadFile { path } => match self.session_file(&path) {
                Some(d) => self.download(d, cx),
                None => self.set_local_notice("download: no session is open", cx),
            },
            LocalAction::DownloadImage { image } => self.download(Download::Image(image), cx),
            LocalAction::ScrollToEnd { list } => self.scroll_to_end(&list, cx),
            LocalAction::ShowList => self.open_drawer(cx),
            LocalAction::HideList => self.close_drawer(cx),
        }
    }

    /// The open session, for an action on it (`name`); a notice when none
    /// is open.
    fn open_target(&mut self, name: &str, cx: &mut Context<Self>) -> Option<SessionRef> {
        let s = self.current_session();
        if s.is_none() {
            self.set_local_notice(format!("{name}: no session is open"), cx);
        }
        s
    }

    /// Sends the text of textarea `input` to the open session; it is taken
    /// out once the engine took it (queued in its outbox, or written on the
    /// live path; it stays when it was refused). Nothing is sent while the
    /// textarea's last prompt waits for that answer: a second Return (or a
    /// click on Send) before it would send the same text again.
    fn send_prompt(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(state) = self.inputs.get(id).cloned() else {
            return self.set_local_notice(format!("send_prompt: no textarea `{id}`"), cx);
        };
        if self.prompts_in_flight.contains(id) {
            return;
        }
        let text = state.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        let Some(s) = self.open_target("send_prompt", cx) else {
            return;
        };
        if self.engine.is_some() {
            self.prompts_in_flight.insert(id.to_owned());
        }
        self.send_action(
            Action::SendPrompt {
                host: s.host,
                id: s.id,
                text: text.clone(),
            },
            Then::PromptSent {
                input: id.to_owned(),
                state,
                text,
            },
            cx,
        );
    }
}

/// What textarea text `now` becomes once the prompt `sent` (its text when
/// it was sent) is taken by the engine: empty when it still holds just
/// that, the text typed after it when it starts with it (the next message,
/// typed while the engine had not answered), and `None` (left as it is)
/// when it was edited otherwise.
pub(super) fn unsent_text(now: &str, sent: &str) -> Option<String> {
    now.strip_prefix(sent)
        .map(|rest| rest.trim_start().to_owned())
}

/// The texts an `abort` or `dequeue` reply says were taken from the
/// queue: steering, then follow-up messages.
fn queued_texts(reply: &Value) -> Vec<String> {
    ["steering", "follow_up"]
        .iter()
        .filter_map(|k| reply[*k].as_array())
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// The composer's text with the queued messages put back, as pi's TUI
/// does: the messages, then the text it held, separated by blank lines
/// (blank parts dropped).
fn restored_text(queued: &[String], current: &str) -> String {
    let queued = queued.join("\n\n");
    [queued.as_str(), current]
        .into_iter()
        .filter(|t| !t.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The position after the last character of `text`.
fn text_end(text: &str) -> Position {
    let line = text.matches('\n').count();
    let last = text.rsplit('\n').next().unwrap_or_default();
    Position::new(line as u32, last.chars().count() as u32)
}

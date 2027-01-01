//! Editing text fields beyond GPUI Kit: readline kill and yank keys, and
//! files dropped on a textarea or chosen to attach (`attach_files`).

use std::ops::Range;
use std::path::{Path, PathBuf};

use babysit_app_core::transport::SessionRef;
use babysit_app_core::ui::action::AttachSource;
use babysit_app_core::ui::data::{Notice, NoticeKind, ToastLevel, ViewNotice};
use babysit_app_core::ui::path::Scope;
use babysit_app_core::upload;
use gpui_kit::component::input::TextareaState;
use gpui_kit::*;
use serde_json::json;

use super::WindowView;
use super::keys::{KillToEndOfLine, KillToStartOfLine, KillWordBackward, Yank};
use super::layout::shown_textareas;

impl WindowView {
    /// The textarea that has focus.
    pub(super) fn focused_input(&self, window: &Window, cx: &App) -> Option<Entity<TextareaState>> {
        self.inputs
            .values()
            .chain(self.item_inputs.values().map(|i| &i.state))
            .find(|s| s.read(cx).focus_handle(cx).is_focused(window))
            .cloned()
    }

    /// Cuts the selection, or else `kill`'s range from the cursor, of the
    /// focused textarea into the kill buffer.
    fn kill(&mut self, kill: Kill, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.focused_input(window, cx) else {
            return cx.propagate();
        };
        let killed = state.update(cx, |s, cx| {
            let text = s.value().to_string();
            let selected = s.selected_range();
            let range = if selected.is_empty() {
                kill_range(&text, s.cursor(), kill)
            } else {
                selected
            };
            if range.is_empty() {
                return None;
            }
            let killed = text.get(range.clone())?.to_owned();
            s.set_selected_range(range, cx);
            s.replace("", window, cx);
            Some(killed)
        });
        if let Some(k) = killed {
            self.kill_buffer = k;
        }
    }

    pub(super) fn on_kill_to_end(
        &mut self,
        _: &KillToEndOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.kill(Kill::ToLineEnd, window, cx);
    }

    pub(super) fn on_kill_to_start(
        &mut self,
        _: &KillToStartOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.kill(Kill::ToLineStart, window, cx);
    }

    pub(super) fn on_kill_word(
        &mut self,
        _: &KillWordBackward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.kill(Kill::WordBackward, window, cx);
    }

    pub(super) fn on_yank(&mut self, _: &Yank, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.focused_input(window, cx) else {
            return cx.propagate();
        };
        if self.kill_buffer.is_empty() {
            return;
        }
        let text = self.kill_buffer.clone();
        state.update(cx, |s, cx| s.replace(text, window, cx));
    }

    /// Inserts `paths` into the textarea `input` at its cursor (replacing
    /// its selection), as words for a shell, and focuses it. Nothing
    /// happens while it is hidden or disabled.
    ///
    /// For a session on another host the files are uploaded to that host
    /// first ([`Self::upload_dropped`]) and their paths there inserted.
    pub fn drop_paths(
        &mut self,
        input: &str,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.put_files(input, paths, Files::Originals, window, cx);
    }

    /// [`Self::drop_paths`] for `files`: copies made for this are removed
    /// once uploaded, or at once when they do not go in (the textarea is
    /// hidden or disabled, the image preview is open, a folder). Inserted
    /// as local paths (a session on `local`), they stay.
    pub(super) fn put_files(
        &mut self,
        input: &str,
        paths: &[PathBuf],
        files: Files,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = (!paths.is_empty() && self.preview.is_none())
            .then(|| self.droppable_input(input, cx))
            .flatten();
        let Some(state) = state else {
            return files.remove(paths);
        };
        match self.current_session() {
            Some(session) if session.host != "local" => {
                self.upload_dropped(input, &state, session, paths, files, window, cx);
            }
            _ => {
                insert_words(&state, &paths_text(paths), None, window, cx);
                cx.notify();
            }
        }
    }

    /// Asks for files to attach (`attach_files`) and puts the files chosen
    /// into the textarea `input` as [`Self::drop_paths`] puts dropped ones.
    /// Without `from`, the menu the component `AttachMenu` gives asks where
    /// from first; a picker opens at once when it gives none. Nothing
    /// happens while the textarea is hidden or disabled, when the picker
    /// opens or when it answers.
    pub(super) fn attach_files(
        &mut self,
        input: &str,
        from: Option<AttachSource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.droppable_input(input, cx).is_none() {
            return;
        }
        if from.is_none() {
            let entries = self.component_menu("AttachMenu", &json!({ "input": input }));
            if !entries.is_empty() {
                // As a pull-down menu from the button just pressed (where
                // the pointer or the touch was).
                let (at, corner) = crate::interpret::menu_placement(
                    Bounds::new(window.mouse_position(), Size::default()),
                    window.viewport_size(),
                    false,
                    self.env(cx).touch,
                );
                return self.open_menu_at(at, corner, entries, None, cx);
            }
        }
        self.attach_from(input, from.unwrap_or(AttachSource::Files), window, cx);
    }

    /// Attaches files chosen in GPUI's prompt (an Open panel on the Mac),
    /// whatever `from` says: there is no picker of photos here.
    #[cfg(not(target_os = "ios"))]
    fn attach_from(
        &mut self,
        input: &str,
        _from: AttachSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = input.to_owned();
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let paths = match chosen.await {
                Ok(Ok(Some(paths))) => paths,
                // Cancelled, or the prompt went away.
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(e)) => {
                    let _ = this.update(cx, |v, cx| {
                        v.set_local_notice(format!("attach_files: {e:#}"), cx)
                    });
                    return;
                }
            };
            let _ = this.update_in(cx, |v, window, cx| v.drop_paths(&input, &paths, window, cx));
        })
        .detach();
    }

    /// Attaches files chosen `from` the photo library or the Files app
    /// (the attach menu's choice on iOS) to the textarea `input`, as
    /// [`Self::drop_paths`] puts dropped ones. Both pickers hand over
    /// copies in the temporary directory, removed once uploaded: the
    /// document picker's ([`crate::ios_files`]) and the photo picker's
    /// ([`crate::ios_photos`]). A photo or video that could not be copied
    /// gives an error notice; the others still go in. Nothing happens
    /// when it is cancelled.
    #[cfg(target_os = "ios")]
    fn attach_from(
        &mut self,
        input: &str,
        from: AttachSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = input.to_owned();
        match from {
            AttachSource::Files => {
                let Some(chosen) = crate::ios_files::pick(window) else {
                    return self.set_local_notice("attach_files: the file picker cannot open", cx);
                };
                cx.spawn_in(window, async move |this, cx| {
                    // Cancelled: nothing chosen (or the sender dropped).
                    let paths = chosen.await.unwrap_or_default();
                    let put = this.update_in(cx, |v, window, cx| {
                        v.put_files(&input, &paths, Files::Copies, window, cx)
                    });
                    if put.is_err() {
                        Files::Copies.remove(&paths);
                    }
                })
                .detach();
            }
            AttachSource::Photos => {
                let Some(chosen) = crate::ios_photos::pick(window) else {
                    return self.set_local_notice("attach_files: the photo picker cannot open", cx);
                };
                cx.spawn_in(window, async move |this, cx| {
                    // Cancelled: nothing chosen (or the sender dropped).
                    let items = chosen.await.unwrap_or_default();
                    let mut paths = Vec::new();
                    let mut errors = Vec::new();
                    for item in futures::future::join_all(items).await {
                        match item {
                            Ok(Ok(path)) => paths.push(path),
                            Ok(Err((name, error))) => errors.push(Notice {
                                name: Some(name),
                                error: Some(error),
                                ..Notice::new(NoticeKind::AttachFailed, ToastLevel::Error)
                            }),
                            Err(_) => errors
                                .push(Notice::new(NoticeKind::AttachFailed, ToastLevel::Error)),
                        }
                    }
                    let put = this.update_in(cx, |v, window, cx| {
                        v.show_upload_errors(&errors, cx);
                        v.put_files(&input, &paths, Files::Copies, window, cx)
                    });
                    if put.is_err() {
                        Files::Copies.remove(&paths);
                    }
                })
                .detach();
            }
        }
    }

    /// The textarea `input` when files can be dropped into it: shown and
    /// enabled.
    fn droppable_input(&self, input: &str, cx: &App) -> Option<Entity<TextareaState>> {
        let values = self.input_values(cx);
        let scope = Scope::new(&self.data).with_input(&values);
        let mut shown = Vec::new();
        shown_textareas(&self.layout, &mut shown);
        let (_, props) = shown.into_iter().find(|(id, _)| id == input)?;
        if props.is_disabled(scope) {
            return None;
        }
        self.inputs.get(input).cloned()
    }

    /// Uploads dropped `paths` to `session`'s host, one after the other in
    /// the background ("Uploading NAME…" in a progress toast), then inserts
    /// the paths they got there into the textarea `input` as
    /// [`Self::drop_paths`] inserts local ones: where they were dropped
    /// while its text is unchanged, else at its cursor. Folders are not
    /// uploaded. Failures go to an error toast (the others are still
    /// inserted); nothing is inserted once the session is no longer open
    /// or the textarea no longer takes drops. Copies (`files`) are removed
    /// as each upload ends, whether it worked or not.
    #[allow(clippy::too_many_arguments)]
    fn upload_dropped(
        &mut self,
        input: &str,
        state: &Entity<TextareaState>,
        session: SessionRef,
        paths: &[PathBuf],
        kind: Files,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = &self.engine else {
            kind.remove(paths);
            return self.set_local_notice("no engine: nothing uploads here", cx);
        };
        let transport = engine.transport().clone();
        let mut errors = Vec::new();
        let mut files = Vec::new();
        for p in paths {
            if p.is_dir() {
                errors.push(Notice {
                    folder: Some(true),
                    ..upload_failed(display_name(p))
                });
                kind.remove(std::slice::from_ref(p));
            } else {
                files.push(p.clone());
            }
        }
        if files.is_empty() {
            return self.show_upload_errors(&errors, cx);
        }
        // Where the files were dropped, while the text stays the same.
        let (text_at_drop, drop_range) = {
            let s = state.read(cx);
            (s.value().to_string(), s.selected_range())
        };
        let input = input.to_owned();
        cx.spawn_in(window, async move |this, cx| {
            let mut uploaded = Vec::new();
            // The progress toast, replaced for each file.
            let mut progress: Option<u64> = None;
            for path in files {
                let name = display_name(&path);
                let _ = this.update(cx, |v, cx| {
                    let notice =
                        ViewNotice::file(NoticeKind::Uploading, ToastLevel::Progress, &name);
                    progress = Some(match progress {
                        Some(id) => v.replace_local_notice(id, notice, cx),
                        None => v.show_local_notice(notice, cx),
                    });
                });
                let result = cx
                    .background_spawn({
                        let (transport, session) = (transport.clone(), session.clone());
                        async move {
                            let result = upload::send(&transport, &session, &path).await;
                            kind.remove(std::slice::from_ref(&path));
                            result
                        }
                    })
                    .await;
                match result {
                    Ok(remote) => uploaded.push((name, remote)),
                    Err(e) => errors.push(Notice {
                        error: Some(format!("{e:#}")),
                        ..upload_failed(name)
                    }),
                }
            }
            let _ = this.update_in(cx, |v, window, cx| {
                let dropped = Dropped {
                    input,
                    session,
                    text: text_at_drop,
                    range: drop_range,
                };
                if let Some(id) = progress {
                    v.toasts.remove_local(id);
                }
                v.finish_upload(dropped, uploaded, &errors, window, cx)
            });
        })
        .detach();
    }

    /// Inserts the paths of the files `uploaded` for `dropped` (with their
    /// names). Says how the upload went only when that does not show by
    /// itself: errors, and paths it could not insert.
    fn finish_upload(
        &mut self,
        dropped: Dropped,
        uploaded: Vec<(String, String)>,
        errors: &[Notice],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if uploaded.is_empty() {
            return self.show_upload_errors(errors, cx);
        }
        let host = &dropped.session.host;
        let words = uploaded
            .iter()
            .map(|(_, remote)| shell_word(remote))
            .collect::<Vec<_>>()
            .join(" ");
        let state = (self.current_session().as_ref() == Some(&dropped.session))
            .then(|| self.droppable_input(&dropped.input, cx))
            .flatten();
        let Some(state) = state else {
            // Not into another session's composer.
            if !errors.is_empty() {
                return self.show_upload_errors(errors, cx);
            }
            let kind = NoticeKind::UploadedNotInserted;
            let uploaded = Notice {
                host: Some(host.clone()),
                paths: Some(words),
                ..Notice::new(kind, ToastLevel::Success)
            };
            self.show_local_notice(uploaded.into(), cx);
            return;
        };
        let unchanged = state.read(cx).value().as_ref() == dropped.text.as_str();
        let range = if unchanged {
            dropped.range
        } else {
            let cursor = state.read(cx).cursor();
            cursor..cursor
        };
        insert_words(&state, &words, Some(range), window, cx);
        // The inserted paths say it worked; no notice then.
        if !errors.is_empty() {
            self.show_upload_errors(errors, cx);
        }
    }

    /// Shows the first of `errors` (with how many more there are) as an
    /// error notice.
    fn show_upload_errors(&mut self, errors: &[Notice], cx: &mut Context<Self>) {
        let Some(first) = errors.first() else {
            return;
        };
        let more = errors.len() as u64 - 1;
        let notice = Notice {
            more: (more > 0).then_some(more),
            ..first.clone()
        };
        self.show_local_notice(notice.into(), cx);
    }
}

/// `name` was not uploaded.
fn upload_failed(name: String) -> Notice {
    Notice {
        name: Some(name),
        ..Notice::new(NoticeKind::UploadFailed, ToastLevel::Error)
    }
}

/// What the files put into a textarea are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Files {
    /// The user's files (dropped, or chosen in an Open panel): kept.
    Originals,
    /// Copies made for this in the temporary directory (the iOS document
    /// and photo pickers'): removed once uploaded.
    #[cfg_attr(not(target_os = "ios"), allow(dead_code))]
    Copies,
}

impl Files {
    /// Removes `paths` when they are copies: files, and folders with what
    /// they hold. Only what is inside the temporary directory, whatever
    /// gave the paths.
    fn remove(self, paths: &[PathBuf]) {
        if self == Files::Originals {
            return;
        }
        let Ok(temp) = std::env::temp_dir().canonicalize() else {
            return;
        };
        for p in paths {
            let Ok(p) = p.canonicalize() else {
                continue;
            };
            if !p.starts_with(&temp) || p == temp {
                continue;
            }
            let removed = if p.is_dir() {
                std::fs::remove_dir_all(&p)
            } else {
                std::fs::remove_file(&p)
            };
            if let Err(e) = removed {
                eprintln!("babysit-app: removing {}: {e}", p.display());
            }
        }
    }
}

/// Where files were dropped while they upload.
struct Dropped {
    /// The textarea's id.
    input: String,
    /// The open session then.
    session: SessionRef,
    /// The textarea's text then.
    text: String,
    /// Its selection then.
    range: Range<usize>,
}

/// Inserts `words` into the textarea `state` in place of `range` (byte
/// offsets; its selection when `None`), after a space when it follows a
/// word, and with a space after it, and focuses it.
fn insert_words(
    state: &Entity<TextareaState>,
    words: &str,
    range: Option<Range<usize>>,
    window: &mut Window,
    cx: &mut App,
) {
    state.update(cx, |s, cx| {
        let text = s.value().to_string();
        let mut range = range.unwrap_or_else(|| s.selected_range());
        range.end = range.end.min(text.len());
        range.start = range.start.min(range.end);
        if !(text.is_char_boundary(range.start) && text.is_char_boundary(range.end)) {
            range = s.cursor()..s.cursor();
        }
        let after_word = text[..range.start]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_whitespace());
        let insert = if after_word {
            format!(" {words} ")
        } else {
            format!("{words} ")
        };
        s.focus(window, cx);
        s.set_selected_range(range, cx);
        s.replace(insert, window, cx);
    });
}

/// The name of a dropped file for notices.
fn display_name(path: &Path) -> String {
    upload::file_name(path).unwrap_or_else(|_| path.display().to_string())
}

/// What ⌃K, ⌃U and ⌃W cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kill {
    /// To the end of the line; the line break when at the end.
    ToLineEnd,
    /// To the start of the line; the line break before when at the start.
    ToLineStart,
    /// The word before the cursor and the spaces after it (readline's
    /// `unix-word-rubout`: words are separated by whitespace).
    WordBackward,
}

/// The byte range of `text` that `kill` cuts with the cursor at `cursor`.
pub(super) fn kill_range(text: &str, cursor: usize, kill: Kill) -> Range<usize> {
    let mut cursor = cursor.min(text.len());
    while !text.is_char_boundary(cursor) {
        cursor -= 1;
    }
    match kill {
        Kill::ToLineEnd => {
            let end = text[cursor..].find('\n').map_or(text.len(), |i| cursor + i);
            if end == cursor && cursor < text.len() {
                cursor..cursor + 1
            } else {
                cursor..end
            }
        }
        Kill::ToLineStart => {
            let start = text[..cursor].rfind('\n').map_or(0, |i| i + 1);
            if start == cursor && cursor > 0 {
                cursor - 1..cursor
            } else {
                start..cursor
            }
        }
        Kill::WordBackward => {
            let word_end = text[..cursor].trim_end().len();
            let start = text[..word_end]
                .char_indices()
                .rev()
                .find(|(_, c)| c.is_whitespace())
                .map_or(0, |(i, c)| i + c.len_utf8());
            start..cursor
        }
    }
}

/// Dropped files as text for the composer: absolute paths separated by
/// spaces, each quoted for a shell when it needs to be (as pi's terminal
/// interface receives dropped files).
pub(super) fn paths_text(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| shell_word(&p.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `s` as one shell word: as is when it has no whitespace or shell
/// metacharacters, else in single quotes.
fn shell_word(s: &str) -> String {
    const SPECIAL: &str = "'\"\\$`!*?[](){}<>|&;";
    if !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || SPECIAL.contains(c)) {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

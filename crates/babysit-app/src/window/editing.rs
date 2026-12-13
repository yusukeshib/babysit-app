//! Editing text fields beyond GPUI Kit: readline kill and yank keys, and
//! files dropped on a textarea.

use std::ops::Range;
use std::path::{Path, PathBuf};

use babysit_app_core::transport::SessionRef;
use babysit_app_core::ui::data::ViewNotice;
use babysit_app_core::ui::path::{self, Scope};
use babysit_app_core::upload;
use gpui_kit::component::input::TextareaState;
use gpui_kit::*;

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
        if paths.is_empty() || self.preview.is_some() {
            return;
        }
        let Some(state) = self.droppable_input(input, cx) else {
            return;
        };
        match self.current_session() {
            Some(session) if session.host != "local" => {
                self.upload_dropped(input, &state, session, paths, window, cx);
            }
            _ => {
                insert_words(&state, &paths_text(paths), None, window, cx);
                cx.notify();
            }
        }
    }

    /// The textarea `input` when files can be dropped into it: shown and
    /// enabled.
    fn droppable_input(&self, input: &str, cx: &App) -> Option<Entity<TextareaState>> {
        let values = self.input_values(cx);
        let scope = Scope::new(&self.data).with_input(&values);
        let mut shown = Vec::new();
        shown_textareas(&self.definition.layout, scope, &mut shown);
        let (_, props) = shown.into_iter().find(|(id, _)| id == input)?;
        if props
            .disabled
            .as_ref()
            .is_some_and(|d| path::condition(d, scope))
        {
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
    /// or the textarea no longer takes drops.
    fn upload_dropped(
        &mut self,
        input: &str,
        state: &Entity<TextareaState>,
        session: SessionRef,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = &self.engine else {
            return self.set_local_notice("no engine: nothing uploads here", cx);
        };
        let transport = engine.transport().clone();
        let mut errors = Vec::new();
        let mut files = Vec::new();
        for p in paths {
            if p.is_dir() {
                errors.push(format!(
                    "Couldn't upload {}: it is a folder; only files can be uploaded",
                    display_name(p)
                ));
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
                    let notice = ViewNotice::progress(format!("Uploading {name}…"));
                    progress = Some(match progress {
                        Some(id) => v.replace_local_notice(id, notice, cx),
                        None => v.show_local_notice(notice, cx),
                    });
                });
                let result = cx
                    .background_spawn({
                        let (transport, session) = (transport.clone(), session.clone());
                        async move { upload::send(&transport, &session, &path).await }
                    })
                    .await;
                match result {
                    Ok(remote) => uploaded.push((name, remote)),
                    Err(e) => errors.push(format!("Couldn't upload {name}: {e:#}")),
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
    /// names) and says how the upload went.
    fn finish_upload(
        &mut self,
        dropped: Dropped,
        uploaded: Vec<(String, String)>,
        errors: &[String],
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
            self.show_local_notice(
                ViewNotice::success(format!("Uploaded to {host} (not inserted): {words}")),
                cx,
            );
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
        if !errors.is_empty() {
            return self.show_upload_errors(errors, cx);
        }
        let what = match uploaded.as_slice() {
            [(name, _)] => name.clone(),
            more => format!("{} files", more.len()),
        };
        self.show_local_notice(
            ViewNotice::success(format!("Uploaded {what} to {host}")),
            cx,
        );
    }

    /// Shows the first of `errors` (with how many more there are) as an
    /// error notice.
    fn show_upload_errors(&mut self, errors: &[String], cx: &mut Context<Self>) {
        let Some(first) = errors.first() else {
            return;
        };
        let text = match errors.len() {
            1 => first.clone(),
            n => format!("{first} (and {} more)", n - 1),
        };
        self.show_local_notice(ViewNotice::error(text), cx);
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

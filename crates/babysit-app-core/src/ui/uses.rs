//! Which large raw fields of the data model a definition reads.
//!
//! Some fields of `$` are big copies of raw records that the built-in
//! definition never shows: a tool item's `args`, `partial` and `result`, an
//! assistant item's `blocks`, and a session row's `raw` (the babysit row,
//! often with a whole system prompt). Building, diffing and copying them on
//! every change cost more than the rest of the transcript together, so the
//! engine leaves them out unless the definition in use references them
//! ([`DataUses`], collected by [`super::check()`] from every binding,
//! condition and template). `$.outbox` (every session's outbox entries,
//! which the built-in definition does not show) is built the same way:
//! only for a client that reads it.

use serde::{Deserialize, Serialize};

use super::path::{Path, Root, Segment};
use super::{Template, TemplateMatch};

/// The optional raw fields a definition reads. A field left out of `$` is
/// absent (it evaluates to `null`); everything else is always present.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct DataUses {
    /// Tool items: `args` (the arguments as JSON).
    pub args: bool,
    /// Tool items: `partial` (the last partial result record).
    pub partial: bool,
    /// Tool items: `result` (the result record).
    pub result: bool,
    /// Tool items, without [`Self::result`]: `result` holding only the
    /// image blocks of its `content` (`{"content": [...]}`, absent without
    /// images), all that an `images` node on `item.result.content` shows.
    pub result_images: bool,
    /// Assistant items: `blocks` (the content blocks).
    pub blocks: bool,
    /// Session rows (`$.sessions`): `raw` (the babysit row).
    pub session_raw: bool,
    /// `$.outbox`: every session's outbox entries (null without it). Not a
    /// raw field, but one the built-in definition never reads (it shows
    /// the open session's, `$.session.outbox`): built only for a client
    /// that reads it.
    pub outbox: bool,
    /// `$.all_sessions`: every session babysit lists (null without it).
    pub all_sessions: bool,
}

impl Default for DataUses {
    /// Everything: what a client that did not say what it reads gets.
    fn default() -> Self {
        Self::ALL
    }
}

impl DataUses {
    /// Every optional field.
    pub const ALL: DataUses = DataUses {
        args: true,
        partial: true,
        result: true,
        result_images: true,
        blocks: true,
        session_raw: true,
        outbox: true,
        all_sessions: true,
    };
    /// No optional field.
    pub const NONE: DataUses = DataUses {
        args: false,
        partial: false,
        result: false,
        result_images: false,
        blocks: false,
        session_raw: false,
        outbox: false,
        all_sessions: false,
    };

    fn transcript_all(&mut self) {
        self.args = true;
        self.partial = true;
        self.result = true;
        self.result_images = true;
        self.blocks = true;
    }

    /// Notes the source of an `images` node, which shows only the image
    /// blocks of the list at `path`: on a tool result's `content`, only
    /// those blocks are needed ([`Self::result_images`]); anything else is
    /// read whole.
    pub(crate) fn note_images(&mut self, path: &Path) {
        use Segment::{Index, Key};
        let key = |s: &Segment, k: &str| matches!(s, Key(x) if x == k);
        let result_content = match (&path.root, path.segments.as_slice()) {
            (Root::Item, [r, c]) => key(r, "result") && key(c, "content"),
            (Root::Data, [cur, items, Index(_), r, c]) => {
                key(cur, "current") && key(items, "items") && key(r, "result") && key(c, "content")
            }
            _ => false,
        };
        if result_content {
            self.result_images = true;
        } else {
            self.note(path, true);
        }
    }

    /// An item field named `name` is read.
    fn field(&mut self, name: &str, transcript: bool, sessions: bool) {
        match name {
            "args" if transcript => self.args = true,
            "partial" if transcript => self.partial = true,
            "result" if transcript => {
                self.result = true;
                self.result_images = true;
            }
            "blocks" if transcript => self.blocks = true,
            "raw" if sessions => self.session_raw = true,
            _ => {}
        }
    }

    /// Notes a reference to `path`. `whole`: the value is shown or copied
    /// as a whole (a template string, `raw_json`, action arguments), so
    /// every field below it counts; otherwise (conditions, list sources)
    /// only the value itself matters.
    pub(crate) fn note(&mut self, path: &Path, whole: bool) {
        use Segment::{Index, Key};
        let key = |s: &Segment, k: &str| matches!(s, Key(x) if x == k);
        let segs = path.segments.as_slice();
        match path.root {
            // `item` is an item of any list (transcript, sessions, a menu's
            // `for_each`).
            Root::Item => match segs.first() {
                None if whole => *self = Self::ALL,
                Some(Key(k)) => self.field(k, true, true),
                _ => {}
            },
            Root::Data => match segs {
                [] if whole => *self = Self::ALL,
                [c] | [c, _] | [c, _, Index(_)] if whole && key(c, "current") => {
                    // `$.current`, `$.current.items`, `$.current.items[n]`
                    // (and other `$.current.x`, which hold no item).
                    if segs.len() == 1 || key(&segs[1], "items") {
                        self.transcript_all();
                    }
                }
                [c, i, Index(_), Key(k), ..] if key(c, "current") && key(i, "items") => {
                    self.field(k, true, false)
                }
                [s] | [s, Index(_)] if whole && key(s, "sessions") => self.session_raw = true,
                // Read at all (a condition on it, too).
                [o, ..] if key(o, "outbox") => self.outbox = true,
                [o, ..] if key(o, "all_sessions") => self.all_sessions = true,
                [s, Index(_), Key(k), ..] if key(s, "sessions") => self.field(k, false, true),
                _ => {}
            },
        }
    }

    /// Items without a template are shown as their whole JSON: the fields
    /// of a kind count unless some template takes every item of that kind.
    pub(crate) fn untemplated(&mut self, templates: &[Template]) {
        let covers = |kind: &str| {
            templates.iter().any(|t| {
                let TemplateMatch {
                    kind: k,
                    record_type,
                    when,
                } = &t.matcher;
                (k == "*" || k == kind) && record_type.is_none() && when.is_none()
            })
        };
        if !covers("tool") {
            self.args = true;
            self.partial = true;
            self.result = true;
            self.result_images = true;
        }
        if !covers("assistant") {
            self.blocks = true;
        }
        if !covers("session") {
            self.session_raw = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uses(paths: &[(&str, bool)]) -> DataUses {
        let mut u = DataUses::NONE;
        for (p, whole) in paths {
            u.note(&Path::parse(p).unwrap(), *whole);
        }
        u
    }

    #[test]
    fn references_select_fields() {
        assert_eq!(
            uses(&[("item.text", true), ("$.session.id", true)]),
            DataUses::NONE
        );
        assert_eq!(
            uses(&[("item.result.content", true)]),
            DataUses {
                result: true,
                result_images: true,
                ..DataUses::NONE
            }
        );
        // An `images` node on a result's content needs only its images;
        // on anything else it reads the value whole.
        let images = |p: &str| {
            let mut u = DataUses::NONE;
            u.note_images(&Path::parse(p).unwrap());
            u
        };
        let only_images = DataUses {
            result_images: true,
            ..DataUses::NONE
        };
        assert_eq!(images("item.result.content"), only_images);
        assert_eq!(images("$.current.items[0].result.content"), only_images);
        assert_eq!(
            images("item.partial.content"),
            DataUses {
                partial: true,
                ..DataUses::NONE
            }
        );
        assert_eq!(images("item.result"), uses(&[("item.result", true)]));
        // A condition on a field reads it too.
        assert_eq!(
            uses(&[("item.blocks", false)]),
            DataUses {
                blocks: true,
                ..DataUses::NONE
            }
        );
        assert_eq!(
            uses(&[("item.raw", false)]),
            DataUses {
                session_raw: true,
                ..DataUses::NONE
            }
        );
        assert_eq!(
            uses(&[("$.current.items[2].args", false)]),
            DataUses {
                args: true,
                ..DataUses::NONE
            }
        );
        assert_eq!(
            uses(&[("$.sessions[0].raw.cmd", true)]),
            DataUses {
                session_raw: true,
                ..DataUses::NONE
            }
        );
        // Shown whole: everything below.
        assert_eq!(uses(&[("item", true)]), DataUses::ALL);
        assert_eq!(uses(&[("$", true)]), DataUses::ALL);
        let t = uses(&[("$.current.items", true)]);
        assert!(t.args && t.partial && t.result && t.result_images && t.blocks && !t.session_raw);
        assert_eq!(uses(&[("$.current", true)]), t);
        assert_eq!(uses(&[("$.current.items[0]", true)]), t);
        assert_eq!(uses(&[("$.current.pi.queue", true)]), DataUses::NONE);
        assert!(uses(&[("$.sessions", true)]).session_raw);
        // `$.outbox` is there once read at all.
        for (p, whole) in [("$.outbox", false), ("$.outbox[0].text", true)] {
            assert_eq!(
                uses(&[(p, whole)]),
                DataUses {
                    outbox: true,
                    ..DataUses::NONE
                }
            );
        }
        // As a list source or a condition, a list or an item is not shown.
        assert_eq!(
            uses(&[
                ("$.current.items", false),
                ("$.sessions", false),
                ("item", false)
            ]),
            DataUses::NONE
        );
    }
}

//! Keys a definition binds: a button's or textarea's `shortcut`, and the
//! top-level `shortcuts` (see [`super::Shortcut`]).
//!
//! A key is written as GPUI writes keystrokes: modifiers, then the key,
//! joined by `-` (`cmd-n`, `cmd-shift-k`, `cmd-.`, `cmd--`). [`parse`]
//! checks one and gives its canonical form, which tells whether two keys
//! are the same.

/// Modifiers, in canonical order.
const MODIFIERS: [&str; 4] = ["ctrl", "alt", "shift", "cmd"];

/// Named keys (besides one printable character and `f1`–`f12`).
const NAMED: &[&str] = &[
    "enter",
    "escape",
    "tab",
    "space",
    "backspace",
    "delete",
    "up",
    "down",
    "left",
    "right",
    "home",
    "end",
    "pageup",
    "pagedown",
];

/// Keys the window keeps for itself, in canonical form: text editing in
/// text fields (GPUI Kit's and the readline keys), the text size, Settings…, quitting
/// and the macOS system keys, GPUI Kit's inspector and context menu keys.
/// A definition cannot bind them. (GPUI Kit's text fields also bind ⌘.,
/// ⌘F, ⇧⌘F, ⌘[ and ⌘] for code editors; the window's textareas do not
/// use them, so a definition can. It can bind the [`CARET_KEYS`] too.)
pub const RESERVED: &[&str] = &[
    // Text size.
    "cmd-=",
    "cmd-+",
    "shift-cmd-=",
    "cmd--",
    "cmd-0",
    // Settings…
    "cmd-,",
    // Quit, hide, hide others, minimize, full screen.
    "cmd-q",
    "cmd-h",
    "alt-cmd-h",
    "cmd-m",
    "ctrl-cmd-f",
    // Keyboard focus to the next / previous control (also out of a
    // textarea, where Tab indents).
    "ctrl-tab",
    "ctrl-shift-tab",
    // Text editing.
    "cmd-a",
    "cmd-c",
    "cmd-v",
    "cmd-x",
    "cmd-z",
    "shift-cmd-z",
    "cmd-enter",
    "cmd-backspace",
    "cmd-delete",
    "alt-left",
    "alt-right",
    "alt-backspace",
    "alt-delete",
    "alt-enter",
    "alt-shift-left",
    "alt-shift-right",
    "shift-cmd-left",
    "shift-cmd-right",
    "shift-cmd-up",
    "shift-cmd-down",
    "alt-cmd-up",
    "alt-cmd-down",
    "ctrl-backspace",
    "ctrl-shift-a",
    "ctrl-shift-e",
    "ctrl-cmd-space",
    // GPUI Kit's inspector and context menu.
    "alt-cmd-i",
    "shift-f10",
    // Readline keys of text fields.
    "ctrl-a",
    "ctrl-b",
    "ctrl-d",
    "ctrl-e",
    "ctrl-f",
    "ctrl-h",
    "ctrl-k",
    "ctrl-u",
    "ctrl-w",
    "ctrl-y",
];

/// Keys that move the caret in a text field (⌘← and ⌘→ to the line's start
/// and end, ⌘↑ and ⌘↓ to the text's), which a definition may bind too: the
/// window runs its binding only while focus is not in a text field or the
/// focused one is empty, and the caret moves otherwise.
pub const CARET_KEYS: &[&str] = &["cmd-left", "cmd-right", "cmd-up", "cmd-down"];

/// Keys GPUI Kit's text fields bind that a definition may bind: the
/// [`CARET_KEYS`], and ⌘[ and ⌘] (indenting in code editors). The
/// definition's binding comes first in a text field too (for the caret
/// keys, as [`CARET_KEYS`] says).
pub const TEXT_FIELD_KEYS: &[&str] = &[
    "cmd-left",
    "cmd-right",
    "cmd-up",
    "cmd-down",
    "cmd-[",
    "cmd-]",
];

/// The canonical form of `key` (modifiers in a fixed order), or why it
/// cannot be bound by the window (`shortcut`, `shortcuts`).
pub fn parse(key: &str) -> Result<String, String> {
    parse_in(key, false)
}

/// As [`parse`], for a key of a textarea's `keys` (bound while it has
/// focus): `escape` and `alt` with a named key (`alt-up`) are allowed too.
pub fn parse_focused(key: &str) -> Result<String, String> {
    parse_in(key, true)
}

fn parse_in(key: &str, focused: bool) -> Result<String, String> {
    let (mods, last) = if key == "-" {
        ("", "-")
    } else if let Some(mods) = key.strip_suffix("--") {
        (mods, "-")
    } else {
        match key.rsplit_once('-') {
            Some((mods, last)) => (mods, last),
            None => ("", key),
        }
    };
    if last.is_empty() {
        return Err(format!("`{key}` has no key after its modifiers"));
    }
    let mut seen = [false; MODIFIERS.len()];
    if !mods.is_empty() {
        for m in mods.split('-') {
            let Some(i) = MODIFIERS.iter().position(|x| *x == m) else {
                return Err(format!(
                    "unknown modifier `{m}` in `{key}` (modifiers: {})",
                    MODIFIERS.join(", ")
                ));
            };
            if seen[i] {
                return Err(format!("`{m}` twice in `{key}`"));
            }
            seen[i] = true;
        }
    }
    // Only the exact names GPUI gives the keys: integer parsing would also
    // take `f01` and `f+1`, which are different keys to the duplicate check
    // and never fire.
    let f_key = (1..=12).any(|n| last == format!("f{n}"));
    let char_key = last.chars().count() == 1
        && last
            .chars()
            .all(|c| c.is_ascii_graphic() && !c.is_ascii_uppercase());
    if !(f_key || char_key || NAMED.contains(&last)) {
        return Err(format!(
            "unknown key `{last}` in `{key}` (a lowercase letter, digit or punctuation, f1–f12, or {})",
            NAMED.join(", ")
        ));
    }
    // ctrl, alt, cmd: indices 0, 1 and 3. A textarea's own keys may also
    // be Esc, or a named key with alt (alt with a character types one).
    let named = NAMED.contains(&last);
    let focused_ok = focused && (last == "escape" || seen[1] && named);
    if !(seen[0] || seen[3] || f_key || focused_ok) {
        let hint = if focused {
            "add `cmd` or `ctrl` (or use `escape`, or `alt` with a named key)"
        } else {
            "add `cmd` or `ctrl`"
        };
        return Err(format!(
            "`{key}` would take a key typed into text fields: {hint}"
        ));
    }
    let mut out: Vec<&str> = MODIFIERS
        .iter()
        .zip(seen)
        .filter(|(_, s)| *s)
        .map(|(m, _)| *m)
        .collect();
    out.push(last);
    let canonical = out.join("-");
    if RESERVED.contains(&canonical.as_str()) {
        return Err(format!("`{key}` is a key the window keeps for itself"));
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_parse_to_one_form() {
        for (key, canonical) in [
            ("cmd-n", "cmd-n"),
            ("cmd-.", "cmd-."),
            ("cmd-f", "cmd-f"),
            ("cmd-shift-k", "shift-cmd-k"),
            ("shift-cmd-k", "shift-cmd-k"),
            ("ctrl-alt-enter", "ctrl-alt-enter"),
            ("f5", "f5"),
            ("shift-f12", "shift-f12"),
            ("ctrl-,", "ctrl-,"),
            ("cmd-shift--", "shift-cmd--"),
            ("cmd-left", "cmd-left"),
            ("cmd-down", "cmd-down"),
            ("cmd-[", "cmd-["),
            ("cmd-]", "cmd-]"),
        ] {
            assert_eq!(parse(key).as_deref(), Ok(canonical), "{key}");
        }
    }

    #[test]
    fn bad_keys_say_why() {
        for (key, why) in [
            ("n", "add `cmd` or `ctrl`"),
            ("shift-n", "add `cmd` or `ctrl`"),
            ("alt-b", "add `cmd` or `ctrl`"),
            ("cmd-", "no key"),
            ("cmd-N", "unknown key `N`"),
            ("cmd-return", "unknown key `return`"),
            ("command-n", "unknown modifier `command`"),
            ("cmd-cmd-n", "`cmd` twice"),
            ("cmd-c", "keeps for itself"),
            ("cmd-0", "keeps for itself"),
            ("ctrl-k", "keeps for itself"),
            ("cmd--", "keeps for itself"),
            ("shift-cmd-left", "keeps for itself"),
            ("alt-cmd-up", "keeps for itself"),
            ("f13", "unknown key `f13`"),
            ("f0", "unknown key `f0`"),
            ("f01", "unknown key `f01`"),
            ("f+1", "unknown key `f+1`"),
        ] {
            let err = parse(key).expect_err(key);
            assert!(err.contains(why), "{key}: {err}");
        }
    }

    #[test]
    fn a_textareas_keys_may_be_escape_or_alt_with_a_named_key() {
        assert_eq!(parse_focused("escape").as_deref(), Ok("escape"));
        assert_eq!(parse_focused("alt-up").as_deref(), Ok("alt-up"));
        assert_eq!(parse_focused("cmd-k").as_deref(), Ok("cmd-k"));
        for (key, why) in [
            ("up", "add `cmd` or `ctrl`"),
            ("alt-x", "add `cmd` or `ctrl`"),
            ("alt-left", "keeps for itself"),
            ("alt-enter", "keeps for itself"),
            ("ctrl-k", "keeps for itself"),
        ] {
            let err = parse_focused(key).expect_err(key);
            assert!(err.contains(why), "{key}: {err}");
        }
        assert!(parse("escape").is_err());
        assert!(parse("alt-up").is_err());
    }

    #[test]
    fn text_field_keys_are_canonical_and_bindable() {
        for k in TEXT_FIELD_KEYS {
            assert_eq!(parse(k).as_deref(), Ok(*k));
            assert_eq!(parse_focused(k).as_deref(), Ok(*k));
        }
        for k in CARET_KEYS {
            assert!(TEXT_FIELD_KEYS.contains(k), "{k}");
        }
    }

    #[test]
    fn reserved_keys_are_canonical() {
        for k in RESERVED {
            // Parsing a reserved key reports it as reserved, so its form is
            // the canonical one.
            let err = parse_focused(k).expect_err(k);
            assert!(err.contains("keeps for itself"), "{k}: {err}");
        }
    }
}

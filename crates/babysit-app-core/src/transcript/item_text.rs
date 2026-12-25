//! The complete text of a transcript item, or of one part of it, to copy,
//! select from or share ([`crate::engine::Action::ItemText`]).
//!
//! The data model's texts are cut for drawing (a tool's result at 200
//! lines, a raw record's rows, a collapsed preview): these never are. They
//! are made when asked for, so `$` does not carry them.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::data::{edit_diff, result_content_text, tool_command, tool_display_name};
use super::{Block, Item, ItemBody, ToolItem};

/// What of an item to take the text of.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ItemPart {
    /// The whole item: a message's text, an assistant message's thinking,
    /// reply and error, a tool block's name and status, arguments, diff,
    /// result and links, a dialog's question and answer, records as JSON.
    #[default]
    All,
    /// An assistant message's reply, as its Markdown source.
    Reply,
    /// An assistant message's thinking.
    Thinking,
    /// An assistant message's error (`<stop reason>: <error>`).
    Error,
    /// The command a tool call runs (its `command` argument).
    Command,
    /// A tool's result (the partial one while it runs).
    Result,
    /// An edit's changes as `- old` / `+ new` lines.
    Diff,
}

impl ItemPart {
    /// Its name in an action's `part`.
    pub fn name(self) -> &'static str {
        match self {
            ItemPart::All => "all",
            ItemPart::Reply => "reply",
            ItemPart::Thinking => "thinking",
            ItemPart::Error => "error",
            ItemPart::Command => "command",
            ItemPart::Result => "result",
            ItemPart::Diff => "diff",
        }
    }
}

/// The complete text of an item's part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemText {
    pub text: String,
    /// Code, output or JSON, to show monospaced; else text to read.
    pub code: bool,
}

impl Item {
    /// The complete text of `part` of the item; `None` when the item has
    /// no such part, or it is empty.
    pub fn text_of(&self, part: ItemPart) -> Option<ItemText> {
        let (text, code) = match (&self.body, part) {
            (ItemBody::User { text }, ItemPart::All) => (text.clone(), false),
            (
                ItemBody::Assistant {
                    blocks,
                    stop_reason,
                    error,
                    ..
                },
                part,
            ) => {
                let error = || {
                    let e = error.as_deref()?;
                    Some(format!("{}: {e}", stop_reason.as_deref().unwrap_or("")))
                };
                match part {
                    ItemPart::Reply => (blocks_text(blocks, false), false),
                    ItemPart::Thinking => (blocks_text(blocks, true), false),
                    ItemPart::Error => (error()?, true),
                    ItemPart::All => (
                        paragraphs([
                            blocks_text(blocks, true),
                            blocks_text(blocks, false),
                            error().unwrap_or_default(),
                        ]),
                        false,
                    ),
                    _ => return None,
                }
            }
            // A message without text shows nothing but its role: its
            // record says what it is.
            (ItemBody::Message { text, raw, .. }, ItemPart::All) => {
                if text.trim().is_empty() {
                    (pretty(raw), true)
                } else {
                    (text.clone(), false)
                }
            }
            (ItemBody::Tool(t), part) => (t.text_of(part)?, true),
            (ItemBody::Request { raw, response, .. }, ItemPart::All) => {
                (request_text(raw, response.as_deref()), false)
            }
            (ItemBody::Raw { records, .. }, ItemPart::All) => (
                records.iter().map(pretty).collect::<Vec<_>>().join("\n"),
                true,
            ),
            (ItemBody::Text { text }, ItemPart::All) => (text.clone(), true),
            (ItemBody::Notice { text, .. }, ItemPart::All) => (text.clone(), false),
            _ => return None,
        };
        (!text.trim().is_empty()).then_some(ItemText { text, code })
    }
}

impl ToolItem {
    /// The complete text of `part` (see [`ItemPart`]).
    fn text_of(&self, part: ItemPart) -> Option<String> {
        let args = self.args();
        let result = || {
            self.result
                .as_ref()
                .or(self.partial.as_ref())
                .map(result_content_text)
        };
        match part {
            ItemPart::Command => tool_command(args).map(str::to_owned),
            ItemPart::Result => result(),
            ItemPart::Diff => Some(edit_diff(args)),
            ItemPart::All => {
                let links: Vec<String> = self
                    .links
                    .iter()
                    .map(|l| format!("{}: {}", l.text, l.url))
                    .collect();
                Some(paragraphs([
                    format!(
                        "{} · {}",
                        tool_display_name(&self.tool_name),
                        self.status_text()
                    ),
                    if args.is_null() {
                        self.args_stream.clone()
                    } else {
                        pretty(args)
                    },
                    // The arguments have the edits' texts, but not the
                    // lines the block shows.
                    edit_diff(args),
                    result().unwrap_or_default(),
                    links.join("\n"),
                ]))
            }
            ItemPart::Reply | ItemPart::Thinking | ItemPart::Error => None,
        }
    }
}

/// The text (or thinking) blocks of an assistant message, joined.
pub(super) fn blocks_text(blocks: &[Block], thinking: bool) -> String {
    blocks
        .iter()
        .filter_map(|b| match b {
            Block::Text(t) if !thinking => Some(t.as_str()),
            Block::Thinking(t) if thinking => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n")
        .trim_end()
        .to_owned()
}

/// A dialog's fields as it shows them, then how it ended.
fn request_text(raw: &Value, response: Option<&str>) -> String {
    let field = |k: &str| match raw.get(k) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|o| o.as_str().map_or_else(|| o.to_string(), str::to_owned))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(v) => v.to_string(),
    };
    paragraphs([
        field("title"),
        field("message"),
        field("placeholder"),
        field("options"),
        field("prefill"),
        response.unwrap_or_default().to_owned(),
    ])
}

/// The parts that are not blank, a blank line between them.
fn paragraphs<const N: usize>(parts: [String; N]) -> String {
    parts
        .into_iter()
        .filter(|p| !p.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::super::{RawHead, ToolLink, ToolPhase, Transcript};
    use super::*;
    use crate::driver::NoticeLevel;
    use serde_json::json;

    fn item(body: ItemBody) -> Item {
        let mut t = Transcript::new();
        t.push(body);
        t.items.remove(0)
    }

    fn tool(name: &str, args: Value, result: Option<Value>) -> ToolItem {
        let mut t = ToolItem::new("c1".into(), name.into(), None, args, ToolPhase::Done);
        t.result = result;
        t
    }

    fn text(i: &Item, part: ItemPart) -> Option<String> {
        i.text_of(part).map(|t| t.text)
    }

    /// `n` numbered lines, more than the data model shows.
    fn lines(n: usize) -> String {
        (0..n)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_long_command_and_result_are_complete() {
        let (command, output) = (lines(700), lines(5_000));
        let i = item(ItemBody::Tool(Box::new(tool(
            "bash",
            json!({"command": command, "description": "Runs it"}),
            Some(json!({"content": [{"type": "text", "text": output}]})),
        ))));
        // The data model cuts the result it shows.
        let shown = i.to_value();
        assert!(shown["result_text"].as_str().unwrap().contains("more line"));
        assert_eq!(shown["has_command"], true);
        assert_eq!(text(&i, ItemPart::Command), Some(command.clone()));
        assert_eq!(text(&i, ItemPart::Result), Some(output.clone()));
        assert_eq!(text(&i, ItemPart::Diff), None);
        let all = i.text_of(ItemPart::All).unwrap();
        assert!(all.code);
        assert!(all.text.starts_with("bash · done\n\n{"), "{}", all.text);
        assert!(all.text.contains("Runs it"));
        assert!(all.text.contains(&command.replace('\n', "\\n")));
        assert!(all.text.ends_with(&output));
    }

    #[test]
    fn an_edit_has_a_complete_diff_and_no_command() {
        let new = lines(900);
        let i = item(ItemBody::Tool(Box::new(tool(
            "edit",
            json!({"path": "a.rs", "edits": [{"oldText": "old", "newText": new}]}),
            None,
        ))));
        assert_eq!(i.to_value()["has_command"], false);
        assert_eq!(text(&i, ItemPart::Command), None);
        assert_eq!(text(&i, ItemPart::Result), None);
        let diff = text(&i, ItemPart::Diff).unwrap();
        assert_eq!(diff.lines().count(), 901);
        assert!(diff.starts_with("- old\n+ line 0\n"));
        assert!(diff.ends_with("+ line 899"));
        let all = text(&i, ItemPart::All).unwrap();
        assert!(all.contains("\"path\": \"a.rs\"") && all.contains(&diff));
    }

    #[test]
    fn a_running_tool_gives_what_it_has() {
        let mut t = tool("bash", Value::Null, None);
        t.phase = ToolPhase::Running;
        t.args_stream = "{\"command\": \"ls".into();
        t.partial = Some(json!({"content": [{"type": "text", "text": "so far"}]}));
        t.links = vec![ToolLink {
            text: "log".into(),
            url: "https://x/1".into(),
        }];
        let i = item(ItemBody::Tool(Box::new(t)));
        assert_eq!(text(&i, ItemPart::Command), None);
        assert_eq!(text(&i, ItemPart::Result).as_deref(), Some("so far"));
        assert_eq!(
            text(&i, ItemPart::All).as_deref(),
            Some("bash · running…\n\n{\"command\": \"ls\n\nso far\n\nlog: https://x/1")
        );
    }

    #[test]
    fn an_assistant_message_has_its_reply_thinking_and_error() {
        let i = item(ItemBody::Assistant {
            blocks: vec![
                Block::Thinking("hm".into()),
                Block::Text("# Title\n\n**bold**".into()),
                Block::Text("more".into()),
            ],
            streaming: false,
            placeholder: false,
            stop_reason: Some("error".into()),
            error: Some("boom".into()),
        });
        // The reply is the Markdown source.
        assert_eq!(
            i.text_of(ItemPart::Reply),
            Some(ItemText {
                text: "# Title\n\n**bold**\n\nmore".into(),
                code: false
            })
        );
        assert_eq!(text(&i, ItemPart::Thinking).as_deref(), Some("hm"));
        assert_eq!(text(&i, ItemPart::Error).as_deref(), Some("error: boom"));
        assert_eq!(
            text(&i, ItemPart::All).as_deref(),
            Some("hm\n\n# Title\n\n**bold**\n\nmore\n\nerror: boom")
        );
        assert_eq!(text(&i, ItemPart::Result), None);
    }

    #[test]
    fn other_items_are_complete() {
        let user = lines(1_000);
        let i = item(ItemBody::User { text: user.clone() });
        assert_eq!(text(&i, ItemPart::All), Some(user));
        assert_eq!(text(&i, ItemPart::Reply), None);
        let i = item(ItemBody::Notice {
            level: NoticeLevel::Info,
            text: "note".into(),
            status: false,
        });
        assert_eq!(text(&i, ItemPart::All).as_deref(), Some("note"));
        // Every record of a group, whole.
        let mut t = Transcript::new();
        for n in 0..3 {
            let r = json!({"type": "new_thing", "n": n, "list": vec![n; 100]});
            let head = RawHead::of(&r);
            t.push_unknown(r, head);
        }
        assert_eq!(t.items.len(), 1);
        let raw = t.items[0].text_of(ItemPart::All).unwrap();
        assert!(raw.code);
        let read: Vec<Value> = serde_json::Deserializer::from_str(&raw.text)
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(read.len(), 3);
        assert_eq!(read[2]["list"].as_array().unwrap().len(), 100);
        // A message without text: its record.
        let i = item(ItemBody::Message {
            role: "custom".into(),
            text: String::new(),
            raw: json!({"role": "custom", "details": 1}),
        });
        assert!(text(&i, ItemPart::All).unwrap().contains("\"details\": 1"));
        let i = item(ItemBody::Request {
            request_id: "r".into(),
            method: "select".into(),
            timeout: None,
            raw: json!({"title": "Pick", "options": ["a", "b"]}),
            response: Some("answered: a".into()),
            in_run: false,
            expires_at: None,
            followed_at: None,
            elapsed: 0,
        });
        assert_eq!(
            text(&i, ItemPart::All).as_deref(),
            Some("Pick\n\na\nb\n\nanswered: a")
        );
    }
}

//! The transcript as the data model shows it (`$.current`): typed views of
//! the items and of the transcript's state. They serialize to `$` and give
//! the data model schema (`ui::data`) its types, so the two cannot differ.
//!
//! Every item has `key` and `kind` first, in that order, then its fields.
//! Optional raw fields ([`DataUses`]) are left out (not `null`) unless the
//! client wants them.

use std::borrow::Cow;
use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use super::content::ContentBlock;
use super::request::Ended;
use super::{
    Block, Item, ItemBody, NoticeAbout, ToolItem, ToolLink, ToolPhase, Transcript, one_line,
    tool_description,
};
use crate::agent::AgentData;
use crate::driver::NoticeLevel;
use crate::ui::DataUses;
use crate::ui::data::const_str;

/// `null`, for fields that borrow a value that may be absent.
static NULL: Value = Value::Null;

const_str!(UserKind = "user");
const_str!(AssistantKind = "assistant");
const_str!(MessageKind = "message");
const_str!(ToolKind = "tool");
const_str!(RequestItemKind = "request");
const_str!(RawKind = "raw");
const_str!(TextKind = "text");
const_str!(NoticeKind = "notice");
const_str!(TextBlockType = "text");
const_str!(ThinkingBlockType = "thinking");
const_str!(ToolCallBlockType = "toolCall");

/// A transcript item; `kind` picks the component and decides the other
/// fields. `key` is stable.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ItemData<'a> {
    User(UserItem<'a>),
    Assistant(AssistantItem<'a>),
    Message(MessageItem<'a>),
    Tool(Box<ToolItemData<'a>>),
    Request(RequestItem<'a>),
    Raw(RawItem<'a>),
    Text(TextItem<'a>),
    Notice(NoticeItem<'a>),
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct UserItem<'a> {
    key: u64,
    kind: UserKind,
    text: &'a str,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AssistantItem<'a> {
    key: u64,
    kind: AssistantKind,
    /// Has text, thinking or an error, or is streaming and has no tool
    /// call yet (false for a message that only holds tool calls, streaming
    /// or not).
    has_content: bool,
    text: String,
    thinking: String,
    /// The content blocks (`{type: text|thinking|toolCall, ...}`).
    /// Only when the UI reads them (see plugins.md).
    #[serde(skip_serializing_if = "Option::is_none")]
    blocks: Option<Vec<BlockData<'a>>>,
    /// Still streaming.
    streaming: bool,
    /// Created mid-stream before its message_start was seen.
    placeholder: bool,
    stop_reason: Option<&'a str>,
    error: Option<&'a str>,
}

/// A content block of an assistant message.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum BlockData<'a> {
    Text {
        #[serde(rename = "type")]
        block_type: TextBlockType,
        text: &'a str,
    },
    Thinking {
        #[serde(rename = "type")]
        block_type: ThinkingBlockType,
        text: &'a str,
    },
    ToolCall {
        #[serde(rename = "type")]
        block_type: ToolCallBlockType,
        id: &'a str,
        name: &'a str,
        /// The argument JSON text.
        arguments: &'a str,
    },
    /// Any other block, as pi sent it.
    Other(&'a Value),
}

/// Another message (system, bashExecution, custom, ...).
#[derive(Debug, Serialize, JsonSchema)]
pub struct MessageItem<'a> {
    key: u64,
    kind: MessageKind,
    role: &'a str,
    text: &'a str,
    /// Sent for the model only (`display: false`), which pi's terminal
    /// interface does not show: the app shows it dimmed.
    model_only: bool,
    /// The record.
    record: &'a Value,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ToolItemData<'a> {
    key: u64,
    kind: ToolKind,
    tool_call_id: &'a str,
    tool_name: &'a str,
    /// The arguments (`Null` while they stream). Only when the
    /// definition reads them (see plugins.md).
    #[serde(skip_serializing_if = "Option::is_none")]
    args: Option<&'a Value>,
    /// The arguments as pretty JSON, or the streamed argument text.
    args_text: Cow<'a, str>,
    /// How many lines `args_text` leaves out: more than 0, and its last
    /// line says so.
    args_more_lines: usize,
    /// One line from the arguments: the `description`, else the
    /// command, path, ..., else the first string, else the first list of
    /// strings (joined with `, `), else the arguments as JSON.
    summary: String,
    /// The path of the file the summary names (a `path` or `file_path`
    /// argument, in full; empty when the summary is something else). A
    /// `text` node's `file` makes it downloadable (see plugins.md).
    file: &'a str,
    /// The purpose the call states in a `description` argument (any
    /// tool's), trimmed; empty when none. A described call has no
    /// collapsed preview: collapsed, it is the header alone.
    description: &'a str,
    /// Links the tool's latest result carrying `details.links` gave
    /// (`[{text, url}]`, partial or final result; empty: none). Show them
    /// with a `spans` node: each is a run that opens its `url`.
    links: &'a [ToolLink],
    /// There are links.
    has_links: bool,
    /// streaming, pending, running, done, error, interrupted.
    status: &'static str,
    /// Not finished yet.
    running: bool,
    /// Finished (done, error or interrupted).
    done: bool,
    interrupted: bool,
    /// Finished without an error.
    succeeded: bool,
    /// The latest partial result as sent by pi. Only when the
    /// definition reads it (see plugins.md).
    #[serde(skip_serializing_if = "Option::is_none")]
    partial: Option<&'a Value>,
    /// The final result as sent by pi, when the UI reads
    /// `result`. When it reads only `result.content` with an `images`
    /// node, `{"content": [...]}` with just the image blocks, and absent
    /// without images (see plugins.md).
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<ToolResultData<'a>>,
    /// Text of the result (or partial result), at most 200 lines.
    result_text: String,
    /// How many lines `result_text` leaves out: more than 0, and its last
    /// line says so.
    result_more_lines: usize,
    /// The lines of `result_text` that stand for an image, in plain words
    /// there. Absent without one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    result_image_lines: Vec<ImageLine>,
    /// The file `result_text` is the content of (pi's `read`, without an
    /// error), whose language highlights it (a `text` node's `language`);
    /// empty for other results.
    result_file: &'a str,
    /// First line of the result text.
    result_preview: String,
    /// The result is an error.
    is_error: bool,
    duration_ms: Option<u64>,
    /// `85 ms`, `1.2 s`.
    duration: Option<String>,
    /// There is a diff (an edit). The built-in UI opens such a
    /// block until the user collapses it.
    has_diff: bool,
    /// edit: the changes as `- old` / `+ new` lines.
    diff_text: &'a str,
    /// How many lines `diff_text` leaves out: more than 0, and its last
    /// line says so.
    diff_more_lines: usize,
    /// The result has image blocks (show them with an `images` node on
    /// `item.result.content`).
    has_images: bool,
}

/// A tool item's `result`.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ToolResultData<'a> {
    /// The result record as sent (`null` before it arrives).
    Full(&'a Value),
    /// Only the image blocks of its `content`.
    Images { content: Vec<&'a Value> },
}

/// A request the agent waits on the user for (kind `request`): pi's
/// extension dialogs (`extension_ui_request`); see [`crate::agent::request`].
#[derive(Debug, Serialize, JsonSchema)]
pub struct RequestItem<'a> {
    key: u64,
    kind: RequestItemKind,
    /// The request id the response must carry.
    request_id: &'a str,
    /// select, confirm, input, editor, ...
    method: &'a str,
    /// Request fields.
    title: &'a Value,
    message: &'a Value,
    options: &'a Value,
    /// The options joined with ` · `.
    options_text: String,
    /// input: the request's `placeholder`.
    input_placeholder: &'a Value,
    prefill: &'a Value,
    timeout_ms: &'a Value,
    /// One flag per method, for conditions.
    is_select: bool,
    is_confirm: bool,
    is_input: bool,
    is_editor: bool,
    /// input or editor: the answer is text.
    is_text: bool,
    /// select: one entry per option, to answer with (e.g. a loop
    /// of buttons running `answer_dialog`); empty for other methods.
    choices: Vec<DialogChoice<'a>>,
    /// How it ended, null while pending: how the app answered
    /// (`cancelled`, `confirmed: true`, `answered: <value>`), `closed` (the
    /// run it was asked in settled or the session ended: pi no longer
    /// waits) or `timed out`.
    response: Option<String>,
    /// What `response` says; null while pending.
    ended: Option<&'a Ended>,
    /// pi waits for the answer. A dialog with a timeout is `timed out`
    /// once pi has resolved it on its own.
    pending: bool,
    /// The request record.
    record: &'a Value,
}

/// An option of a `select` dialog (`item.choices`).
#[derive(Debug, Serialize, JsonSchema)]
pub struct DialogChoice<'a> {
    /// The dialog's request id (for `answer_dialog`).
    request_id: &'a str,
    /// The option, as the answer's `value`.
    value: String,
    /// Its position among the options.
    index: usize,
}

/// Records shown as they are: those the transcript shows no other way
/// (unknown ones, and those such as `turn_start` that change nothing else
/// in it). Consecutive records of one label for one reason are grouped.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RawItem<'a> {
    key: u64,
    kind: RawKind,
    /// The record type.
    #[serde(rename = "type")]
    record_type: &'a Value,
    /// What it is headed with: the record type, or what its agent heads
    /// it with (pi: an `entry_appended`'s entry type, e.g. `usage`;
    /// Claude: a `system` record's `system/<subtype>`).
    label: &'a str,
    /// The last record's fields but its type, as one line of compact
    /// JSON (empty when there are none).
    preview: &'a str,
    /// Why it is shown raw.
    reason: &'a str,
    /// How many records, whether more than one, all of them and the
    /// last one.
    count: usize,
    grouped: bool,
    records: &'a [Value],
    record: &'a Value,
}

/// A line that is not JSON.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TextItem<'a> {
    key: u64,
    kind: TextKind,
    text: &'a str,
}

/// A message from the app (e.g. a failed command).
#[derive(Debug, Serialize, JsonSchema)]
pub struct NoticeItem<'a> {
    key: u64,
    kind: NoticeKind,
    /// info, warning, error, with one flag per level.
    level: NoticeLevel,
    is_warning: bool,
    is_info: bool,
    is_error: bool,
    /// What it says: the agent's or an extension's own text, or the app's
    /// plain words for `about`.
    text: &'a str,
    /// What it says, when the app words it; absent for a text that came
    /// from elsewhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    about: Option<&'a NoticeAbout>,
}

/// [`Transcript::to_value`]: the transcript without the engine's fields
/// (`prepended`, the `earlier` row).
#[derive(Serialize)]
struct TranscriptData<'a> {
    items: Vec<ItemData<'a>>,
    streaming: bool,
    #[serde(flatten)]
    sections: AgentData<'a>,
}

impl Transcript {
    /// JSON view of the transcript for UI bindings (`$.current` without
    /// the engine's fields), with every optional field.
    pub fn to_value(&self) -> Value {
        self.to_value_with(DataUses::ALL)
    }

    /// [`Self::to_value`] with only the optional fields in `uses`.
    pub fn to_value_with(&self, uses: DataUses) -> Value {
        let data = TranscriptData {
            items: self.items.iter().map(|i| i.data(uses)).collect(),
            streaming: self.streaming,
            sections: self.agent_data(),
        };
        serde_json::to_value(data).expect("the transcript serializes")
    }
}

impl Item {
    /// JSON view used by UI bindings, with every optional field. `kind`
    /// picks the component.
    pub fn to_value(&self) -> Value {
        self.to_value_with(DataUses::ALL)
    }

    /// [`Self::to_value`] with only the optional fields in `uses`.
    pub fn to_value_with(&self, uses: DataUses) -> Value {
        serde_json::to_value(self.data(uses)).expect("an item serializes")
    }

    /// The item as `$` shows it, with only the optional fields in `uses`.
    pub fn data(&self, uses: DataUses) -> ItemData<'_> {
        let key = self.key;
        match &self.body {
            ItemBody::User { text } => ItemData::User(UserItem {
                key,
                kind: UserKind,
                text,
            }),
            ItemBody::Assistant {
                blocks,
                streaming,
                placeholder,
                stop_reason,
                error,
            } => {
                let joined = |thinking: bool| {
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
                };
                let text = joined(false);
                let thinking = joined(true);
                ItemData::Assistant(AssistantItem {
                    key,
                    kind: AssistantKind,
                    // A streaming message shows that it streams until a
                    // tool call starts: from there its tool item shows
                    // the progress, and a message without text or
                    // thinking would show only a lone `…` above it.
                    has_content: !text.is_empty()
                        || !thinking.is_empty()
                        || error.is_some()
                        || (*streaming
                            && !blocks.iter().any(|b| matches!(b, Block::ToolCall { .. }))),
                    text,
                    thinking,
                    blocks: uses
                        .blocks
                        .then(|| blocks.iter().map(Block::data).collect()),
                    streaming: *streaming,
                    placeholder: *placeholder,
                    stop_reason: stop_reason.as_deref(),
                    error: error.as_deref(),
                })
            }
            ItemBody::Message { role, text, raw } => ItemData::Message(MessageItem {
                key,
                kind: MessageKind,
                role,
                text,
                model_only: raw.get("display").and_then(Value::as_bool) == Some(false),
                record: raw,
            }),
            ItemBody::Tool(t) => ItemData::Tool(Box::new(t.data(key, uses))),
            ItemBody::Request {
                request_id,
                method,
                raw,
                response,
                ..
            } => {
                let field = |k: &str| raw.get(k).unwrap_or(&NULL);
                let option_texts: Vec<String> = raw
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .map(|o| o.as_str().map_or_else(|| o.to_string(), str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let options = option_texts.join(" · ");
                let choices = if method == "select" {
                    option_texts
                        .into_iter()
                        .enumerate()
                        .map(|(index, value)| DialogChoice {
                            request_id,
                            value,
                            index,
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                ItemData::Request(RequestItem {
                    key,
                    kind: RequestItemKind,
                    request_id,
                    method,
                    title: field("title"),
                    message: field("message"),
                    options: field("options"),
                    options_text: options,
                    input_placeholder: field("placeholder"),
                    prefill: field("prefill"),
                    timeout_ms: field("timeout"),
                    is_select: method == "select",
                    is_confirm: method == "confirm",
                    is_input: method == "input",
                    is_editor: method == "editor",
                    is_text: matches!(method.as_str(), "input" | "editor"),
                    choices,
                    response: response.as_ref().map(Ended::plain),
                    ended: response.as_ref(),
                    pending: response.is_none(),
                    record: raw,
                })
            }
            ItemBody::Raw {
                records,
                reason,
                label,
                preview,
                ..
            } => {
                let last = records.last().unwrap_or(&NULL);
                ItemData::Raw(RawItem {
                    key,
                    kind: RawKind,
                    record_type: last.get("type").unwrap_or(&NULL),
                    label,
                    preview,
                    reason,
                    count: records.len(),
                    grouped: records.len() > 1,
                    records,
                    record: last,
                })
            }
            ItemBody::Text { text } => ItemData::Text(TextItem {
                key,
                kind: TextKind,
                text,
            }),
            ItemBody::Notice {
                level, text, about, ..
            } => ItemData::Notice(NoticeItem {
                key,
                kind: NoticeKind,
                level: *level,
                is_warning: *level == NoticeLevel::Warning,
                is_info: *level == NoticeLevel::Info,
                is_error: *level == NoticeLevel::Error,
                text,
                about: about.as_ref(),
            }),
        }
    }
}

impl ToolItem {
    fn data(&self, key: u64, uses: DataUses) -> ToolItemData<'_> {
        let args = self.args();
        // Made once per arguments, not on every view of the item.
        let derived = self.derived();
        let (args_text, args_more_lines) = if args.is_null() {
            let (text, more) = cap_lines(&self.args_stream, 200, 20_000);
            (Cow::Owned(text), more)
        } else {
            (
                Cow::Borrowed(derived.args_text.as_str()),
                derived.args_more_lines,
            )
        };
        let result_text = self
            .result
            .as_ref()
            .or(self.partial.as_ref())
            .map(result_content_text)
            .unwrap_or_default();
        let (result_text, mut result_image_lines) = result_text;
        let (capped_result, result_more_lines) = cap_lines(&result_text, 200, 20_000);
        let kept = result_text.lines().count() - result_more_lines;
        result_image_lines.retain(|i| i.line <= kept);
        let duration = self.duration_ms.map(format_duration);
        let images: Vec<&Value> = self
            .result
            .as_ref()
            .and_then(|r| r.get("content"))
            .and_then(Value::as_array)
            .map(|c| c.iter().filter(|b| b["type"] == "image").collect())
            .unwrap_or_default();
        let has_images = !images.is_empty();
        let result = if uses.result {
            Some(ToolResultData::Full(self.result.as_ref().unwrap_or(&NULL)))
        } else if uses.result_images && has_images {
            // Only what an `images` node on `result.content` shows.
            Some(ToolResultData::Images { content: images })
        } else {
            None
        };
        let Summary {
            text: summary,
            file,
        } = tool_summary(args, &self.args_stream);
        ToolItemData {
            key,
            kind: ToolKind,
            tool_call_id: &self.tool_call_id,
            tool_name: &self.tool_name,
            args: uses.args.then_some(args),
            args_text,
            args_more_lines,
            summary,
            file,
            description: tool_description(args).unwrap_or(""),
            links: &self.links,
            has_links: !self.links.is_empty(),
            status: self.status(),
            running: !self.phase.is_finished(),
            done: self.phase.is_finished(),
            interrupted: self.phase == ToolPhase::Interrupted,
            succeeded: self.phase == ToolPhase::Done && !self.is_error,
            partial: uses.partial.then(|| self.partial.as_ref().unwrap_or(&NULL)),
            result,
            result_text: capped_result,
            result_more_lines,
            result_image_lines,
            result_file: if self.tool_name == "read" && !self.is_error {
                file
            } else {
                ""
            },
            result_preview: one_line(&result_text, 120),
            is_error: self.is_error,
            duration_ms: self.duration_ms,
            duration,
            has_diff: derived.has_diff,
            diff_text: &derived.diff_text,
            diff_more_lines: derived.diff_more_lines,
            has_images,
        }
    }
}

impl Block {
    fn data(&self) -> BlockData<'_> {
        match self {
            Block::Text(text) => BlockData::Text {
                block_type: TextBlockType,
                text,
            },
            Block::Thinking(text) => BlockData::Thinking {
                block_type: ThinkingBlockType,
                text,
            },
            Block::ToolCall {
                id,
                name,
                arguments,
            } => BlockData::ToolCall {
                block_type: ToolCallBlockType,
                id,
                name,
                arguments,
            },
            Block::Other(v) => BlockData::Other(v),
        }
    }
}

/// At most `max_lines` lines and about `max_chars` bytes of `s`, with a
/// last line on what was left out, and how many lines that is. A first line longer than `max_chars` is cut
/// (`…`) rather than dropped.
pub(crate) fn cap_lines(s: &str, max_lines: usize, max_chars: usize) -> (String, usize) {
    let total = s.lines().count();
    let mut out = String::new();
    let mut shown = 0;
    for l in s.lines() {
        if shown == max_lines {
            break;
        }
        if out.len() + l.len() > max_chars {
            if shown == 0 {
                let mut end = max_chars.min(l.len());
                while !l.is_char_boundary(end) {
                    end -= 1;
                }
                out.push_str(&l[..end]);
                out.push('…');
                shown = 1;
            }
            break;
        }
        if shown > 0 {
            out.push('\n');
        }
        out.push_str(l);
        shown += 1;
    }
    if shown < total {
        out.push_str(&format!("\n… ({} more lines)", total - shown));
    }
    (out, total - shown)
}

/// A tool call's one-line summary (see [`tool_summary`]).
struct Summary<'a> {
    text: String,
    /// See `ToolItemData::file`.
    file: &'a str,
}

/// A one-line description of a tool call from its arguments: the
/// description it states (see [`tool_description`]), else its command,
/// path, pattern, ...
fn tool_summary<'a>(args: &'a Value, stream: &str) -> Summary<'a> {
    if let Some(d) = tool_description(args) {
        return Summary {
            text: one_line(d, 120),
            file: "",
        };
    }
    /// The fields a summary comes from, in order.
    const KEYS: &[&str] = &[
        "command",
        "path",
        "file_path",
        "pattern",
        "query",
        "url",
        "description",
    ];
    /// The fields that name a file.
    const FILE_KEYS: &[&str] = &["path", "file_path"];
    let (s, file) = match args {
        Value::Object(o) => KEYS
            .iter()
            .find_map(|k| {
                let v = o.get(*k).and_then(Value::as_str)?;
                Some((v, FILE_KEYS.contains(k).then_some(v)))
            })
            .map(|(v, file)| (v.to_owned(), file))
            .or_else(|| {
                o.values()
                    .find_map(Value::as_str)
                    .map(|v| (v.to_owned(), None))
            })
            .or_else(|| o.values().find_map(string_list).map(|v| (v, None)))
            .unwrap_or_else(|| (args.to_string(), None)),
        Value::Null => (stream.to_owned(), None),
        other => (other.to_string(), None),
    };
    Summary {
        text: one_line(&s, 120),
        file: file.map(str::trim).unwrap_or(""),
    }
}

/// A tool call's duration: `107 ms`, `6.0 s` under a minute, else as the
/// session list shows ages (`26m 34s`, `1h 58m`).
pub(crate) fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else if ms < 59_950 {
        format!("{:.1} s", ms as f64 / 1000.)
    } else {
        crate::sessions::duration_text((ms + 500) / 1000)
    }
}

/// A line of a tool result's text that stands for an image.
#[derive(Debug, Serialize, JsonSchema)]
struct ImageLine {
    /// From 1.
    line: usize,
    mime_type: String,
}

/// Text of a tool result's `content` blocks, and its lines that stand for
/// an image.
fn result_content_text(r: &Value) -> (String, Vec<ImageLine>) {
    let mut images = Vec::new();
    let text = match r.get("content") {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => {
            let mut out = String::new();
            let mut line = 1;
            for (i, b) in a.iter().cloned().map(ContentBlock::from_value).enumerate() {
                if i > 0 {
                    out.push('\n');
                    line += 1;
                }
                let text = match b {
                    ContentBlock::Text { text } => text,
                    ContentBlock::Image { mime_type } => {
                        let text = format!("[image {mime_type}]");
                        images.push(ImageLine { line, mime_type });
                        text
                    }
                    other => other.value().to_string(),
                };
                line += text.matches('\n').count();
                out.push_str(&text);
            }
            out
        }
        Some(other) => other.to_string(),
    };
    (text, images)
}

impl ToolItem {
    fn status(&self) -> &'static str {
        match self.phase {
            ToolPhase::Streaming => "streaming",
            ToolPhase::Pending => "pending",
            ToolPhase::Running => "running",
            ToolPhase::Done if self.is_error => "error",
            ToolPhase::Done => "done",
            ToolPhase::Interrupted => "interrupted",
        }
    }
}

/// An array of strings joined with `, ` (`None` for anything else, or an
/// empty array).
fn string_list(v: &Value) -> Option<String> {
    let a = v.as_array().filter(|a| !a.is_empty())?;
    let parts: Option<Vec<&str>> = a.iter().map(Value::as_str).collect();
    Some(parts?.join(", "))
}

/// How long [`edit_diff`] may take to compare an edit call's lines, all
/// its edits together.
pub const EDIT_DIFF_TIMEOUT: Duration = Duration::from_millis(100);

/// An edit call's changes as a diff of lines: `- ` a line only the old
/// text has, `+ ` one only the new text has, `  ` (two spaces) one both
/// have (as context), a blank line between edits. In each run of changed
/// lines the removed ones come before the added ones. Empty for other
/// calls. Reads `edits: [{oldText, newText}]` or top-level `oldText` /
/// `newText`. Edits whose lines take longer than [`EDIT_DIFF_TIMEOUT`] to
/// compare in all get a coarser diff (still every line, but fewer of them
/// matched as unchanged) instead of holding up the view.
pub fn edit_diff(args: &Value) -> String {
    let pair = |e: &Value| {
        let old = e.get("oldText").or_else(|| e.get("old_string"))?.as_str()?;
        let new = e.get("newText").or_else(|| e.get("new_string"))?.as_str()?;
        Some((old.to_owned(), new.to_owned()))
    };
    let edits: Vec<(String, String)> = match args.get("edits").and_then(Value::as_array) {
        Some(a) => a.iter().filter_map(pair).collect(),
        None => pair(args).into_iter().collect(),
    };
    let deadline = Instant::now() + EDIT_DIFF_TIMEOUT;
    edits
        .iter()
        .map(|(old, new)| {
            let (old, new): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
            similar::TextDiff::configure()
                .deadline(deadline)
                .diff_slices(&old, &new)
                .iter_all_changes()
                .map(|c| {
                    let mark = match c.tag() {
                        similar::ChangeTag::Delete => "- ",
                        similar::ChangeTag::Insert => "+ ",
                        similar::ChangeTag::Equal => "  ",
                    };
                    format!("{mark}{}", c.value())
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn summary_joins_a_list_of_strings() {
        let a = json!({"paths": ["a", "b"]});
        let s = tool_summary(&a, "");
        assert_eq!(s.text, "a, b");
        // A string field still wins over a list.
        let a = json!({"paths": ["a"], "code": "x"});
        let s = tool_summary(&a, "");
        assert_eq!(s.text, "x");
        // A list of other values stays JSON.
        let a = json!({"ids": [1, 2]});
        let s = tool_summary(&a, "");
        assert_eq!(s.text, r#"{"ids":[1,2]}"#);
    }
}

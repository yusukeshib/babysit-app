//! The transcript as the data model shows it (`$.current`): typed views of
//! the items and of the transcript's state. They serialize to `$` and give
//! the data model schema (`ui::data`) its types, so the two cannot differ.
//!
//! Every item has `key` and `kind` first, in that order, then its fields.
//! Optional raw fields ([`DataUses`]) are left out (not `null`) unless the
//! client's definition reads them.

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use super::preview::tool_preview;
use super::{
    Block, ExtensionState, Item, ItemBody, NoticeLevel, Queue, ToolItem, ToolLink, ToolPhase,
    Transcript, block_value, one_line, tool_description,
};
use crate::ansi;
use crate::pi::rpc::ContentBlock;
use crate::ui::DataUses;
use crate::ui::Tint;
use crate::ui::data::const_str;

/// `null`, for fields that borrow a value that may be absent.
static NULL: Value = Value::Null;

const_str!(UserKind = "user");
const_str!(AssistantKind = "assistant");
const_str!(MessageKind = "message");
const_str!(ToolKind = "tool");
const_str!(ExtensionUiKind = "extension_ui");
const_str!(RawKind = "raw");
const_str!(TextKind = "text");
const_str!(NoticeKind = "notice");
const_str!(TextBlockType = "text");
const_str!(ThinkingBlockType = "thinking");
const_str!(ToolCallBlockType = "toolCall");

/// A transcript item; `kind` picks the template and decides the other
/// fields. `key` is stable.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ItemData<'a> {
    User(UserItem<'a>),
    Assistant(AssistantItem<'a>),
    Message(MessageItem<'a>),
    Tool(Box<ToolItemData<'a>>),
    ExtensionUi(ExtensionUiItem<'a>),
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
    /// Only when the definition reads them (see ui-definition.md).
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
    /// definition reads them (see ui-definition.md).
    #[serde(skip_serializing_if = "Option::is_none")]
    args: Option<&'a Value>,
    /// The arguments as pretty JSON, or the streamed argument text.
    args_text: String,
    /// One line from the arguments: the `description`, else the
    /// command, path, ...
    summary: String,
    /// The summary is code (a command, a pattern, or arguments without a
    /// field to show), not text to read (a description, path, query or
    /// URL): the default definition shows it monospaced.
    summary_is_code: bool,
    /// The path of the file the summary names (a `path` or `file_path`
    /// argument, in full; empty when the summary is something else). A
    /// `text` node's `file` makes it downloadable (see ui-definition.md).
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
    /// The `url` of the one link when the result carries exactly one
    /// (for a definition that makes the summary that link); empty
    /// otherwise. The default definition shows every link apart
    /// (`links`) and leaves the summary plain.
    summary_url: &'a str,
    /// The links to show apart from the summary: all of `links` when
    /// there are two or more, none when there is one (`summary_url`
    /// carries it) or none.
    links_shown: &'a [ToolLink],
    /// streaming, pending, running, done, error, interrupted.
    status: &'static str,
    /// `running…`, `1.2 s`, `error · 85 ms`, `interrupted`, ...
    status_text: String,
    /// Not finished yet.
    running: bool,
    /// Finished (done, error or interrupted).
    done: bool,
    interrupted: bool,
    /// Finished without an error.
    succeeded: bool,
    /// The latest partial result as sent by pi. Only when the
    /// definition reads it (see ui-definition.md).
    #[serde(skip_serializing_if = "Option::is_none")]
    partial: Option<&'a Value>,
    /// The final result as sent by pi, when the definition reads
    /// `result`. When it reads only `result.content` with an `images`
    /// node, `{"content": [...]}` with just the image blocks, and absent
    /// without images (see ui-definition.md).
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<ToolResultData<'a>>,
    /// Text of the result (or partial result), at most 200 lines.
    result_text: String,
    /// First line of the result text.
    result_preview: String,
    /// The result is an error.
    is_error: bool,
    duration_ms: Option<u64>,
    /// `85 ms`, `1.2 s`.
    duration: Option<String>,
    /// shell (pi's `bash`), file (pi's `read`, `edit`, `write`, `grep`,
    /// `find`, `ls`) or other (any other tool), with one flag per kind.
    /// The default definition shows every tool name alike.
    tool_kind: &'static str,
    kind_shell: bool,
    kind_file: bool,
    kind_other: bool,
    /// There is a diff (an edit). The default definition opens such a
    /// block until the user collapses it.
    has_diff: bool,
    /// edit: the changes as `- old` / `+ new` lines.
    diff_text: String,
    /// What the block shows while collapsed, per tool mostly as pi's
    /// terminal interface does (bash: the last 5 output lines, write: the
    /// first 10 content lines, find / ls: the first 20 result lines, read,
    /// edit and grep: none, others: the first 10; a call with a
    /// `description`: none; see `reducer::preview`). Empty: none.
    preview_text: String,
    /// `... (N more lines)`, or `... (N earlier lines)` when
    /// `preview_tail`; empty when nothing was left out.
    preview_hint: String,
    /// `preview_text` is the end of the output: the hint goes above it.
    preview_tail: bool,
    /// The file `preview_text` is the content of (a `write`'s), whose
    /// language highlights it (a `text` node's `language`); empty when the
    /// preview is a result.
    preview_file: &'a str,
    /// `preview_hint` when it goes above / below the lines, else empty.
    preview_hint_above: String,
    preview_hint_below: String,
    /// There is a preview (`preview_text` or `preview_hint`).
    has_preview: bool,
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

/// A dialog an extension asked for (`extension_ui_request`).
#[derive(Debug, Serialize, JsonSchema)]
pub struct ExtensionUiItem<'a> {
    key: u64,
    kind: ExtensionUiKind,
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
    /// select: one entry per option, to answer with (e.g. a `for_each`
    /// of buttons running `answer_dialog`); empty for other methods.
    choices: Vec<DialogChoice<'a>>,
    /// How it ended, null while pending: how the app answered
    /// (`cancelled`, `confirmed: true`, `answered: <value>`), `closed` (the
    /// run it was asked in settled or the session ended: pi no longer
    /// waits) or `timed out`.
    response: Option<&'a str>,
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

/// Records shown as JSON: consecutive unknown records of one type are
/// grouped.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RawItem<'a> {
    key: u64,
    kind: RawKind,
    /// The record type.
    #[serde(rename = "type")]
    record_type: &'a Value,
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
    text: &'a str,
}

/// What extensions set with setStatus / setWidget / setTitle.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ExtensionData<'a> {
    /// From setStatus.
    statuses: Vec<StatusData<'a>>,
    /// The status texts joined with ` · `.
    status_text: String,
    /// From setWidget.
    widgets: Vec<WidgetData<'a>>,
    /// Lines of the widgets placed above / below the editor.
    widgets_above_text: String,
    widgets_below_text: String,
    /// Last setTitle.
    title: Option<&'a str>,
    /// There is a status or an above-editor widget to show.
    visible: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct StatusData<'a> {
    key: &'a str,
    text: &'a str,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct WidgetData<'a> {
    key: &'a str,
    lines: &'a [String],
    /// aboveEditor or belowEditor.
    placement: &'static str,
}

/// `$.current.footer`: the status line under the composer (see
/// [`Transcript::footer_data`]).
#[derive(Debug, Serialize, JsonSchema)]
pub struct FooterData {
    /// The line's runs in order (show them with a `spans` node).
    spans: Vec<SpanData>,
    /// The line as plain text (empty: nothing to show).
    text: String,
}

/// A run of a `spans` node's text.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct SpanData {
    pub text: String,
    /// A link: clicking the text opens it.
    pub url: Option<String>,
    /// A system color that means something (e.g. orange for a warning).
    pub tint: Option<Tint>,
    /// Less important (a separator): tertiary label.
    pub quiet: bool,
}

/// Pending steering and follow-up messages (`queue_update`).
#[derive(Debug, Serialize, JsonSchema)]
pub struct QueueData<'a> {
    steering: &'a [String],
    follow_up: &'a [String],
    /// One line per message (first line of each).
    steering_text: String,
    follow_up_text: String,
    /// Every queued message on a line of its own (its first line, cut at
    /// 200 characters), as pi's TUI lists them: `Steering: …` lines, then
    /// `Follow-up: …` lines.
    text: String,
    /// Something is queued.
    pending: bool,
}

/// [`Transcript::to_value`]: the transcript without the engine's fields
/// (`prepended`, the `earlier` row).
#[derive(Serialize)]
struct TranscriptData<'a> {
    items: Vec<ItemData<'a>>,
    streaming: bool,
    state: &'a Value,
    stats: crate::pi::stats::StatsData,
    extension: ExtensionData<'a>,
    footer: FooterData,
    queue: QueueData<'a>,
}

impl Transcript {
    /// `$.current.stats`: pi's footer status line.
    pub fn stats_data(&self) -> crate::pi::stats::StatsData {
        crate::pi::stats::data(
            self.session_stats.as_ref(),
            self.state.as_ref(),
            &self.observed,
        )
    }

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
            state: self.state_value(),
            stats: self.stats_data(),
            extension: self.extension_data(),
            footer: self.footer_data(),
            queue: self.queue_data(),
        };
        serde_json::to_value(data).expect("the transcript serializes")
    }

    /// Last `get_state` data, `null` before any.
    pub fn state_value(&self) -> &Value {
        self.state.as_ref().unwrap_or(&NULL)
    }

    /// `$.current.extension`.
    pub fn extension_data(&self) -> ExtensionData<'_> {
        let ext: &ExtensionState = &self.extension;
        // One-line below-editor widgets are on the footer line instead.
        let widget_text = |below: bool| {
            ext.widgets
                .values()
                .filter(|w| w.below == below && !(below && w.lines.len() == 1))
                .flat_map(|w| w.lines.iter().map(|l| ansi::strip(l)))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let status_text = ext
            .statuses
            .values()
            .map(|s| ansi::strip(s))
            .collect::<Vec<_>>()
            .join(" · ");
        let above = widget_text(false);
        let below = widget_text(true);
        ExtensionData {
            statuses: ext
                .statuses
                .iter()
                .map(|(k, v)| StatusData { key: k, text: v })
                .collect(),
            visible: !status_text.is_empty() || !above.is_empty(),
            status_text,
            widgets: ext
                .widgets
                .iter()
                .map(|(k, w)| WidgetData {
                    key: k,
                    lines: &w.lines,
                    placement: if w.below {
                        "belowEditor"
                    } else {
                        "aboveEditor"
                    },
                })
                .collect(),
            widgets_above_text: above,
            widgets_below_text: below,
            title: ext.title.as_deref(),
        }
    }

    /// `$.current.footer`: the status line under the composer, as pi's
    /// footer orders it: pi's stats (the context usage tinted orange over
    /// 70 % and red over 90 %, as pi does), then the extensions' statuses
    /// sorted by key and joined with a space (pi's order), then the
    /// below-editor widgets of one line. The groups are separated by a
    /// quiet ` · `. Escape sequences in extension texts are dropped;
    /// OSC 8 hyperlinks keep their URL.
    pub fn footer_data(&self) -> FooterData {
        let stats = self.stats_data();
        let mut spans: Vec<SpanData> = Vec::new();
        let plain = |text: String| SpanData {
            text,
            url: None,
            tint: None,
            quiet: false,
        };
        if !stats.usage_text.is_empty() {
            spans.push(plain(format!("{} ", stats.usage_text)));
        }
        if !stats.context_text.is_empty() {
            spans.push(SpanData {
                tint: if stats.context_error {
                    Some(Tint::Red)
                } else if stats.context_warning {
                    Some(Tint::Orange)
                } else {
                    None
                },
                ..plain(stats.context_text.clone())
            });
        }
        let ext = &self.extension;
        let groups = [
            ext.statuses.values().collect::<Vec<_>>(),
            ext.widgets
                .values()
                .filter(|w| w.below && w.lines.len() == 1)
                .map(|w| &w.lines[0])
                .collect(),
        ];
        for group in groups {
            let mut first = true;
            for text in group {
                // pi's sanitizeStatusText: one line.
                let text = text.replace(['\r', '\n', '\t'], " ");
                let runs = ansi::runs(&text);
                if runs.iter().all(|r| r.text.trim().is_empty()) {
                    continue;
                }
                if first && !spans.is_empty() {
                    spans.push(SpanData {
                        quiet: true,
                        ..plain(" · ".into())
                    });
                } else if !first {
                    spans.push(plain(" ".into()));
                }
                first = false;
                spans.extend(runs.into_iter().map(|r| SpanData {
                    url: r.url,
                    ..plain(r.text)
                }));
            }
        }
        FooterData {
            text: spans.iter().map(|s| s.text.as_str()).collect(),
            spans,
        }
    }

    /// `$.current.queue`.
    pub fn queue_data(&self) -> QueueData<'_> {
        let q: &Queue = &self.queue;
        let lines = |q: &[String]| {
            q.iter()
                .map(|m| one_line(m, 200))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let text = q
            .steering
            .iter()
            .map(|m| format!("Steering: {}", one_line(m, 200)))
            .chain(
                q.follow_up
                    .iter()
                    .map(|m| format!("Follow-up: {}", one_line(m, 200))),
            )
            .collect::<Vec<_>>()
            .join("\n");
        QueueData {
            text,
            steering: &q.steering,
            follow_up: &q.follow_up,
            steering_text: lines(&q.steering),
            follow_up_text: lines(&q.follow_up),
            pending: !q.steering.is_empty() || !q.follow_up.is_empty(),
        }
    }
}

impl Item {
    /// JSON view used by UI bindings, with every optional field. `kind`
    /// selects the template.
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
                record: raw,
            }),
            ItemBody::Tool(t) => ItemData::Tool(Box::new(t.data(key, uses))),
            ItemBody::ExtensionDialog {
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
                ItemData::ExtensionUi(ExtensionUiItem {
                    key,
                    kind: ExtensionUiKind,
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
                    response: response.as_deref(),
                    pending: response.is_none(),
                    record: raw,
                })
            }
            ItemBody::Raw { records, reason } => {
                let last = records.last().unwrap_or(&NULL);
                ItemData::Raw(RawItem {
                    key,
                    kind: RawKind,
                    record_type: last.get("type").unwrap_or(&NULL),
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
            ItemBody::Notice { level, text, .. } => ItemData::Notice(NoticeItem {
                key,
                kind: NoticeKind,
                level: *level,
                is_warning: *level == NoticeLevel::Warning,
                is_info: *level == NoticeLevel::Info,
                is_error: *level == NoticeLevel::Error,
                text,
            }),
        }
    }
}

impl ToolItem {
    fn data(&self, key: u64, uses: DataUses) -> ToolItemData<'_> {
        let args_text = if self.args.is_null() {
            self.args_stream.clone()
        } else {
            serde_json::to_string_pretty(&self.args).unwrap_or_default()
        };
        let result_text = self
            .result
            .as_ref()
            .or(self.partial.as_ref())
            .map(result_content_text)
            .unwrap_or_default();
        let duration = self.duration_ms.map(format_duration);
        let status_text = match self.phase {
            ToolPhase::Streaming => "preparing…".to_owned(),
            ToolPhase::Pending => "waiting…".to_owned(),
            ToolPhase::Running => "running…".to_owned(),
            ToolPhase::Interrupted => "interrupted".to_owned(),
            ToolPhase::Done => match (&duration, self.is_error) {
                (Some(d), true) => format!("error · {d}"),
                (Some(d), false) => d.clone(),
                (None, true) => "error".to_owned(),
                (None, false) => "done".to_owned(),
            },
        };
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
        let tool_kind = tool_kind(&self.tool_name);
        let Summary {
            text: summary,
            is_code: summary_is_code,
            file,
        } = tool_summary(&self.args, &self.args_stream);
        let diff = edit_diff(&self.args);
        let preview = tool_preview(&self.tool_name, &self.args, &result_text, self.is_error);
        ToolItemData {
            key,
            kind: ToolKind,
            tool_call_id: &self.tool_call_id,
            tool_name: &self.tool_name,
            args: uses.args.then_some(&self.args),
            args_text: cap_lines(&args_text, 200, 20_000),
            summary,
            summary_is_code,
            file,
            description: tool_description(&self.args).unwrap_or(""),
            links: &self.links,
            has_links: !self.links.is_empty(),
            summary_url: match self.links.as_slice() {
                [one] => &one.url,
                _ => "",
            },
            links_shown: match self.links.as_slice() {
                [_] => &[],
                all => all,
            },
            status: self.status(),
            status_text,
            running: !self.phase.is_finished(),
            done: self.phase.is_finished(),
            interrupted: self.phase == ToolPhase::Interrupted,
            succeeded: self.phase == ToolPhase::Done && !self.is_error,
            partial: uses.partial.then(|| self.partial.as_ref().unwrap_or(&NULL)),
            result,
            result_text: cap_lines(&result_text, 200, 20_000),
            result_preview: one_line(&result_text, 120),
            is_error: self.is_error,
            duration_ms: self.duration_ms,
            duration,
            tool_kind,
            kind_shell: tool_kind == "shell",
            kind_file: tool_kind == "file",
            kind_other: tool_kind == "other",
            has_diff: !diff.is_empty(),
            diff_text: cap_lines(&diff, 200, 20_000),
            has_preview: !preview.text.is_empty() || !preview.hint.is_empty(),
            preview_text: preview.text,
            preview_hint_above: if preview.tail {
                preview.hint.clone()
            } else {
                String::new()
            },
            preview_hint_below: if preview.tail {
                String::new()
            } else {
                preview.hint.clone()
            },
            preview_hint: preview.hint,
            preview_tail: preview.tail,
            preview_file: if preview.of_file { file } else { "" },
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
/// note on what was left out. A first line longer than `max_chars` is cut
/// (`…`) rather than dropped.
pub(super) fn cap_lines(s: &str, max_lines: usize, max_chars: usize) -> String {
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
    out
}

/// A tool call's one-line summary (see [`tool_summary`]).
struct Summary<'a> {
    text: String,
    /// See `ToolItemData::summary_is_code`.
    is_code: bool,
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
            is_code: false,
            file: "",
        };
    }
    /// The fields a summary comes from, in order, and whether each is code.
    const KEYS: &[(&str, bool)] = &[
        ("command", true),
        ("path", false),
        ("file_path", false),
        ("pattern", true),
        ("query", false),
        ("url", false),
        ("description", false),
    ];
    /// The fields that name a file.
    const FILE_KEYS: &[&str] = &["path", "file_path"];
    let (s, is_code, file) = match args {
        Value::Object(o) => KEYS
            .iter()
            .find_map(|(k, code)| {
                let v = o.get(*k).and_then(Value::as_str)?;
                Some((v, *code, FILE_KEYS.contains(k).then_some(v)))
            })
            .or_else(|| o.values().find_map(Value::as_str).map(|v| (v, true, None)))
            .map(|(v, code, file)| (v.to_owned(), code, file))
            .unwrap_or_else(|| (args.to_string(), true, None)),
        Value::Null => (stream.to_owned(), true, None),
        other => (other.to_string(), true, None),
    };
    Summary {
        text: one_line(&s, 120),
        is_code,
        file: file.map(str::trim).unwrap_or(""),
    }
}

pub(super) fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.1} s", ms as f64 / 1000.)
    }
}

/// Text of a tool result's `content` blocks.
fn result_content_text(r: &Value) -> String {
    let Some(c) = r.get("content") else {
        return String::new();
    };
    match c {
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .cloned()
            .map(ContentBlock::from_value)
            .map(|b| match b {
                ContentBlock::Text { text } => text,
                ContentBlock::Image { mime_type } => format!("[image {mime_type}]"),
                other => block_value(&other).to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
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

/// What one of pi's built-in tools does, for coloring its name: `shell`
/// (`bash`), `file` (`read`, `edit`, `write`, `grep`, `find`, `ls`), and
/// `other` for every other tool (e.g. ones extensions add).
pub fn tool_kind(name: &str) -> &'static str {
    match name {
        "bash" => "shell",
        "read" | "edit" | "write" | "grep" | "find" | "ls" => "file",
        _ => "other",
    }
}

/// An edit call's changes as a diff of lines: `- ` a line only the old
/// text has, `+ ` one only the new text has, `  ` (two spaces) one both
/// have (as context), a blank line between edits. In each run of changed
/// lines the removed ones come before the added ones. Empty for other
/// calls. Reads `edits: [{oldText, newText}]` or top-level `oldText` /
/// `newText`.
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
    edits
        .iter()
        .map(|(old, new)| {
            let (old, new): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
            similar::TextDiff::from_slices(&old, &new)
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

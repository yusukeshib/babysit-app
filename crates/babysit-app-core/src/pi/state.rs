//! What only a pi transcript keeps besides its items ([`PiState`]: the
//! status line's data, extension state, the queue, and the reducer's
//! streaming bookkeeping), held by the transcript as its agent state
//! ([`crate::agent::AgentState::Pi`]), and the `$.current` sections made
//! from it ([`PiState::sections`]).

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use crate::agent::{AgentSections, AgentState};
use crate::ansi;
use crate::transcript::{Transcript, one_line};
use crate::ui::Tint;

/// `null`, for fields that borrow a value that may be absent.
static NULL: Value = Value::Null;

/// A pi transcript's own state.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PiState {
    /// Last `get_state` data.
    pub state: Option<Value>,
    /// Last `get_session_stats` data (see [`crate::pi::stats`]).
    pub session_stats: Option<Value>,
    /// The models of the last `get_available_models` answer, in pi's
    /// order; `None` before one (or from a pi without the command).
    pub models: Option<Vec<PiModel>>,
    /// The levels of the last `get_available_thinking_levels` answer: the
    /// current model's, so `None` again once the model changes, until the
    /// next answer.
    pub thinking_levels: Option<Vec<String>>,
    /// What the transcript tells about the status line: the context the
    /// latest assistant message used and its model (see
    /// [`crate::pi::stats`]).
    pub observed: crate::pi::stats::Observed,
    /// Extension `setStatus` / `setWidget` / `setTitle` state.
    pub extension: ExtensionState,
    /// Pending steering and follow-up messages (`queue_update`).
    pub queue: Queue,
    /// Index of the assistant message between its `message_start` (or the
    /// first `message_update` of a stream joined mid-message) and its
    /// `message_end`.
    pub(crate) open_assistant: Option<usize>,
    /// Index of the message of another role between its `message_start`
    /// and `message_end`. Kept apart from `open_assistant`, so a message of
    /// another role that starts while the assistant streams does not make
    /// the assistant message lose track of its item.
    pub(crate) in_flight: Option<usize>,
    /// Whether a run was active before the first line is not known (a
    /// replay that starts inside the output, see
    /// [`Transcript::run_state_unknown`]), and no run boundary came since.
    pub(crate) run_unknown: bool,
}

/// What extensions set through fire-and-forget UI requests.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExtensionState {
    /// `setStatus` texts by `statusKey`.
    pub statuses: BTreeMap<String, String>,
    /// `setWidget` lines by `widgetKey`.
    pub widgets: BTreeMap<String, Widget>,
    /// Last `setTitle`.
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Widget {
    pub lines: Vec<String>,
    /// `widgetPlacement: "belowEditor"` (default is above the editor).
    pub below: bool,
}

/// A model pi offers (the fields of its Model object the app shows).
#[derive(Debug, Clone, PartialEq)]
pub struct PiModel {
    pub provider: String,
    pub id: String,
    /// Its display name, if pi gives one.
    pub name: Option<String>,
}

impl PiModel {
    /// From one of pi's Model objects; `None` without a provider or id.
    pub fn from_value(v: &Value) -> Option<Self> {
        let text = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        Some(PiModel {
            provider: text("provider")?,
            id: text("id")?,
            name: text("name"),
        })
    }

    /// Its option value ([`crate::pi::agent::model_value`]).
    pub fn value(&self) -> String {
        crate::pi::agent::model_value(&self.provider, &self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Queue {
    pub steering: Vec<String>,
    pub follow_up: Vec<String>,
}

impl ExtensionState {
    /// Nothing set (for an agent without extensions).
    pub const EMPTY: ExtensionState = ExtensionState {
        statuses: BTreeMap::new(),
        widgets: BTreeMap::new(),
        title: None,
    };
}

impl Queue {
    /// Nothing queued (for an agent without a queue).
    pub const EMPTY: Queue = Queue {
        steering: Vec::new(),
        follow_up: Vec::new(),
    };
}

impl Transcript {
    /// The transcript's pi state. Only for a pi transcript (pi's reducer
    /// applies pi's lines only to those, see [`crate::agent::AgentLine`]):
    /// panics on another agent's.
    pub fn pi(&self) -> &PiState {
        match &self.agent {
            AgentState::Pi(p) => p,
            other => panic!("the pi state of a {:?} transcript", other.agent()),
        }
    }

    /// See [`Self::pi`].
    pub fn pi_mut(&mut self) -> &mut PiState {
        match &mut self.agent {
            AgentState::Pi(p) => p,
            other => panic!("the pi state of a {:?} transcript", other.agent()),
        }
    }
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
/// [`PiState::footer_data`]).
#[derive(Debug, Serialize, JsonSchema)]
pub struct FooterData {
    /// The line's runs in order (show them with a `spans` node).
    spans: Vec<SpanData>,
    /// The line as plain text (empty: nothing to show).
    text: String,
}

impl FooterData {
    /// The line made of `spans`.
    pub(crate) fn from_spans(spans: Vec<SpanData>) -> Self {
        FooterData {
            text: spans.iter().map(|s| s.text.as_str()).collect(),
            spans,
        }
    }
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

impl PiState {
    /// The run is over: no message is open any more.
    pub(crate) fn settle(&mut self) {
        self.in_flight = None;
        self.open_assistant = None;
    }

    /// The status line `old` had from command responses (`get_state`,
    /// `get_session_stats`), when this state read none.
    pub(crate) fn keep_status_of(&mut self, old: &PiState) {
        if self.state.is_none() {
            self.state.clone_from(&old.state);
        }
        if self.session_stats.is_none() {
            self.session_stats.clone_from(&old.session_stats);
        }
        if self.models.is_none() {
            self.models.clone_from(&old.models);
        }
        // The levels belong to the model they were asked for: kept only
        // while the model is the same.
        if self.thinking_levels.is_none() && self.model_value() == old.model_value() {
            self.thinking_levels.clone_from(&old.thinking_levels);
        }
    }

    /// The model may have changed from the one of option value `before`:
    /// when it did, the thinking levels known are the old model's.
    pub(crate) fn model_changed_from(&mut self, before: Option<String>) {
        if self.model_value() != before {
            self.thinking_levels = None;
        }
    }

    /// The current model (`get_state`'s `model`), if known.
    fn model(&self) -> Option<&Value> {
        self.state
            .as_ref()
            .and_then(|s| s.get("model"))
            .filter(|m| m.is_object())
    }

    /// The current model's option value, if known.
    pub(crate) fn model_value(&self) -> Option<String> {
        self.model()
            .and_then(PiModel::from_value)
            .map(|m| m.value())
    }

    /// `$.current.model_settings`: the model and thinking level of the
    /// last `get_state` (and later changes pi reported), and the options of
    /// the last `get_available_models` and `get_available_thinking_levels`.
    /// The thinking level shows for a model with `reasoning` only, as pi's
    /// footer shows it (`thinking off` when off).
    pub(crate) fn model_settings(&self) -> crate::agent::ModelSettingsData {
        use crate::agent::{ModelChoice, ModelOption, ThinkingChoice, ThinkingOption};
        let model = self.model();
        let current = model.and_then(PiModel::from_value);
        let current_value = current.as_ref().map(PiModel::value);
        let reasoning = model
            .and_then(|m| m.get("reasoning"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let level = self
            .state
            .as_ref()
            .and_then(|s| s.get("thinkingLevel"))
            .and_then(Value::as_str)
            .unwrap_or("off");
        let thinking = (current.is_some() && reasoning).then(|| ThinkingChoice {
            value: level.to_owned(),
            label: if level == "off" {
                "thinking off".to_owned()
            } else {
                level.to_owned()
            },
        });
        let models = self
            .models
            .iter()
            .flatten()
            .map(|m| {
                let value = m.value();
                ModelOption {
                    checked: current_value.as_ref() == Some(&value),
                    value,
                    id: m.id.clone(),
                    label: m.name.clone().unwrap_or_else(|| m.id.clone()),
                    group: m.provider.clone(),
                }
            })
            .collect();
        let thinking_levels = match &thinking {
            Some(t) => self
                .thinking_levels
                .iter()
                .flatten()
                .map(|l| ThinkingOption {
                    value: l.clone(),
                    label: l.clone(),
                    checked: *l == t.value,
                })
                .collect(),
            None => Vec::new(),
        };
        crate::agent::ModelSettingsData {
            model: current.map(|m| ModelChoice {
                value: m.value(),
                label: m.name.clone().unwrap_or_else(|| m.id.clone()),
                qualified_id: format!("{}/{}", m.provider, m.id),
                id: m.id,
            }),
            thinking,
            models,
            thinking_levels,
        }
    }

    /// The `$.current` sections: `state`, `stats`, `extension`, `footer`
    /// and `queue`.
    pub(crate) fn sections(&self) -> AgentSections<'_> {
        AgentSections {
            state: self.state_value(),
            stats: self.stats_data(),
            extension: self.extension_data(),
            footer: self.footer_data(),
            queue: self.queue_data(),
            model_settings: self.model_settings(),
        }
    }

    /// `$.current.stats`: pi's footer status line.
    pub fn stats_data(&self) -> crate::pi::stats::StatsData {
        crate::pi::stats::data(
            self.session_stats.as_ref(),
            self.state.as_ref(),
            &self.observed,
        )
    }

    /// Last `get_state` data, `null` before any.
    pub fn state_value(&self) -> &Value {
        self.state.as_ref().unwrap_or(&NULL)
    }

    /// `$.current.extension`.
    pub fn extension_data(&self) -> ExtensionData<'_> {
        self.extension.data()
    }

    /// `$.current.queue`.
    pub fn queue_data(&self) -> QueueData<'_> {
        self.queue.data()
    }
}

impl ExtensionState {
    /// `$.current.extension`.
    pub fn data(&self) -> ExtensionData<'_> {
        let ext = self;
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
}

impl PiState {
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
        if !stats.cost_text.is_empty() {
            spans.push(plain(format!("{} ", stats.cost_text)));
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
        FooterData::from_spans(spans)
    }
}

impl Queue {
    /// `$.current.queue`.
    pub fn data(&self) -> QueueData<'_> {
        let q: &Queue = self;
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

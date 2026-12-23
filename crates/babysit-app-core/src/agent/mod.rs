//! Agent backends: what the engine and the view need to know about the
//! coding agent a session runs, without knowing which one it is.
//!
//! A backend provides:
//!
//! - detection ([`detect`]): which agent a list row runs and who may write
//!   to it ([`SessionClass`]), from its command line;
//! - capabilities ([`Capabilities`]): what the view may offer for it (the
//!   `$.session.can_*` flags) and what the engine sends it;
//! - the control path ([`ControlPath`]): how a controlled session is
//!   followed and written to;
//! - reading: the records its transcript omits (duplicates of what it
//!   shows, the only records it does not show), left out by the generic
//!   reading of output ([`crate::tail`]) when it can
//!   ([`AgentId::transcript_skip`]);
//! - parsing ([`AgentLine`]): each line parsed once, with what the engine
//!   needs to know about it ([`LineFacts`]) and how it changes the
//!   transcript ([`AgentLine::apply`]);
//! - command encoding ([`AgentCommand`] into [`Encoded`]) and reading what
//!   the agent answers ([`CommandResponse`], [`AgentId::queue_taken`]), and
//!   what a raw command from the definition is ([`RawKind`]);
//! - its own transcript state ([`AgentState`]) and what `$.current` shows
//!   of it ([`AgentData`]): the status line in a common shape
//!   ([`status`]), the model settings in a common shape
//!   ([`ModelSettingsData`]: the model and thinking level, and the options
//!   the agent reported for them; the app has none of its own), and the
//!   agent's own section (`$.current.pi`, `$.current.claude`).
//!
//! Dispatch is a closed enum ([`AgentId`]) matched in the functions here:
//! no trait objects and no generic parameters on the engine. The
//! implementations live with the agent's own code (pi's in [`crate::pi`],
//! e.g. [`crate::pi::agent`]; the Claude Code example's in
//! [`crate::claude`]).
//!
//! Requests the agent waits on the user for (pi's extension dialogs) run
//! through the neutral seam of [`request`] ([`PendingRequest`],
//! [`RequestScan`], [`Answer`], [`AgentCommand::Answer`], items of kind
//! `request`), gated by [`Capabilities::dialogs`]. Still pi-only: the
//! attached driver of a controlled session ([`run_attached`], pi's
//! [`crate::pi::sync`]).

pub mod detect;
pub mod request;
pub mod status;

use std::cell::RefCell;
use std::rc::Rc;

use anyhow::Result;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

pub use self::detect::detect;
pub use self::request::{Answer, PendingRequest, RequestScan};
use self::status::{FooterData, StatsData};
use crate::claude::ClaudeData;
use crate::claude::ClaudeState;
use crate::driver::EndSignal;
use crate::pi::state::{PiData, PiState};
pub use crate::pi::sync::Command;
use crate::pi::sync::{Start, SyncState};
use crate::transcript::Transcript;
use crate::transcript::request::RequestHead;
use crate::transport::{SessionRef, Transport};
use crate::update::Update;
use crate::wake::Wake;

/// The agents the app knows (`pi`, `claude` in actions and data).
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Hash,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AgentId {
    /// `pi --mode rpc` ([`crate::pi`]), the default.
    #[default]
    Pi,
    /// Claude Code in stream-json mode ([`crate::claude`]), the second
    /// backend.
    Claude,
}

/// Who may write to an agent's session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Access {
    /// The app controls it: prompts, dialog answers and the live commands
    /// are written to it while it runs.
    Control,
    /// Read-only: the app cannot tell that what it writes reaches the
    /// agent (e.g. the agent runs behind a wrapper or a shell, whose stdin
    /// is not the agent's), so it writes nothing.
    ReadOnly,
}

/// What a session runs, from its list row ([`detect`]). The public and
/// persisted kind names ([`crate::sessions::SessionKind`]) are derived
/// from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionClass {
    /// A coding agent, shown as a transcript. `child`: babysit records a
    /// parent session for it (e.g. a pi-babysit subagent). Who started it
    /// does not decide who may write to it: the user may write to a child
    /// as well as its parent does.
    Agent {
        agent: AgentId,
        access: Access,
        child: bool,
    },
    /// Anything else: read-only Log and Screen views.
    Process,
}

impl SessionClass {
    /// The agent it runs, if any.
    pub fn agent(self) -> Option<AgentId> {
        match self {
            SessionClass::Agent { agent, .. } => Some(agent),
            SessionClass::Process => None,
        }
    }

    /// The app controls it (an agent's session with [`Access::Control`]).
    pub fn controlled(self) -> bool {
        matches!(
            self,
            SessionClass::Agent {
                access: Access::Control,
                ..
            }
        )
    }

    /// An agent babysit records a parent session for (see
    /// [`SessionClass::Agent`]).
    pub fn child(self) -> bool {
        matches!(self, SessionClass::Agent { child: true, .. })
    }

    /// What the view may offer for it (nothing for a process).
    pub fn capabilities(self) -> Capabilities {
        self.agent()
            .map_or(Capabilities::NONE, AgentId::capabilities)
    }

    /// `$.session.kind_label`: the agent's name, or `process`.
    pub fn label(self) -> &'static str {
        self.agent().map_or("process", AgentId::label)
    }

    /// The agent whose format the session's transcript is in: its agent's,
    /// and pi's for a process, whose transcript holds only the
    /// connection's notices (so `$.current` keeps the shape it has always
    /// had there).
    pub fn transcript_agent(self) -> AgentId {
        self.agent().unwrap_or(AgentId::Pi)
    }
}

/// What a backend can do for a session it controls (and, for the status
/// line, for any session of its agent). The engine refuses what it cannot,
/// and the guards of `$.actions` follow it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// Prompts can be sent (`send_prompt`).
    pub prompt: bool,
    /// A prompt sent while a run streams steers it.
    pub steer: bool,
    /// A run can be interrupted (`abort`).
    pub abort: bool,
    /// The queued messages can be taken back (`dequeue`, and before an
    /// `abort`).
    pub dequeue: bool,
    /// Extension dialogs, and `answer_dialog` (pi's, see the module docs).
    pub dialogs: bool,
    /// Raw commands in the agent's own format (`send_rpc`).
    pub raw_commands: bool,
    /// The agent answers a command by its id, so an outbox entry leaves
    /// once that answer accepts it.
    pub acks_by_id: bool,
    /// The model can be changed (`set_model`)
    /// to one of the options the agent reports
    /// (`$.current.model_settings.models`).
    pub set_model: bool,
    /// The thinking level can be changed (`set_thinking`) to one of the options the agent
    /// reports (`$.current.model_settings.thinking_levels`).
    pub set_thinking: bool,
}

impl Capabilities {
    /// Nothing (a process).
    pub const NONE: Capabilities = Capabilities {
        prompt: false,
        steer: false,
        abort: false,
        dequeue: false,
        dialogs: false,
        raw_commands: false,
        acks_by_id: false,
        set_model: false,
        set_thinking: false,
    };
}

/// How a controlled session is followed and written to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlPath {
    /// Attached: the backend's driver follows the output on an
    /// attachment, proves it with commands the agent answers, and writes
    /// the live commands to it ([`run_attached`]); prompts and dialog
    /// answers go through the outbox. pi's.
    Attached,
    /// Keyed sends only: the output is followed with the read-only driver
    /// ([`crate::tail`]) and input goes only through the outbox
    /// (`babysit send --key`), an entry leaving once written. No live
    /// path: no interrupt, no queue commands, no raw commands, and no
    /// prompt longer than the outbox takes. Claude's.
    KeyedSend,
}

/// A command for the agent, in the engine's terms; the backend encodes it
/// in the agent's format ([`AgentId::encode`]).
#[derive(Debug, Clone, Copy)]
pub enum AgentCommand<'a> {
    /// A prompt; `steer`: delivered as a steer when a run streams.
    Prompt { text: &'a str, steer: bool },
    /// Interrupt the run.
    Abort,
    /// Take the queued messages back (their texts come in the answer, see
    /// [`AgentId::queue_taken`]).
    ClearQueue,
    /// The answer to an extension dialog (pi-only, see the module docs).
    Answer {
        request_id: &'a str,
        answer: &'a Answer,
    },
    /// A command already in the agent's format (the definition's
    /// `send_rpc`).
    Raw(&'a Value),
    /// Switch to the model of option `value` (an element of
    /// [`ModelSettingsData::models`], whose value only the backend reads).
    SetModel { value: &'a str },
    /// Switch to the thinking level of option `value` (an element of
    /// [`ModelSettingsData::thinking_levels`]).
    SetThinking { value: &'a str },
    /// Ask for what [`ModelSettingsData`] shows: `options`, the models and
    /// thinking levels on offer; else the current model and thinking level.
    /// The answer comes in the output, where the reducer reads it.
    AskModelSettings { options: bool },
}

/// A command in the agent's format, as written to its input (one JSON
/// line; the writer adds the newline).
#[derive(Debug, Clone, PartialEq)]
pub struct Encoded {
    pub value: Value,
    /// The agent answers it by its id ([`CommandResponse`]).
    pub expects_response: bool,
}

/// A command the backend cannot encode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsupported(pub String);

/// The agent's answer to a command, by the command's id.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandResponse {
    pub id: Option<String>,
    pub success: bool,
    pub error: Option<String>,
    pub data: Option<Value>,
    /// Refused only for now: the agent is busy with something that ends
    /// on its own and says so ([`LineFacts::idle_again`]); pi's refusal of
    /// a prompt while it compacts. The outbox sends such a prompt again.
    pub busy: bool,
}

/// What a raw command in the agent's format is (see [`AgentId::describe`]),
/// for the outbox's order and for naming a session after its first prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawKind {
    /// A prompt (or another message for the agent), which must not
    /// overtake the outbox's prompts; `title`: the text the session may be
    /// named after.
    Prompt {
        title: Option<String>,
    },
    /// The answer to dialog `request_id`.
    DialogAnswer {
        request_id: Option<String>,
    },
    Other,
}

/// What a transcript's history keeps of a line (see
/// `engine::open::History`): only what a rebuild needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    /// Kept.
    Line,
    /// A rebuild does not need it (the reducer ignores it, or it gives the
    /// same items as lines kept).
    Skip,
    /// A message starts: its streamed updates may go at its end.
    MessageStart,
    /// A streamed update of the message that started last; `needed`: a
    /// rebuild needs it even after the message ended (its tool items are
    /// made from it), and so every update of that message.
    MessageUpdate { needed: bool },
    /// The message ends, replacing what its updates made: they go unless
    /// one was needed.
    MessageEnd,
}

/// What the engine needs to know about a line besides applying it.
#[derive(Debug, Clone, PartialEq)]
pub struct LineFacts {
    /// What the transcript's history keeps of it.
    pub keep: Keep,
    /// The agent's answer to a command, read on a controlled session's
    /// attachment (`None` elsewhere: nothing waits for answers there).
    pub response: Option<CommandResponse>,
    /// A run settled: what was asked in it no longer waits.
    pub run_settled: bool,
    /// What made the agent refuse commands as busy
    /// ([`CommandResponse::busy`]) ended: pi's `compaction_end` (also of
    /// a compaction that failed or was aborted).
    pub idle_again: bool,
}

/// A line parsed in its agent's format, once ([`AgentId::parse`]).
#[derive(Debug, Clone, PartialEq)]
pub enum AgentLine {
    Pi(crate::pi::rpc::Line),
    Claude(crate::claude::Line),
}

impl AgentLine {
    /// The agent whose format it is in.
    pub fn agent(&self) -> AgentId {
        match self {
            AgentLine::Pi(_) => AgentId::Pi,
            AgentLine::Claude(_) => AgentId::Claude,
        }
    }

    /// What the engine needs to know about it; `controlled`: read on a
    /// controlled session's attachment (or its window).
    pub fn facts(&self, controlled: bool) -> LineFacts {
        match self {
            AgentLine::Pi(line) => crate::pi::agent::facts(line, controlled),
            AgentLine::Claude(line) => crate::claude::agent::facts(line),
        }
    }

    /// What a transcript's history keeps of it ([`LineFacts::keep`]).
    pub fn keep(&self) -> Keep {
        match self {
            AgentLine::Pi(line) => crate::pi::agent::keep(line),
            AgentLine::Claude(line) => crate::claude::agent::keep(line),
        }
    }

    /// Applies it to `t` (the reducer of its agent; `t` is a transcript of
    /// that agent's format).
    pub fn apply(&self, t: &mut Transcript) {
        match self {
            AgentLine::Pi(line) => crate::pi::reducer::apply(t, line),
            AgentLine::Claude(line) => crate::claude::reducer::apply(t, line),
        }
    }
}

impl AgentId {
    /// Every agent.
    pub const ALL: [AgentId; 2] = [AgentId::Pi, AgentId::Claude];

    /// The agent's name where it is stored (`outbox.json`): `pi`,
    /// `claude`.
    pub fn name(self) -> &'static str {
        match self {
            AgentId::Pi => "pi",
            AgentId::Claude => "claude",
        }
    }

    /// The agent named `name` ([`Self::name`]).
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.name() == name)
    }

    /// `$.session.kind_label`.
    pub fn label(self) -> &'static str {
        match self {
            AgentId::Pi => crate::pi::agent::LABEL,
            AgentId::Claude => crate::claude::agent::LABEL,
        }
    }

    pub fn capabilities(self) -> Capabilities {
        match self {
            AgentId::Pi => crate::pi::agent::CAPABILITIES,
            AgentId::Claude => crate::claude::agent::CAPABILITIES,
        }
    }

    pub fn control_path(self) -> ControlPath {
        match self {
            AgentId::Pi => ControlPath::Attached,
            AgentId::Claude => ControlPath::KeyedSend,
        }
    }

    /// The records a transcript omits, left out when it reads the output
    /// ([`crate::transport::LogFilter::skip`]), controlled or not: the
    /// only records it does not show, each a duplicate of what it shows.
    pub fn transcript_skip(self) -> &'static [&'static str] {
        match self {
            AgentId::Pi => crate::pi::TRANSCRIPT_SKIP,
            AgentId::Claude => crate::claude::TRANSCRIPT_SKIP,
        }
    }

    /// Parses one framed line (without its LF).
    pub fn parse(self, bytes: &[u8]) -> AgentLine {
        match self {
            AgentId::Pi => AgentLine::Pi(crate::pi::rpc::Line::parse(bytes)),
            AgentId::Claude => AgentLine::Claude(crate::claude::Line::parse(bytes)),
        }
    }

    /// Encodes `cmd`, with command id `id` when given (a dialog answer's
    /// id is pi's request id).
    pub fn encode(self, cmd: AgentCommand<'_>, id: Option<&str>) -> Result<Encoded, Unsupported> {
        match self {
            AgentId::Pi => crate::pi::agent::encode(cmd, id),
            AgentId::Claude => crate::claude::agent::encode(cmd, id),
        }
    }

    /// What raw command `raw` is.
    pub fn describe(self, raw: &Value) -> RawKind {
        match self {
            AgentId::Pi => crate::pi::agent::describe(raw),
            AgentId::Claude => crate::claude::agent::describe(raw),
        }
    }

    /// The name of command `cmd` (encoded), for messages.
    pub fn command_name(self, cmd: &Value) -> String {
        match self {
            AgentId::Pi => crate::pi::agent::command_name(cmd),
            AgentId::Claude => crate::claude::agent::command_name(cmd),
        }
    }

    /// What request record `record` asks, when it is one of the agent's
    /// requests (see [`crate::transcript::request`]).
    pub fn request_head(self, record: &Value) -> Option<RequestHead> {
        match self {
            AgentId::Pi => crate::pi::reducer::request_head(record),
            // No requests yet (permission prompts are a follow-up).
            AgentId::Claude => None,
        }
    }

    /// The answer a written answer command `cmd` (an
    /// [`AgentCommand::Answer`] as encoded, or a raw one) gives, when it
    /// can be read.
    pub fn answer_of(self, cmd: &Value) -> Option<Answer> {
        match self {
            AgentId::Pi => crate::pi::agent::answer_of(cmd),
            AgentId::Claude => None,
        }
    }

    /// The app asks for the model settings itself
    /// ([`AgentCommand::AskModelSettings`]) when it takes control of a
    /// session: Claude's, whose keyed sends have no driver to ask (pi's
    /// driver asks when it attaches, and after a change).
    pub fn asks_model_settings(self) -> bool {
        matches!(self, AgentId::Claude)
    }

    /// `resp` accepts a change of the model settings this process asked
    /// for, so the app asks what is in use again (see
    /// [`Self::asks_model_settings`]).
    pub fn changed_model_settings(self, resp: &CommandResponse) -> bool {
        match self {
            AgentId::Pi => false,
            AgentId::Claude => crate::claude::agent::changed_model_settings(resp),
        }
    }

    /// The texts an accepted [`AgentCommand::ClearQueue`] took: steering,
    /// then follow-up messages.
    pub fn queue_taken(self, resp: &CommandResponse) -> (Vec<String>, Vec<String>) {
        match self {
            AgentId::Pi => crate::pi::agent::queue_taken(resp),
            // Claude has no queue command.
            AgentId::Claude => (Vec::new(), Vec::new()),
        }
    }
}

/// What only a transcript's agent keeps besides its items (see
/// [`crate::transcript`]): pi's status line data, extension state, queue
/// and its reducer's bookkeeping.
// One per transcript (a few at a time): not worth boxing pi's.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum AgentState {
    Pi(PiState),
    Claude(ClaudeState),
}

/// A transcript of pi's format (see [`Transcript::new`]), also that of a
/// process, whose transcript holds only notices.
impl Default for AgentState {
    fn default() -> Self {
        AgentState::new(AgentId::Pi)
    }
}

impl AgentState {
    /// The state of an empty transcript of `agent`'s format.
    pub fn new(agent: AgentId) -> Self {
        match agent {
            AgentId::Pi => AgentState::Pi(PiState::default()),
            AgentId::Claude => AgentState::Claude(ClaudeState::default()),
        }
    }

    pub fn agent(&self) -> AgentId {
        match self {
            AgentState::Pi(_) => AgentId::Pi,
            AgentState::Claude(_) => AgentId::Claude,
        }
    }

    /// The run is over (see [`Transcript::settle`]).
    pub(crate) fn settle(&mut self) {
        match self {
            AgentState::Pi(p) => p.settle(),
            AgentState::Claude(c) => c.settle(),
        }
    }

    /// The lines applied next start inside the output (see
    /// [`Transcript::run_state_unknown`]).
    pub(crate) fn run_state_unknown(&mut self) {
        match self {
            AgentState::Pi(p) => p.run_unknown = true,
            // Claude's runs start and end with lines of their own: the
            // first `assistant` or `user` line starts one, a `result` ends
            // it.
            AgentState::Claude(_) => {}
        }
    }

    /// Keeps what `old` knows from the answers to commands when this state
    /// read none: a controlled transcript's earlier output is read without
    /// them, and the lines that had them may have gone for the history's
    /// bound (pi: the status line's `get_state` and `get_session_stats`;
    /// Claude: the model settings of `initialize` and `get_settings`).
    pub(crate) fn keep_status_of(&mut self, old: &AgentState) {
        // Another agent's state has nothing for this one.
        match (self, old) {
            (AgentState::Pi(p), AgentState::Pi(old)) => p.keep_status_of(old),
            (AgentState::Claude(c), AgentState::Claude(old)) => c.keep_status_of(old),
            _ => {}
        }
    }

    /// `$.current.model_settings`.
    pub(crate) fn model_settings(&self) -> ModelSettingsData {
        match self {
            AgentState::Pi(p) => p.model_settings(),
            AgentState::Claude(c) => c.model_settings(),
        }
    }

    /// What `$.current` shows of it besides the items.
    pub(crate) fn data(&self) -> AgentData<'_> {
        match self {
            AgentState::Pi(p) => p.data(),
            AgentState::Claude(c) => c.data(),
        }
    }
}

/// What a transcript's agent keeps of a session that runs goes when it
/// ended (see [`Transcript::session_ended`]).
pub(crate) fn session_ended(t: &mut Transcript) {
    match t.agent() {
        AgentId::Pi => t.pi_session_ended(),
        // Nothing beyond the settling: no queue.
        AgentId::Claude => {}
    }
}

/// What a transcript's agent shows besides its items, flattened into
/// `$.current`: the common status line and model settings, and each
/// agent's own section (null for the others).
#[derive(Debug, Serialize, JsonSchema)]
pub struct AgentData<'a> {
    /// The status line's parts (cost, context, model).
    pub stats: StatsData,
    /// The status line under the composer, as spans, composed by the
    /// backend (pi: its stats, then its extensions' statuses).
    pub footer: FooterData,
    /// The model and thinking level, and the options the agent offers.
    pub model_settings: ModelSettingsData,
    /// pi's own section; null for other agents.
    pub pi: Option<PiData<'a>>,
    /// Claude Code's own section; null for other agents.
    pub claude: Option<ClaudeData>,
}

/// `$.current.model_settings`: the session's model and thinking level, and
/// the options its agent reported for them, in the agent's order. The app
/// knows no models or levels of its own: everything here comes from the
/// agent while the session runs (the lists are asked for when the app
/// attaches, and after a change), so a list is empty until the agent
/// answered, and for an agent that reports none. A `value` is the
/// backend's: the engine and the definition only pass it back
/// (`set_model`, `set_thinking`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, JsonSchema)]
pub struct ModelSettingsData {
    /// The current model; null while unknown.
    pub model: Option<ModelChoice>,
    /// The current thinking level; null while unknown, and for a model
    /// without thinking.
    pub thinking: Option<ThinkingChoice>,
    /// The models the session can switch to.
    pub models: Vec<ModelOption>,
    /// The thinking levels of the current model.
    pub thinking_levels: Vec<ThinkingOption>,
}

/// The current model.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct ModelChoice {
    /// Its option value (see [`ModelOption::value`]).
    pub value: String,
    /// The model's id, as the agent names it (`claude-opus-5-5`).
    pub id: String,
    /// Its display name (`Claude Opus 5.5`), else its id.
    pub label: String,
    /// The id qualified by its provider when the agent names one
    /// (`anthropic-personal/claude-opus-5-5`), else the id: which account
    /// a session bills when one service has several providers, as
    /// `$.current.stats.model_text` shows it.
    pub qualified_id: String,
}

/// A model the session can switch to.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct ModelOption {
    /// What `set_model` takes for it (the backend's encoding).
    pub value: String,
    /// The model's id.
    pub id: String,
    /// Its display name, else its id.
    pub label: String,
    /// What it is grouped under (pi: its provider).
    pub group: String,
    /// It is the current model.
    pub checked: bool,
}

/// The current thinking level.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct ThinkingChoice {
    /// Its option value (see [`ThinkingOption::value`]).
    pub value: String,
    /// How the status line names it (pi: `high`, `thinking off`).
    pub label: String,
}

/// A thinking level the current model takes.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct ThinkingOption {
    /// What `set_thinking` takes for it.
    pub value: String,
    /// The level as the agent names it.
    pub label: String,
    /// It is the current level.
    pub checked: bool,
}

impl ModelSettingsData {
    /// Whether `value` is one of the models offered now.
    pub fn offers_model(&self, value: &str) -> bool {
        self.models.iter().any(|m| m.value == value)
    }

    /// Whether `value` is one of the thinking levels offered now.
    pub fn offers_thinking(&self, value: &str) -> bool {
        self.thinking_levels.iter().any(|t| t.value == value)
    }

    /// There is a choice of models (the guard of `set_model`, with the
    /// capability and a live control path).
    pub fn model_choice(&self) -> bool {
        !self.models.is_empty()
    }

    /// There is a choice of thinking levels: more than one.
    pub fn thinking_choice(&self) -> bool {
        self.thinking_levels.len() > 1
    }
}

/// A controlled session's attached driver state ([`ControlPath::Attached`]):
/// pi's command ids and what decides the dialogs (`pi::sync::SyncState`). Shared
/// with the driver; kept with the transcript when the session is switched
/// away from ([`Kept`]).
#[derive(Debug, Clone)]
pub enum Controller {
    Pi(Rc<RefCell<SyncState>>),
}

/// A [`Controller`]'s state kept with a transcript, to resume it.
#[derive(Debug, Clone)]
pub enum Kept {
    Pi(SyncState),
}

impl Controller {
    /// A new one, for a transcript that opens afresh (or resumes from its
    /// mirror, with new command ids). Only for an agent on the
    /// [`ControlPath::Attached`] path: panics for another (the engine opens
    /// none attached).
    pub fn new(agent: AgentId) -> Self {
        match agent {
            AgentId::Pi => Controller::Pi(Rc::default()),
            AgentId::Claude => panic!("Claude sessions have no attached driver"),
        }
    }

    /// One that resumes `kept`.
    pub fn resume(kept: Kept) -> Self {
        match kept {
            Kept::Pi(sync) => Controller::Pi(Rc::new(RefCell::new(sync))),
        }
    }

    /// Its state, to keep.
    pub fn keep(&self) -> Kept {
        match self {
            Controller::Pi(sync) => Kept::Pi(sync.borrow().clone()),
        }
    }

    /// The driver takes the answers to command `id`, sent another way (the
    /// outbox), as its own.
    pub fn expect_response(&self, id: &str) {
        match self {
            Controller::Pi(sync) => sync.borrow_mut().expect_response(id),
        }
    }
}

/// Drives a controlled session ([`ControlPath::Attached`]) until
/// `commands` closes or the session stops (or `end` says it ended),
/// resuming a transcript kept before when `resume` gives its offset;
/// updates go to `updates`.
#[allow(clippy::too_many_arguments)]
pub async fn run_attached<T: Transport>(
    transport: &T,
    session: SessionRef,
    controller: &Controller,
    resume: Option<u64>,
    commands: UnboundedReceiver<Command>,
    end: EndSignal,
    updates: UnboundedSender<Update>,
    wake: Wake,
) -> Result<()> {
    match controller {
        Controller::Pi(sync) => {
            let start = Start {
                sync: sync.clone(),
                resume,
            };
            crate::pi::sync::run_session_from(
                transport, session, start, commands, end, updates, wake,
            )
            .await
        }
    }
}

impl AgentId {
    /// Whether it is pi (the default, left out of actions).
    pub fn is_pi(&self) -> bool {
        *self == AgentId::Pi
    }
}

/// The command a session the app starts runs (`New Session`): pi's
/// (`pi --mode rpc`) or Claude Code's in stream-json mode, both run
/// directly so the app controls them.
pub fn new_session_command(agent: AgentId) -> Vec<String> {
    match agent {
        AgentId::Pi => crate::pi::detect::pi_command(),
        AgentId::Claude => crate::claude::detect::claude_command(),
    }
}

/// A prefix for command ids (and outbox keys) that no other client uses:
/// answers are matched by id, and every client of a session sees every
/// answer. 64 random bits: outbox keys outlive the process (the store
/// keeps them, and babysit remembers a session's last 1024), so the
/// prefixes of every run of every client that ever sent to a session must
/// differ, which 32 bits do not make unlikely enough.
pub(crate) fn client_prefix() -> String {
    use std::hash::{BuildHasher as _, Hasher as _};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u32(std::process::id());
    format!("babysit-app-{:016x}", h.finish())
}

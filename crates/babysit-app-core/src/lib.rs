//! babysit-app core: everything below the views, without GPUI.
//!
//! - [`transport`]: how bytes reach babysit sessions (CLI transport).
//! - [`framing`]: strict JSONL framing with offset accounting.
//! - [`agent`]: agent backends: what the engine and the view need to know
//!   about the coding agent a session runs (detection, capabilities,
//!   parsing, command encoding), dispatched over a closed enum: pi, and
//!   Claude Code.
//! - [`claude`]: Claude Code stream-json sessions:
//!   detection ([`claude::detect`]), Claude as a backend
//!   ([`claude::agent`]) and its transcript reducer ([`claude::reducer`]).
//! - [`transcript`]: the transcript every agent's session shows (items,
//!   keys, revisions, notices) and its data model.
//! - [`update`]: what the session drivers report to the engine.
//! - [`pi`]: `pi --mode rpc` sessions: the pi RPC records ([`pi::rpc`]),
//!   detection ([`pi::detect`]), pi as a backend ([`pi::agent`]), opening
//!   a deck session without lost or duplicated events ([`pi::sync`]), the
//!   pure transcript reducer ([`pi::reducer`]) with pi's own transcript
//!   state ([`pi::state`]) and pi's footer status line ([`pi::stats`]).
//! - [`tail`]: read-only views of sessions the app does not control, or no
//!   longer controls.
//! - [`screen`]: a session's rendered terminal screen.
//! - [`sessions`]: the session list across hosts, session kinds and
//!   new-session specs.
//! - [`watch`]: the session list kept current with `babysit events`.
//! - [`wake`]: the sign that the network may work again, which cuts retry
//!   pauses short.
//! - [`link`]: `babysit://` URLs.
//! - [`download`]: files from a session's host written here, and the
//!   names downloads take.
//! - [`ansi`]: terminal text from extensions, without escape sequences.
//! - [`filter`]: session list filters and the state the app saves
//!   (`state.json`).
//! - [`host_labels`]: names the user gives hosts.
//! - [`engine`]: all state and behavior below the views, and its
//!   in-process API ([`engine::protocol`]).
//! - [`control`]: the control socket, through which other processes act
//!   on and ask the running app's engine.
//! - [`ui`]: UI definition model, validation, bindings, templates, schema.
//! - [`diag`]: diagnostic lines about how connections do.

pub mod agent;
pub mod ansi;
pub mod claude;
pub mod control;
pub mod diag;
pub mod download;
pub mod driver;
pub mod engine;
pub mod filter;
pub mod framing;
pub mod host_labels;
pub mod link;
pub mod pi;
pub mod screen;
pub mod sessions;
pub mod tail;
pub mod transcript;
pub mod transport;
pub mod ui;
pub mod update;
pub mod upload;
pub mod wake;
pub mod watch;

#[cfg(test)]
mod neutral;

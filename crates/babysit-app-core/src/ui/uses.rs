//! The large optional parts of the data model. A client that says it does
//! not read them ([`DataUses`]) gets the data without them, so a patch
//! that changes only them is not sent at all. The window reads everything
//! its plugins may: all but `all_sessions`, which it asks for when one of
//! them needs it ([`super::script::Script::needs_all_sessions`]).

use serde::{Deserialize, Serialize};

/// The optional raw fields a plugin reads. A field left out of `$` is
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
    /// raw field, but one the built-in UI never reads (it shows
    /// the open session's, `$.session.outbox`): built only for a client
    /// that reads it.
    pub outbox: bool,
    /// `$.all_sessions`: every session babysit lists (null without it).
    pub all_sessions: bool,
    /// The sessions that ended lately are needed in it, whatever the filter
    /// shows. Not a field: a client has to say so, as they are read from
    /// every host.
    #[serde(default)]
    pub ended_sessions: bool,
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
        ended_sessions: false,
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
        ended_sessions: false,
    };
}

//! The control socket: other processes (the `babysit-app` CLI, agents)
//! act on and ask the running app's engine, which the window shares (one
//! engine, one selection). A Unix socket, `control.sock` in the app's
//! settings folder (`~/.config/babysit-app`), for this user only (the
//! folder is 0700, the socket 0600, and a peer of another uid is
//! dropped); never TCP, and not on iOS. The protocol ([`protocol`],
//! `docs/control.md`) is JSON Lines.
//!
//! Every request goes through an [`EngineHandle`]: actions through
//! [`crate::engine::Engine`]'s one action path, with the window's guards;
//! each connection is a client of its own (its own fields of `$`, see
//! [`crate::engine::Method::Uses`]) and its actions are its agent's
//! ([`crate::engine::Actor`]). The server runs on plain threads (one
//! accepting, one per connection), not on the engine's.
//!
//! The app binds the socket as it starts ([`bind_or_connect`]); when
//! another app answers on it, it hands its `--session` over
//! ([`protocol::Call::Activate`]) and ends.

pub mod protocol;

#[cfg(unix)]
mod client;
#[cfg(unix)]
mod server;

#[cfg(unix)]
pub use client::Client;
#[cfg(unix)]
pub use server::{Bound, Hooks, Listener, WindowReply, bind_or_connect};

/// The socket's file name, in the app's settings folder.
pub const SOCKET_NAME: &str = "control.sock";

/// The app's version, as `hello` says it.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The JSON Schema [`protocol::Call::Schema`] gives.
pub fn schema(which: protocol::SchemaKind) -> serde_json::Value {
    use protocol::SchemaKind;
    match which {
        SchemaKind::Data => serde_json::to_value(schemars::schema_for!(crate::ui::DataModel))
            .expect("the data model's schema"),
        SchemaKind::Actions => serde_json::json!({
            "schema": serde_json::to_value(schemars::schema_for!(crate::engine::Action))
                .expect("the actions' schema"),
            "actions": crate::ui::action::engine_catalog(),
        }),
        SchemaKind::Ui => crate::ui::json_schema(),
    }
}

/// The value at `path` in `value`: `$`, then `.key` and `[index]`
/// segments (the UI definitions' path language, rooted at `$`). A missing
/// value is `null`.
pub fn select(value: &serde_json::Value, path: &str) -> Result<serde_json::Value, String> {
    use crate::ui::path::{Path, Root, Scope};
    let parsed = Path::parse(path)?;
    if parsed.root != Root::Data {
        return Err(format!("path `{path}` must start with `$`"));
    }
    Ok(parsed.eval(Scope::new(value)).clone())
}

// The tests of the server, on an engine with a fake transport, are the
// engine's (`engine/tests/control.rs`).

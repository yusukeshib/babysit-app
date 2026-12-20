//! The control socket's protocol: JSON Lines, one [`Request`] per line,
//! one [`Response`] line for each (see `docs/control.md`). A subscribed
//! connection gets the engine's [`crate::engine::Event`]s, one per line.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engine::Action;
use crate::transport::SessionRef;
use crate::ui::DataUses;

/// The protocol's version ([`Call::Hello`]).
pub const PROTOCOL: u32 = 1;

/// A request: its `id` comes back in its [`Response`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub call: Call,
}

/// What a request asks for, by its `method`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum Call {
    /// Says who the client is: its later actions are `actor`'s (an
    /// agent's, see [`crate::engine::Actor`]); without a hello (or an
    /// `actor`), `cli`'s. The result is a [`HelloResult`]; another
    /// `protocol` than [`PROTOCOL`] is an error.
    Hello {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
        protocol: u32,
    },
    /// Runs an action as the window does, with the same guards. The
    /// result is the engine's: `{"rev": n, ...}`.
    Action { action: Action },
    /// The data model `$` with every field, or the value at `path` in it
    /// (`$`, then `.key` and `[index]` segments; a missing value is
    /// `null`). With `min_rev`, once revision `min_rev` is published. The
    /// result is a [`StateResult`]. With `session` (`{host, id}`),
    /// `$.session`, `$.current`, `$.actions`, `$.log` and `$.screen` speak
    /// of that session, shown or not: the app connects to it in the
    /// background if need be, and answers once its connection is usable
    /// (`min_rev` does not apply then); nothing the human sees changes.
    State {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_rev: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<SessionRef>,
    },
    /// A JSON Schema (see [`SchemaKind`]).
    Schema { which: SchemaKind },
    /// Makes the connection a subscription: after its response (`{}`),
    /// the connection gets a snapshot, then patches, one event per line;
    /// it takes no other request. `uses`: the optional fields of `$` it
    /// gets (every field without it). With `session`, its fields that
    /// speak of one session do so of that session, as in [`Call::State`];
    /// the connection to it stays while the subscription lasts. A session
    /// that cannot be connected fails the request (the connection stays
    /// unsubscribed).
    Subscribe {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uses: Option<DataUses>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<SessionRef>,
    },
    /// What the window shows now: the UI definition as it was drawn in a
    /// frame drawn for the request, as a tree of nodes (see
    /// `docs/control.md`). `node`: the subtree of the node with this id
    /// (or element id); `all`: nodes whose `visible` is false too. Only
    /// the window answers: without one, the error is `no window`.
    View {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        all: bool,
    },
    /// The window's pixels now, drawn offscreen from a frame drawn for the
    /// request: `{rev, width, height, scale, screen_hash, png_base64}`.
    /// `node`: only that node's part of the window; `scale`: pixels per
    /// point (default: the window's). Without a window, the error is `no
    /// window`.
    Screenshot {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scale: Option<f32>,
    },
    /// Internal, not part of the interface for agents: a second start of
    /// the app hands over to the running one, which brings its window
    /// forward and, with `session`, opens it as a `babysit://` link from
    /// outside does (the human's action). The result is the action's, or
    /// `{}`.
    Activate {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<SessionRef>,
    },
}

/// A question only the window can answer ([`Call::View`],
/// [`Call::Screenshot`]), asked on its thread.
#[derive(Debug, Clone, PartialEq)]
pub enum WindowQuery {
    View {
        node: Option<String>,
        all: bool,
    },
    Screenshot {
        node: Option<String>,
        scale: Option<f32>,
    },
}

/// The error of a [`WindowQuery`] when the app has no window (tests, an
/// engine served without one).
pub const NO_WINDOW: &str = "no window";

/// The schemas [`Call::Schema`] gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaKind {
    /// The data model `$` (the UI definition schema's `x-data-model`).
    Data,
    /// The engine's actions: `{"schema": <the JSON Schema of an action>,
    /// "actions": [{name, description, args: [{name, required,
    /// description, kind}]}]}`.
    Actions,
    /// UI definition files (`babysit-app schema`).
    Ui,
}

/// The answer to a request: `{"id": n, "result": ...}` or `{"id": n,
/// "error": "..."}`. `id` is `null` for a line that is not a request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub id: Option<u64>,
    #[serde(flatten)]
    pub outcome: Outcome,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Result(Value),
    Error(String),
}

impl Outcome {
    pub fn into_result(self) -> Result<Value, String> {
        match self {
            Outcome::Result(v) => Ok(v),
            Outcome::Error(e) => Err(e),
        }
    }
}

impl From<Result<Value, String>> for Outcome {
    fn from(r: Result<Value, String>) -> Self {
        match r {
            Ok(v) => Outcome::Result(v),
            Err(e) => Outcome::Error(e),
        }
    }
}

/// The result of [`Call::Hello`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResult {
    pub app_version: String,
    pub protocol: u32,
}

/// The result of [`Call::State`]: the value, and the revision it shows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateResult {
    pub rev: u64,
    pub value: Value,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn requests_and_responses_have_their_json_form() {
        let r: Request = serde_json::from_value(json!({
            "id": 3, "method": "action", "action": {"name": "open_session", "host": "local", "id": "a"}
        }))
        .unwrap();
        assert_eq!(
            r,
            Request {
                id: 3,
                call: Call::Action {
                    action: Action::OpenSession {
                        host: "local".into(),
                        id: "a".into()
                    }
                }
            }
        );
        let r: Request =
            serde_json::from_value(json!({"id": 1, "method": "hello", "protocol": 1})).unwrap();
        assert_eq!(
            r.call,
            Call::Hello {
                actor: None,
                protocol: 1
            }
        );
        let r: Request = serde_json::from_value(
            json!({"id": 2, "method": "state", "path": "$.session", "min_rev": 4}),
        )
        .unwrap();
        assert_eq!(
            r.call,
            Call::State {
                path: Some("$.session".into()),
                min_rev: Some(4),
                session: None
            }
        );
        let r: Request = serde_json::from_value(
            json!({"id": 2, "method": "subscribe", "uses": {"session_raw": false}}),
        )
        .unwrap();
        let Call::Subscribe {
            uses: Some(uses),
            session: None,
        } = r.call
        else {
            panic!("{r:?}")
        };
        assert!(!uses.session_raw && uses.args);
        let r: Request = serde_json::from_value(json!({"id": 4, "method": "view"})).unwrap();
        assert_eq!(
            r.call,
            Call::View {
                node: None,
                all: false
            }
        );
        let r: Request = serde_json::from_value(
            json!({"id": 4, "method": "screenshot", "node": "composer", "scale": 1}),
        )
        .unwrap();
        assert_eq!(
            r.call,
            Call::Screenshot {
                node: Some("composer".into()),
                scale: Some(1.)
            }
        );
        assert_eq!(
            serde_json::to_value(Response {
                id: Some(2),
                outcome: Outcome::Result(json!({"rev": 1}))
            })
            .unwrap(),
            json!({"id": 2, "result": {"rev": 1}})
        );
        assert_eq!(
            serde_json::to_value(Response {
                id: None,
                outcome: Outcome::Error("no".into())
            })
            .unwrap(),
            json!({"id": null, "error": "no"})
        );
        let back: Response = serde_json::from_value(json!({"id": 5, "error": "x"})).unwrap();
        assert_eq!(back.outcome.into_result(), Err("x".into()));
    }
}

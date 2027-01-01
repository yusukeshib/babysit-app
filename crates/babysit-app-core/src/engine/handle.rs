//! [`EngineHandle`]: a client's handle on an engine running on its own
//! thread, the messages it sends there, and the thread itself.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::StreamExt as _;
use futures::channel::{mpsc, oneshot};

use super::events::{Backlog, WindowEvents};
use serde_json::Value;

use super::{Action, Actor, Engine, Event, Method, Options, Request, Response, StateFile};
use crate::transport::{SessionRef, SharedTransport};
use crate::ui::DataUses;

/// A client of the engine: the handles it was made for (an
/// [`EngineHandle`] and its clones) share it. What the client said it
/// reads ([`Method::Uses`]) is the engine's until the last of them is
/// dropped.
pub(super) type ClientId = u64;

/// A client's handle on a running engine. The engine stops when every
/// handle is dropped.
///
/// Each handle belongs to a client (see [`Self::client`]): the fields of
/// `$` its subscriptions get ([`Method::Uses`]) are the client's. Clones
/// are the same client.
#[derive(Clone)]
pub struct EngineHandle {
    tx: mpsc::UnboundedSender<Msg>,
    next_id: Arc<AtomicU64>,
    next_client: Arc<AtomicU64>,
    client: Arc<Client>,
    /// The engine's transport, for what a client fetches itself (a file to
    /// download): not session state, so not the engine's business.
    transport: SharedTransport,
}

/// Tells the engine to forget a client when its last handle is dropped.
struct Client {
    id: ClientId,
    tx: mpsc::UnboundedSender<Msg>,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.tx.unbounded_send(Msg::Forget(self.id));
    }
}

enum Msg {
    Request(ClientId, Request, oneshot::Sender<Response>),
    Subscribe(
        ClientId,
        mpsc::UnboundedSender<Event>,
        Option<SessionRef>,
        Option<Backlog>,
    ),
    /// A window that fell behind took all that waited for it.
    CaughtUp,
    /// The client's last handle was dropped.
    Forget(ClientId),
    /// Runs a closure on the engine (tests: inspecting it, or applying
    /// driver updates as if the open session's driver sent them).
    #[cfg(test)]
    With(Box<dyn FnOnce(&mut Engine) + Send>),
}

impl EngineHandle {
    /// A handle of a new client of the same engine (a control socket's
    /// connection): its own fields in use, every field until it says.
    pub fn client(&self) -> EngineHandle {
        let id = self.next_client.fetch_add(1, Ordering::Relaxed);
        EngineHandle {
            tx: self.tx.clone(),
            next_id: self.next_id.clone(),
            next_client: self.next_client.clone(),
            client: Arc::new(Client {
                id,
                tx: self.tx.clone(),
            }),
            transport: self.transport.clone(),
        }
    }

    /// Sends a request; the response arrives on the returned channel (which
    /// is canceled when the engine has stopped).
    pub fn request(&self, request: Request) -> oneshot::Receiver<Response> {
        let (tx, rx) = oneshot::channel();
        let _ = self
            .tx
            .unbounded_send(Msg::Request(self.client.id, request, tx));
        rx
    }

    /// Events: a snapshot of the data model, then its patches, with the
    /// fields this client reads ([`Method::Uses`]).
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<Event> {
        self.subscribe_to(None)
    }

    /// [`Self::subscribe`]; with `session` (shown or not), the fields
    /// of `$` that speak of one session speak of that one (see
    /// [`Method::State`]), and its connection stays while the subscription
    /// lasts. Ask [`Method::State`] with the session first: it connects,
    /// and fails when it cannot.
    pub fn subscribe_to(&self, session: Option<SessionRef>) -> mpsc::UnboundedReceiver<Event> {
        let (tx, rx) = mpsc::unbounded();
        let _ = self
            .tx
            .unbounded_send(Msg::Subscribe(self.client.id, tx, session, None));
        rx
    }

    /// [`Self::subscribe_to`] for a window, which may take the events later
    /// than they come: only so many wait, then a snapshot of the state at
    /// the time replaces what it missed.
    pub fn window_events(&self, session: Option<SessionRef>) -> WindowEvents {
        let (tx, rx) = mpsc::unbounded();
        let backlog = Backlog::default();
        let subscribe = Msg::Subscribe(self.client.id, tx, session, Some(backlog.clone()));
        let _ = self.tx.unbounded_send(subscribe);
        // Weak: the engine stops with its last handle, not with this.
        let client = Arc::downgrade(&self.client);
        let ask = Box::new(move || {
            if let Some(client) = client.upgrade() {
                let _ = client.tx.unbounded_send(Msg::CaughtUp);
            }
        });
        WindowEvents { rx, backlog, ask }
    }

    /// Sends `method` as the human at the window, with a fresh id: its
    /// result, or the error message.
    pub fn call(
        &self,
        method: Method,
    ) -> impl Future<Output = Result<Value, String>> + Send + 'static {
        self.call_as(Actor::Human, method)
    }

    /// Sends `method` for `actor`, with a fresh id: its result, or the
    /// error message.
    pub fn call_as(
        &self,
        actor: Actor,
        method: Method,
    ) -> impl Future<Output = Result<Value, String>> + Send + 'static {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let rx = self.request(Request { id, actor, method });
        async move {
            match rx.await {
                Ok(r) => r.result,
                Err(_) => Err("the engine has stopped".to_owned()),
            }
        }
    }

    /// The data model now, with every field (see [`Method::State`]).
    pub fn state(&self) -> impl Future<Output = Result<Value, String>> + Send + 'static {
        let state = self.call(Method::State {
            uses: None,
            min_rev: None,
            session: None,
        });
        async move { state.await.map(|mut r| r["value"].take()) }
    }

    /// Tells the engine which optional fields the client wants
    /// (see [`Method::Uses`]), without waiting for the answer. Requests are
    /// served in order: a subscription made after this starts without the
    /// other fields.
    pub fn set_uses(&self, uses: DataUses) {
        drop(self.call(Method::Uses(uses)));
    }

    /// Tells the engine what the platform found out (see
    /// [`Method::Report`]).
    pub fn report(
        &self,
        report: super::Report,
    ) -> impl Future<Output = Result<Value, String>> + Send + 'static {
        self.call(Method::Report(report))
    }

    /// Runs an action as the human at the window (see [`Method::Action`]).
    pub fn action(
        &self,
        action: Action,
    ) -> impl Future<Output = Result<Value, String>> + Send + 'static {
        self.call(Method::Action(action))
    }

    /// The transport the engine reaches hosts with.
    pub fn transport(&self) -> &SharedTransport {
        &self.transport
    }

    /// The client this handle belongs to.
    #[cfg(test)]
    pub(super) fn client_id(&self) -> ClientId {
        self.client.id
    }

    /// Runs `f` on the engine thread and returns its result.
    #[cfg(test)]
    pub(super) fn with<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Engine) -> R + Send + 'static,
    ) -> R {
        let (tx, rx) = oneshot::channel();
        let _ = self.tx.unbounded_send(Msg::With(Box::new(move |e| {
            let _ = tx.send(f(e));
        })));
        futures::executor::block_on(rx).expect("engine running")
    }
}

impl Engine {
    /// Starts an engine on its own thread, without a store. With `state`,
    /// the persisted state (filter, collapsed hosts, last session) is
    /// loaded from it, and saved to it unless it is read-only.
    pub fn spawn(transport: SharedTransport, state: Option<StateFile>) -> EngineHandle {
        Self::spawn_with(
            transport,
            Options {
                state,
                ..Options::default()
            },
        )
    }

    /// Starts an engine on its own thread with `options`. The handle is
    /// its first client's.
    pub fn spawn_with(transport: SharedTransport, options: Options) -> EngineHandle {
        let (tx, rx) = mpsc::unbounded();
        let engine_transport = transport.clone();
        std::thread::Builder::new()
            .name("babysit-app-engine".into())
            .spawn(move || run_thread(engine_transport, options, rx))
            .expect("spawning the engine thread");
        EngineHandle {
            client: Arc::new(Client {
                id: 0,
                tx: tx.clone(),
            }),
            tx,
            next_id: Arc::new(AtomicU64::new(1)),
            next_client: Arc::new(AtomicU64::new(1)),
            transport,
        }
    }
}

/// The engine thread: serves requests until every handle is dropped.
fn run_thread(transport: SharedTransport, options: Options, mut rx: mpsc::UnboundedReceiver<Msg>) {
    let engine = Engine::new(Some(transport), options);
    let ex = engine.borrow().ex.clone();
    engine.borrow_mut().start();
    let serve = {
        let engine = engine.clone();
        async move {
            while let Some(msg) = rx.next().await {
                let mut e = engine.borrow_mut();
                match msg {
                    Msg::Request(client, request, tx) => e.handle(client, request, tx),
                    Msg::Subscribe(client, tx, session, backlog) => {
                        e.subscribe(client, tx, session, backlog);
                    }
                    Msg::CaughtUp => e.catch_up(),
                    Msg::Forget(client) => e.forget_client(client),
                    #[cfg(test)]
                    Msg::With(f) => f(&mut e),
                }
            }
        }
    };
    async_io::block_on(ex.run(serve));
    // Ends the drivers (killing their attach and log processes) and
    // pollers, once what the store keeps is written.
    let tasks = engine.borrow_mut().shutdown();
    drop(tasks);
}

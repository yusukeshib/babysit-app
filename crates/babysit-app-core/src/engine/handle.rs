//! [`EngineHandle`]: a client's handle on an engine running on its own
//! thread, the messages it sends there, and the thread itself.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::StreamExt as _;
use futures::channel::{mpsc, oneshot};
use serde_json::Value;

use super::{Action, Engine, Event, Method, Options, Request, Response, StateFile};
use crate::transport::SharedTransport;
use crate::ui::DataUses;

/// A client's handle on a running engine. The engine stops when every
/// handle is dropped.
#[derive(Clone)]
pub struct EngineHandle {
    tx: mpsc::UnboundedSender<Msg>,
    next_id: Arc<AtomicU64>,
    /// The engine's transport, for what a client fetches itself (a file to
    /// download): not session state, so not the engine's business.
    transport: SharedTransport,
}

enum Msg {
    Request(Request, oneshot::Sender<Response>),
    Subscribe(mpsc::UnboundedSender<Event>),
    /// Runs a closure on the engine (tests: inspecting it, or applying
    /// driver updates as if the open session's driver sent them).
    #[cfg(test)]
    With(Box<dyn FnOnce(&mut Engine) + Send>),
}

impl EngineHandle {
    /// Sends a request; the response arrives on the returned channel (which
    /// is canceled when the engine has stopped).
    pub fn request(&self, request: Request) -> oneshot::Receiver<Response> {
        let (tx, rx) = oneshot::channel();
        let _ = self.tx.unbounded_send(Msg::Request(request, tx));
        rx
    }

    /// Events: a snapshot of the data model, then its patches.
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<Event> {
        let (tx, rx) = mpsc::unbounded();
        let _ = self.tx.unbounded_send(Msg::Subscribe(tx));
        rx
    }

    /// Sends `method` with a fresh id: its result, or the error message.
    pub fn call(
        &self,
        method: Method,
    ) -> impl Future<Output = Result<Value, String>> + Send + 'static {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let rx = self.request(Request { id, method });
        async move {
            match rx.await {
                Ok(r) => r.result,
                Err(_) => Err("the engine has stopped".to_owned()),
            }
        }
    }

    /// Tells the engine which optional fields the client's definition reads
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

    /// Runs an action (see [`Method::Action`]).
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

    /// Starts an engine on its own thread with `options`.
    pub fn spawn_with(transport: SharedTransport, options: Options) -> EngineHandle {
        let (tx, rx) = mpsc::unbounded();
        let engine_transport = transport.clone();
        std::thread::Builder::new()
            .name("babysit-app-engine".into())
            .spawn(move || run_thread(engine_transport, options, rx))
            .expect("spawning the engine thread");
        EngineHandle {
            tx,
            next_id: Arc::new(AtomicU64::new(1)),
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
                    Msg::Request(request, tx) => e.handle(request, tx),
                    Msg::Subscribe(tx) => e.subscribe(tx),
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

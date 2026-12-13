//! The wake: a sign that the network may work again, which cuts short the
//! pauses before connections are tried again after a failure.
//!
//! On a flaky network (a train between stations) a connection fails, and
//! the pause before the next try grows with each failure. When something
//! shows that the network is back (another host's list streams again, the
//! open session's connection works again, `babysit hosts` answers again,
//! or the system says the network path changed), waiting out the rest of
//! every other pause only wastes the short time the network works. The
//! engine holds one [`Wake`] and hands it to every such pause
//! ([`Wake::sleep`], and the drivers' timing); [`Wake::notify`] ends the
//! pauses running then. It never ends a pause between polls that work,
//! never drops a connection and never cuts a watchdog short: it only
//! makes a retry that waits come sooner.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use event_listener::{Event, EventListener};
use futures::future::{Either, select};

/// See the [module](self). Clones share the same signal.
#[derive(Debug, Clone, Default)]
pub struct Wake(Arc<Event>);

impl Wake {
    /// Ends every pause that is waiting now ([`Self::listen`] and
    /// [`Self::sleep`] started before this call). A pause started later
    /// waits its full time.
    pub fn notify(&self) {
        self.0.notify(usize::MAX);
    }

    /// A future that ends at the first [`Self::notify`] after this call
    /// (not after its first poll).
    pub fn listen(&self) -> EventListener {
        self.0.listen()
    }

    /// Waits `d`, or less when [`Self::notify`] is called meanwhile (after
    /// this call, not after the first poll). Ends with whether it was
    /// woken.
    pub fn sleep(&self, d: Duration) -> impl Future<Output = bool> + Send + 'static {
        let woken = self.listen();
        async move {
            match select(async_io::Timer::after(d), woken).await {
                Either::Left(_) => false,
                Either::Right(_) => true,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn notify_ends_the_pauses_waiting_then() {
        let wake = Wake::default();
        let started = Instant::now();
        let woken = futures::executor::block_on(async {
            let sleeping = wake.sleep(Duration::from_secs(60));
            let notifier = async {
                async_io::Timer::after(Duration::from_millis(20)).await;
                wake.notify();
            };
            futures::join!(sleeping, notifier).0
        });
        assert!(woken);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_pause_started_after_notify_waits_its_time() {
        let wake = Wake::default();
        wake.notify();
        let started = Instant::now();
        let woken = futures::executor::block_on(wake.sleep(Duration::from_millis(50)));
        assert!(!woken);
        assert!(started.elapsed() >= Duration::from_millis(50));
    }

    /// The listener is registered when the pause starts, not when it is
    /// first polled.
    #[test]
    fn a_listener_counts_from_its_creation() {
        let wake = Wake::default();
        let listener = wake.listen();
        wake.notify();
        futures::executor::block_on(listener);
    }
}

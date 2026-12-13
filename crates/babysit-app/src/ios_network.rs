//! The network path on iOS: Network.framework's path monitor says when the
//! device's route to the network changes (Wi-Fi to cellular, back from no
//! signal on a train). The window then sends the engine `network_changed`,
//! which tries at once the connections that wait to be tried again after
//! a failure, instead of after the rest of their backoff. Connections that
//! work are left alone: one through the tailnet can outlive the change.
//!
//! The monitor is Network.framework's C API (`nw_path_monitor_*`), called
//! directly. Its handler runs on a serial dispatch queue of its own; it
//! passes each change on through a channel, which the window reads on the
//! main thread.

use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};

use block2::{Block, RcBlock};
use futures::channel::mpsc::UnboundedSender;

/// `nw_path_monitor_t`, `nw_path_t` and `dispatch_queue_t`: objects the
/// app only passes back to the system.
type PathMonitor = *mut c_void;
type Path = *mut c_void;
type DispatchQueue = *mut c_void;

/// `nw_path_status_satisfied`: the path can be used to send and receive.
const PATH_STATUS_SATISFIED: c_int = 1;

#[link(name = "Network", kind = "framework")]
unsafe extern "C" {
    fn nw_path_monitor_create() -> PathMonitor;
    fn nw_path_monitor_set_update_handler(monitor: PathMonitor, handler: &Block<dyn Fn(Path)>);
    fn nw_path_monitor_set_queue(monitor: PathMonitor, queue: DispatchQueue);
    fn nw_path_monitor_start(monitor: PathMonitor);
    fn nw_path_get_status(path: Path) -> c_int;
}

// libdispatch, part of libSystem.
unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *mut c_void) -> DispatchQueue;
}

/// Starts following the network path for the app's life: `changes` gets a
/// message whenever the path changes to one that can be used. The monitor
/// reports the path it starts with at once; that report is not a change
/// and is left out.
pub fn monitor(changes: UnboundedSender<()>) {
    let first = AtomicBool::new(true);
    let handler = RcBlock::new(move |path: Path| {
        if first.swap(false, Ordering::Relaxed) {
            return;
        }
        // SAFETY: the monitor passes a live path to its handler.
        if unsafe { nw_path_get_status(path) } == PATH_STATUS_SATISFIED {
            let _ = changes.unbounded_send(());
        }
    });
    // SAFETY: the monitor is created, given its handler (which it copies)
    // and its queue, then started, as Network.framework documents. The
    // monitor and the queue are never released: they follow the path for
    // the app's life.
    unsafe {
        let monitor = nw_path_monitor_create();
        if monitor.is_null() {
            eprintln!("babysit-app: no network path monitor");
            return;
        }
        nw_path_monitor_set_update_handler(monitor, &handler);
        let queue = dispatch_queue_create(
            c"dev.yusukeshib.babysit.network".as_ptr(),
            std::ptr::null_mut(),
        );
        nw_path_monitor_set_queue(monitor, queue);
        nw_path_monitor_start(monitor);
    }
}

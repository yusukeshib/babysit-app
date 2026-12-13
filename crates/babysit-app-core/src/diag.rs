//! Diagnostics: a few lines about how connections do (an app's lifecycle,
//! network changes, slow or failed connects, the open session's connection
//! state), to find out where a reconnect spends its time.
//!
//! Each line goes to stderr, prefixed with the seconds since the first
//! line. On iOS, where an app's stderr is read by nothing, it also goes to
//! the unified log through `syslog(3)`: Console.app shows it (the device,
//! process `babysit`, search `babysit-app`). Not in tests.

use std::fmt;
use std::sync::OnceLock;
use std::time::Instant;

/// When the first line was written.
static START: OnceLock<Instant> = OnceLock::new();

/// Writes one diagnostic line (see the [module](self)). Use [`diag!`].
pub fn write(args: fmt::Arguments<'_>) {
    if cfg!(test) {
        return;
    }
    let start = *START.get_or_init(Instant::now);
    let line = format!("babysit-app: {:.3} {args}", start.elapsed().as_secs_f64());
    eprintln!("{line}");
    #[cfg(target_os = "ios")]
    unified_log(&line);
}

/// Writes `line` to the unified log.
#[cfg(target_os = "ios")]
fn unified_log(line: &str) {
    let Ok(line) = std::ffi::CString::new(line.replace('\0', " ")) else {
        return;
    };
    // SAFETY: both strings are NUL-terminated and live for the call; the
    // format consumes exactly the one string argument.
    unsafe { libc::syslog(libc::LOG_NOTICE, c"%s".as_ptr(), line.as_ptr()) };
}

/// Writes one diagnostic line, formatted as by `format!` (see
/// [`crate::diag`]).
#[macro_export]
macro_rules! diag {
    ($($arg:tt)*) => {
        $crate::diag::write(format_args!($($arg)*))
    };
}

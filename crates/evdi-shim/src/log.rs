//! The shim's log sink: lines on stderr, which the service manager puts in the journal next to
//! the daemon's own output. `debug!` (per frame) only with `DLBRIDGE_DEBUG` set.

use std::fmt;
use std::io::Write;
use std::sync::OnceLock;

pub fn debug_enabled() -> bool {
    static DEBUG: OnceLock<bool> = OnceLock::new();
    *DEBUG.get_or_init(|| std::env::var_os("DLBRIDGE_DEBUG").is_some())
}

pub fn line(args: fmt::Arguments) {
    let _ = writeln!(std::io::stderr().lock(), "dlbridge: {args}");
}

macro_rules! info {
    ($($arg:tt)*) => { $crate::log::line(format_args!($($arg)*)) };
}

macro_rules! debug {
    ($($arg:tt)*) => {
        if $crate::log::debug_enabled() {
            $crate::log::line(format_args!($($arg)*))
        }
    };
}

pub(crate) use {debug, info};

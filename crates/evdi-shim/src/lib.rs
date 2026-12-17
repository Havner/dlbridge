//! `evdi-shim` - a replacement `libevdi.so.1` loaded by DisplayLink's closed `DisplayLinkManager`.
//!
//! The real libevdi is the daemon's only link to the desktop: it talks to the `evdi` kernel module,
//! whose virtual DRM cards a compositor draws into. This library implements the same C API, but
//! plays the compositor itself: it accepts the monitors the daemon connects, reports a mode and
//! "on" back, and answers the daemon's pixel grabs with frames pushed by `dlbridge` clients over a
//! Unix socket + shared memory (see `dlbridge-proto`). No kernel evdi, no DRM card, nothing a
//! compositor can see.
//!
//! Runs as root inside a foreign process: no panics across the ABI (`panic = "abort"`), no heavy
//! dependencies, every client message length-checked.

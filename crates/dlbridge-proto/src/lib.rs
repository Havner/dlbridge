//! `dlbridge-proto` - the IPC shared by `evdi-shim` (the server, loaded into the DisplayLink
//! daemon) and `dlbridge` (the client library apps link).
//!
//! The single canonical home for every IPC fact: socket path, message ids, the fixed-size
//! `#[repr(C, packed)]` message structs and their sizes, the frame buffer layout ([`protocol`]),
//! and the socket/shared-memory transport both ends use ([`sys`]). Both ends use only what is
//! defined here, so they can never drift apart. Kept small: the shim runs as root inside a
//! closed-source process.

pub mod protocol;
pub mod sys;

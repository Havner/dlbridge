//! `dlbridge-proto` - the wire vocabulary shared by `evdi-shim` (the server, loaded into the
//! DisplayLink daemon) and `dlbridge` (the client library apps link).
//!
//! The single canonical home for every IPC wire fact: socket path, message ids, the fixed-size
//! `#[repr(C, packed)]` message structs and their sizes, frame buffer layout. Both ends use only
//! what is defined here, so they can never drift apart. Depends on nothing (leaf crate): the shim
//! must stay small, it runs as root inside a closed-source process.

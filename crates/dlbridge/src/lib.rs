//! `dlbridge` - the client side of the bridge: connects to `evdi-shim`'s socket, receives the
//! screens it exposes (one per DisplayLink device, keyed by USB serial) with their shared-memory
//! frame buffers, and pushes frames into them.
//!
//! Apps (UpFront) depend on this crate only; the wire format stays inside `dlbridge-proto`.
//! The examples test the whole stack (daemon + shim + client) with no other app involved.

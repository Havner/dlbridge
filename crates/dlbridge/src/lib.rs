//! `dlbridge` - the client side of the bridge: connects to `evdi-shim`'s socket, receives the
//! screens it exposes (one per USB display, identified by USB serial) with their shared-memory frame
//! buffers, and pushes frames into them.
//!
//! Apps depend on this crate only; the wire format stays inside `dlbridge-proto`.
//!
//! Model: each screen has two buffers. [`Client::draw`] paints into a free one and hands it to the
//! shim; the shim gives it back ([`Event::Released`]) once the daemon has copied the frame out, or
//! at once if a newer frame replaced it first (the newest frame always wins). Drawing again on
//! every `Released` therefore runs at exactly the rate the screen consumes frames. Pixels are
//! XRGB8888 (little-endian bytes B, G, R, unused) in the screen's native, unrotated orientation;
//! rotating for a mounted-sideways screen is the app's job.
//!
//! Single-threaded and poll-driven: call [`Client::poll`] in a loop, or wait on the client's fd
//! ([`AsFd`](std::os::fd::AsFd)) in an existing event loop and call `poll` with a zero timeout
//! when it is readable. An app whose frames come from another thread hands that thread a
//! [`Waker`] and passes it to `poll`: the poll then ends when a frame is ready, not on a timer.
//! Dropping the client disconnects; the shim turns its screens off.
//!
//! The examples test the whole stack (daemon + shim + client) with no other app involved.

mod client;
mod error;
mod waker;

pub use client::{Client, Event, FrameMut, Screen};
pub use error::{Error, Result};
pub use waker::Waker;

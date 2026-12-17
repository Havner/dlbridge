//! Waking a waiting [`Client::poll`](crate::Client::poll) from another thread.

use std::sync::Arc;

use dlbridge_proto::sys::EventFd;

use crate::error::Result;

/// Ends a [`Client::poll`](crate::Client::poll) that was given this waker, from any thread: for an
/// app whose frames come from elsewhere (a channel, a network thread) and that would otherwise
/// have to poll the shim with a short timeout. Cheap to clone (all clones are the same waker) and
/// independent of any connection, so it survives reconnects. A wake before the poll starts is
/// kept: the next poll returns at once.
#[derive(Clone)]
pub struct Waker(Arc<EventFd>);

impl Waker {
    pub fn new() -> Result<Waker> {
        Ok(Waker(Arc::new(EventFd::new()?)))
    }

    /// Make the poll return (or the next one, if none is waiting).
    pub fn wake(&self) {
        self.0.signal();
    }

    pub(crate) fn event(&self) -> &EventFd {
        &self.0
    }
}

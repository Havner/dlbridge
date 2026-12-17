//! The frame hand-off of one screen between the client (`Frame` messages) and the daemon
//! (`evdi_request_update` / `evdi_grab_pixels`), the same contract as the kernel evdi painter's:
//! a request returns "grab now" if a frame is pending, otherwise it is remembered and the next
//! frame triggers an `update_ready` event. The newest frame wins: one submitted before the
//! pending one was grabbed replaces it, and the replaced buffer goes back to the client at once.

#[derive(Default)]
pub struct Frames {
    /// Client buffer holding the newest frame not grabbed yet.
    pending: Option<u32>,
    /// The daemon asked for an update and was told to wait for `update_ready`.
    requested: bool,
}

/// What submitting a frame requires of the caller.
#[derive(Debug, PartialEq)]
pub struct Submitted {
    /// A buffer replaced before it was grabbed: release it to the client.
    pub released: Option<u32>,
    /// Send the daemon `update_ready` (it is waiting for a frame).
    pub notify: bool,
}

impl Frames {
    pub fn submit(&mut self, buffer: u32) -> Submitted {
        let released = self.pending.replace(buffer).filter(|&old| old != buffer);
        let notify = std::mem::take(&mut self.requested);
        Submitted { released, notify }
    }

    /// `evdi_request_update`: true = a frame is pending, grab now.
    pub fn request(&mut self) -> bool {
        if self.pending.is_some() {
            true
        } else {
            self.requested = true;
            false
        }
    }

    /// For `evdi_grab_pixels`: the buffer to copy, now no longer pending.
    pub fn take(&mut self) -> Option<u32> {
        self.pending.take()
    }

    /// Forget the pending frame (its client is gone). A daemon request stays outstanding.
    pub fn clear_pending(&mut self) {
        self.pending = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_before_request_grabs_at_once() {
        let mut f = Frames::default();
        assert_eq!(f.submit(0), Submitted { released: None, notify: false });
        assert!(f.request());
        assert_eq!(f.take(), Some(0));
        assert_eq!(f.take(), None);
    }

    #[test]
    fn request_before_frame_notifies_once() {
        let mut f = Frames::default();
        assert!(!f.request());
        assert_eq!(f.submit(1), Submitted { released: None, notify: true });
        assert_eq!(f.submit(0), Submitted { released: Some(1), notify: false });
        assert_eq!(f.take(), Some(0));
    }

    #[test]
    fn resubmitting_the_pending_buffer_releases_nothing() {
        let mut f = Frames::default();
        f.submit(1);
        assert_eq!(f.submit(1), Submitted { released: None, notify: false });
    }

    #[test]
    fn request_survives_client_loss() {
        let mut f = Frames::default();
        assert!(!f.request());
        f.clear_pending();
        assert_eq!(f.submit(0), Submitted { released: None, notify: true });
    }
}

//! Shim-only syscall wrappers: the sealed memfd that holds a screen's frame buffers.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// A memfd of exactly `len` bytes, sealed so its size can never change: a client mapping it can't
/// shrink it under the shim's copy (which would SIGBUS the daemon).
pub fn sealed_memfd(len: usize) -> io::Result<OwnedFd> {
    let flags = libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING;
    // SAFETY: plain syscall with a static C string; a non-negative result is a fresh fd we own.
    let fd = unsafe { libc::memfd_create(c"dlbridge-screen".as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: ftruncate/fcntl on our own fd.
    if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, seals) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

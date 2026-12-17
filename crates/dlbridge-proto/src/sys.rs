//! The transport both ends share: a `SOCK_SEQPACKET` Unix socket that carries one message per
//! packet plus at most one file descriptor (`SCM_RIGHTS`), a shared-memory mapping, and an eventfd
//! (the shim's per-screen event fd, the client's waker).
//!
//! Thin, safe wrappers over the syscalls (std has no seqpacket sockets nor fd passing). Every fd is
//! close-on-exec; received fds arrive as `OwnedFd`, so unwanted ones are closed by dropping them.

use std::ffi::CString;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{self, NonNull};

/// `-1` -> the current `errno` as an error.
fn cvt(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret < 0 { Err(io::Error::last_os_error()) } else { Ok(ret) }
}

/// `-1` -> the current `errno` as an error (for `ssize_t` returns).
fn cvt_size(ret: libc::ssize_t) -> io::Result<usize> {
    if ret < 0 { Err(io::Error::last_os_error()) } else { Ok(ret as usize) }
}

fn new_socket() -> io::Result<OwnedFd> {
    // SAFETY: plain syscall; a non-negative result is a fresh fd we own.
    let fd = cvt(unsafe {
        libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0)
    })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn sockaddr(path: &Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    // SAFETY: sockaddr_un is plain data; all-zero is valid.
    let mut addr: libc::sockaddr_un = unsafe { zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad socket path"));
    }
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes) {
        *dst = src as libc::c_char;
    }
    let len = size_of::<libc::sa_family_t>() + bytes.len() + 1;
    Ok((addr, len as libc::socklen_t))
}

/// One received message.
pub struct Packet {
    /// Bytes received into the buffer; 0 = the peer closed the connection.
    pub len: usize,
    /// The fd that came with it, if any.
    pub fd: Option<OwnedFd>,
    /// The message or its control data did not fit: it must be dropped.
    pub truncated: bool,
}

/// A connected `SOCK_SEQPACKET` Unix socket.
pub struct Seqpacket(OwnedFd);

impl Seqpacket {
    /// Connect to the listening socket at `path`.
    pub fn connect(path: &Path) -> io::Result<Seqpacket> {
        let fd = new_socket()?;
        let (addr, len) = sockaddr(path)?;
        // SAFETY: `addr` is a valid sockaddr_un of `len` bytes.
        cvt(unsafe { libc::connect(fd.as_raw_fd(), (&raw const addr).cast(), len) })?;
        Ok(Seqpacket(fd))
    }

    /// Make `send`/`recv` return `WouldBlock` instead of waiting.
    pub fn set_nonblocking(&self, on: bool) -> io::Result<()> {
        let fd = self.0.as_raw_fd();
        // SAFETY: fcntl on our own fd.
        let flags = cvt(unsafe { libc::fcntl(fd, libc::F_GETFL) })?;
        let flags = if on { flags | libc::O_NONBLOCK } else { flags & !libc::O_NONBLOCK };
        cvt(unsafe { libc::fcntl(fd, libc::F_SETFL, flags) })?;
        Ok(())
    }

    /// Send one message, with `fd` attached if given. Never raises SIGPIPE.
    pub fn send(&self, msg: &[u8], fd: Option<BorrowedFd>) -> io::Result<()> {
        let mut iov = libc::iovec { iov_base: msg.as_ptr() as *mut libc::c_void, iov_len: msg.len() };
        // Control buffer for one fd, u64-aligned as cmsghdr requires.
        let mut cbuf = [0u64; 4];
        // SAFETY: msghdr is plain data; all-zero is valid.
        let mut hdr: libc::msghdr = unsafe { zeroed() };
        hdr.msg_iov = &mut iov;
        hdr.msg_iovlen = 1;
        if let Some(fd) = fd {
            // SAFETY: the CMSG_* helpers compute sizes/offsets inside `cbuf`, which is large
            // enough for one fd (CMSG_SPACE(4) = 24 bytes on 64-bit, 16 on 32-bit).
            unsafe {
                let space = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as usize;
                debug_assert!(space <= size_of::<[u64; 4]>());
                hdr.msg_control = cbuf.as_mut_ptr().cast();
                hdr.msg_controllen = space as _;
                let cmsg = libc::CMSG_FIRSTHDR(&hdr);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
                ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>(), fd.as_raw_fd());
            }
        }
        // SAFETY: `hdr` points to live buffers for the duration of the call.
        let n = cvt_size(unsafe { libc::sendmsg(self.0.as_raw_fd(), &hdr, libc::MSG_NOSIGNAL) })?;
        if n != msg.len() {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short send"));
        }
        Ok(())
    }

    /// Receive one message into `buf` (and at most one fd).
    pub fn recv(&self, buf: &mut [u8]) -> io::Result<Packet> {
        let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
        let mut cbuf = [0u64; 4];
        // SAFETY: msghdr is plain data; all-zero is valid.
        let mut hdr: libc::msghdr = unsafe { zeroed() };
        hdr.msg_iov = &mut iov;
        hdr.msg_iovlen = 1;
        hdr.msg_control = cbuf.as_mut_ptr().cast();
        hdr.msg_controllen = size_of::<[u64; 4]>() as _;
        // SAFETY: `hdr` points to live buffers for the duration of the call.
        let len = cvt_size(unsafe {
            libc::recvmsg(self.0.as_raw_fd(), &mut hdr, libc::MSG_CMSG_CLOEXEC)
        })?;
        let mut fd = None;
        let mut extra_fds = false;
        // SAFETY: the kernel filled `hdr.msg_control`; walk it with the CMSG_* helpers and take
        // ownership of every fd passed (so all are closed unless kept).
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&hdr);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                    let bytes = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    for i in 0..bytes / size_of::<RawFd>() {
                        let owned = OwnedFd::from_raw_fd(ptr::read_unaligned(data.add(i)));
                        if fd.is_none() { fd = Some(owned) } else { extra_fds = true }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&hdr, cmsg);
            }
        }
        let truncated = extra_fds || hdr.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0;
        Ok(Packet { len, fd, truncated })
    }

    /// Shut both directions down: the peer sees end-of-stream, and so does a `poll` on this end
    /// (POLLHUP) - lets another thread end a connection without closing the fd under its owner.
    pub fn shutdown(&self) {
        // SAFETY: shutdown on our own fd.
        unsafe { libc::shutdown(self.0.as_raw_fd(), libc::SHUT_RDWR) };
    }

    /// The peer's credentials (`SO_PEERCRED`).
    pub fn peer_cred(&self) -> io::Result<libc::ucred> {
        // SAFETY: ucred is plain data; getsockopt writes at most `len` bytes into it.
        let mut cred: libc::ucred = unsafe { zeroed() };
        let mut len = size_of::<libc::ucred>() as libc::socklen_t;
        cvt(unsafe {
            libc::getsockopt(
                self.0.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut cred).cast(),
                &mut len,
            )
        })?;
        Ok(cred)
    }
}

impl AsFd for Seqpacket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// A listening `SOCK_SEQPACKET` Unix socket.
pub struct Listener(OwnedFd);

impl Listener {
    /// Bind and listen at `path`, replacing a stale socket file left there.
    pub fn bind(path: &Path) -> io::Result<Listener> {
        let fd = new_socket()?;
        let (addr, len) = sockaddr(path)?;
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        // SAFETY: `addr` is a valid sockaddr_un of `len` bytes.
        cvt(unsafe { libc::bind(fd.as_raw_fd(), (&raw const addr).cast(), len) })?;
        cvt(unsafe { libc::listen(fd.as_raw_fd(), 4) })?;
        Ok(Listener(fd))
    }

    /// Accept one connection (blocks unless the listener is readable).
    pub fn accept(&self) -> io::Result<Seqpacket> {
        // SAFETY: plain syscall; a non-negative result is a fresh fd we own.
        let fd = cvt(unsafe {
            libc::accept4(self.0.as_raw_fd(), ptr::null_mut(), ptr::null_mut(), libc::SOCK_CLOEXEC)
        })?;
        Ok(Seqpacket(unsafe { OwnedFd::from_raw_fd(fd) }))
    }
}

impl AsFd for Listener {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// Set `path`'s permission bits and, if given, its group (by name).
pub fn set_access(path: &Path, mode: libc::mode_t, group: Option<&str>) -> io::Result<()> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad path"))?;
    if let Some(group) = group {
        let cgroup = CString::new(group)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad group name"))?;
        // SAFETY: getgrnam returns null or a pointer to static data, read at once.
        let gr = unsafe { libc::getgrnam(cgroup.as_ptr()) };
        if gr.is_null() {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("no group {group}")));
        }
        let gid = unsafe { (*gr).gr_gid };
        // SAFETY: valid C string path; uid -1 = unchanged.
        cvt(unsafe { libc::chown(cpath.as_ptr(), u32::MAX, gid) })?;
    }
    // SAFETY: valid C string path.
    cvt(unsafe { libc::chmod(cpath.as_ptr(), mode) })?;
    Ok(())
}

/// Wait up to `timeout_ms` (-1 = forever) for any of `fds` to become readable; returns which are.
/// All false on timeout; EINTR counts as a timeout, so a signal lets the caller's loop check its
/// stop flag.
pub fn wait_readable<const N: usize>(
    fds: [BorrowedFd; N],
    timeout_ms: i32,
) -> io::Result<[bool; N]> {
    let mut pfds =
        fds.map(|fd| libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 });
    // SAFETY: `N` valid pollfds.
    match cvt(unsafe { libc::poll(pfds.as_mut_ptr(), N as libc::nfds_t, timeout_ms) }) {
        Ok(_) => Ok(pfds.map(|p| p.revents != 0)),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok([false; N]),
        Err(e) => Err(e),
    }
}

/// An eventfd: readable while signalled, from any thread.
pub struct EventFd(OwnedFd);

impl EventFd {
    pub fn new() -> io::Result<EventFd> {
        // SAFETY: plain syscall; a non-negative result is a fresh fd we own.
        let fd = cvt(unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) })?;
        Ok(EventFd(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// Make the fd readable (until `drain`).
    pub fn signal(&self) {
        let one: u64 = 1;
        // SAFETY: writes 8 bytes from a live u64. Can only fail on counter overflow (never).
        unsafe { libc::write(self.0.as_raw_fd(), (&raw const one).cast(), 8) };
    }

    /// Reset to not readable.
    pub fn drain(&self) {
        let mut n: u64 = 0;
        // SAFETY: reads 8 bytes into a live u64; EAGAIN when not signalled is fine.
        unsafe { libc::read(self.0.as_raw_fd(), (&raw mut n).cast(), 8) };
    }
}

impl AsFd for EventFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// A shared, read-write mapping of a whole fd (`MAP_SHARED`), unmapped on drop.
pub struct Shm {
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: the mapping is plain memory owned by this value; access goes through &/&mut self.
unsafe impl Send for Shm {}

impl Shm {
    /// Map the first `len` bytes of `fd`; fails if the file is smaller (touching pages past its
    /// end would SIGBUS).
    pub fn map(fd: BorrowedFd, len: usize) -> io::Result<Shm> {
        // SAFETY: stat is plain data; fstat fills it.
        let mut st: libc::stat = unsafe { zeroed() };
        cvt(unsafe { libc::fstat(fd.as_raw_fd(), &mut st) })?;
        if len == 0 || (st.st_size as u64) < len as u64 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "shared memory too small"));
        }
        // SAFETY: mapping a valid fd; the result is checked.
        let p = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let ptr = NonNull::new(p.cast())
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "mmap returned null"))?;
        Ok(Shm { ptr, len })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    /// The mapped bytes. The other process may write them at any time; that can only garble
    /// pixels, never break memory safety on this side (the size is fixed and sealed).
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `len` mapped bytes at `ptr`, borrowed mutably through `self`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly what `map` mapped.
        unsafe { libc::munmap(self.ptr.as_ptr().cast(), self.len) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eventfd_wakes_a_wait_until_drained() {
        let (a, b) = (EventFd::new().unwrap(), EventFd::new().unwrap());
        assert_eq!(wait_readable([a.as_fd(), b.as_fd()], 0).unwrap(), [false, false]);
        b.signal();
        b.signal();
        assert_eq!(wait_readable([a.as_fd(), b.as_fd()], 0).unwrap(), [false, true]);
        b.drain();
        assert_eq!(wait_readable([a.as_fd(), b.as_fd()], 0).unwrap(), [false, false]);
    }
}

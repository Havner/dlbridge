//! The server thread: owns the listening socket, accepts one client at a time, receives its
//! messages and detaches it when it goes away. Started on the shim's first use.
//!
//! Socket: `$DLBRIDGE_SOCKET` or the protocol's default path; its directory must exist (the
//! service provides it). Mode 0600 (root only), or 0660 with group `$DLBRIDGE_GROUP`. If the socket
//! can't be set up the shim keeps serving the daemon with no client: the screens stay idle.

use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::path::PathBuf;

use dlbridge_proto::protocol::{Busy, DEFAULT_SOCKET, MAX_MESSAGE, SOCKET_ENV, Wire};
use dlbridge_proto::sys::{Listener, set_access};

use crate::log::info;
use crate::state;

pub fn spawn() {
    let spawned = std::thread::Builder::new().name("dlbridge-server".into()).spawn(|| {
        if let Err(e) = run() {
            info!("server stopped: {e}; screens stay idle");
        }
    });
    if let Err(e) = spawned {
        info!("cannot start the server thread: {e}; screens stay idle");
    }
}

fn run() -> io::Result<()> {
    let path = std::env::var_os(SOCKET_ENV).map_or_else(|| PathBuf::from(DEFAULT_SOCKET), PathBuf::from);
    let group = std::env::var("DLBRIDGE_GROUP").ok();
    let listener = Listener::bind(&path)
        .map_err(|e| io::Error::new(e.kind(), format!("listen on {}: {e}", path.display())))?;
    let mode = if group.is_some() { 0o660 } else { 0o600 };
    set_access(&path, mode, group.as_deref())
        .map_err(|e| io::Error::new(e.kind(), format!("permissions of {}: {e}", path.display())))?;
    info!("listening on {} (mode {mode:o}{})", path.display(),
        group.as_deref().map(|g| format!(", group {g}")).unwrap_or_default());

    let mut buf = [0u8; MAX_MESSAGE];
    loop {
        let client_fd = state::lock().client_fd();
        let mut fds = [
            libc::pollfd { fd: listener.as_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: client_fd.unwrap_or(-1), events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: two valid pollfd structs (a negative fd is ignored by poll).
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if fds[0].revents & libc::POLLIN != 0 {
            accept(&listener);
        }
        if fds[1].revents != 0 {
            receive(&mut buf);
        }
    }
}

/// Take a connection: the client, or `Busy` + close if one is already attached.
fn accept(listener: &Listener) {
    let sock = match listener.accept() {
        Ok(s) => s,
        Err(e) => {
            info!("accept: {e}");
            return;
        }
    };
    let who = sock.peer_cred().map_or("unknown peer".into(), |c| format!("pid {} uid {}", c.pid, c.uid));
    let mut st = state::lock();
    if st.has_client() {
        info!("client {who} refused: another client is attached");
        let _ = sock.send(Busy::new().as_bytes(), None);
        return;
    }
    if let Err(e) = sock.set_nonblocking(true) {
        info!("client {who}: {e}, refused");
        return;
    }
    info!("client {who} attached");
    st.attach(sock);
}

/// Handle everything the client sent; detach it on hang-up or error.
fn receive(buf: &mut [u8]) {
    let mut st = state::lock();
    loop {
        let Some(sock) = st.client() else { return };
        match sock.recv(buf) {
            Ok(p) if p.len == 0 => break,
            Ok(p) if p.truncated => info!("oversized client message dropped"),
            // Any fd a client sends is unexpected and closed by dropping `p.fd`.
            Ok(p) => st.on_message(&buf[..p.len]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
            // A client exiting with messages unread resets the connection: a normal hang-up.
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => break,
            Err(e) => {
                info!("client receive: {e}");
                break;
            }
        }
    }
    info!("client detached");
    st.detach();
}

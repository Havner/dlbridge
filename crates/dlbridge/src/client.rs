//! The connection to the shim and the screens it exposes.

use std::collections::BTreeMap;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::time::Duration;

use dlbridge_proto::protocol::*;
use dlbridge_proto::sys::{Seqpacket, Shm, wait_readable};

use crate::error::{Error, Result};
use crate::waker::Waker;

/// How long the shim has to greet a new connection.
const HELLO_TIMEOUT_MS: i32 = 2000;

/// What changed during a [`Client::poll`]; payloads are screen ids.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// A screen appeared ([`Client::screen`] has its details). All its buffers are free.
    Added(u32),
    /// A screen went away; its id is no longer valid.
    Removed(u32),
    /// One of the screen's buffers is free again: time to draw the next frame.
    Released(u32),
}

/// A screen the shim exposes, with its frame memory.
pub struct Screen {
    id: u32,
    serial: String,
    port: String,
    width: u32,
    height: u32,
    stride: u32,
    buffer_size: usize,
    shm: Shm,
    free: [bool; BUFFERS as usize],
}

impl Screen {
    /// Id within this connection (in [`Event`]s and [`Client::draw`]).
    pub fn id(&self) -> u32 {
        self.id
    }

    /// USB serial of the device: identifies the physical screen across replugs and ports.
    pub fn serial(&self) -> &str {
        &self.serial
    }

    /// USB port path of the device (`<bus>-<port>[.<port>...]`, e.g. `2-9.3`): identifies the
    /// socket it is plugged into, whatever device that is.
    pub fn port(&self) -> &str {
        &self.port
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// True if [`Client::draw`] has a buffer to paint into now.
    pub fn has_free_buffer(&self) -> bool {
        self.free.contains(&true)
    }
}

/// A frame being painted: XRGB8888 rows of `width` pixels, `stride` bytes apart.
pub struct FrameMut<'a> {
    pub pixels: &'a mut [u8],
    pub width: u32,
    pub height: u32,
    pub stride: u32,
}

/// A connection to the shim.
pub struct Client {
    sock: Seqpacket,
    screens: BTreeMap<u32, Screen>,
}

impl Client {
    /// Connect to the socket in `$DLBRIDGE_SOCKET`, or the default path.
    pub fn connect() -> Result<Client> {
        let path = std::env::var_os(SOCKET_ENV)
            .map_or_else(|| PathBuf::from(DEFAULT_SOCKET), PathBuf::from);
        Client::connect_to(&path)
    }

    /// Connect to the shim's socket at `path` and check its protocol version.
    pub fn connect_to(path: &Path) -> Result<Client> {
        let sock = Seqpacket::connect(path)
            .map_err(|source| Error::Connect { path: path.to_owned(), source })?;
        if !wait_readable([sock.as_fd()], HELLO_TIMEOUT_MS)?[0] {
            return Err(Error::Protocol("no greeting from the shim".into()));
        }
        let mut buf = [0u8; MAX_MESSAGE];
        let p = sock.recv(&mut buf)?;
        let msg = &buf[..p.len];
        if p.len == 0 {
            return Err(Error::Closed);
        }
        if Busy::from_bytes(msg).is_some() {
            return Err(Error::Busy);
        }
        let hello = Hello::from_bytes(msg)
            .ok_or_else(|| Error::Protocol(format!("unexpected greeting {:?}", message_id(msg))))?;
        if hello.version != PROTOCOL_VERSION {
            return Err(Error::Version { shim: hello.version, client: PROTOCOL_VERSION });
        }
        sock.set_nonblocking(true)?;
        Ok(Client { sock, screens: BTreeMap::new() })
    }

    /// Wait up to `timeout` (`None` = forever) for the shim, or until `waker` is woken, then
    /// handle everything the shim sent. Returns empty on timeout, on a wake with nothing from the
    /// shim, or when interrupted by a signal.
    pub fn poll(&mut self, timeout: Option<Duration>, waker: Option<&Waker>) -> Result<Vec<Event>> {
        let ms = timeout.map_or(-1, |t| t.as_millis().min(i32::MAX as u128) as i32);
        let mut events = Vec::new();
        let shim = match waker {
            Some(w) => {
                let [shim, woken] = wait_readable([self.sock.as_fd(), w.event().as_fd()], ms)?;
                if woken {
                    w.event().drain();
                }
                shim
            }
            None => wait_readable([self.sock.as_fd()], ms)?[0],
        };
        if !shim {
            return Ok(events);
        }
        let mut buf = [0u8; MAX_MESSAGE];
        loop {
            let p = match self.sock.recv(&mut buf) {
                Ok(p) => p,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            };
            if p.len == 0 {
                return Err(Error::Closed);
            }
            if p.truncated {
                return Err(Error::Protocol("oversized message".into()));
            }
            let msg = &buf[..p.len];
            if let Some(m) = ScreenAdded::from_bytes(msg) {
                let fd = p.fd.ok_or_else(|| Error::Protocol("screen without memory".into()))?;
                let screen = new_screen(&m, fd.as_fd())?;
                events.push(Event::Added(screen.id));
                self.screens.insert(screen.id, screen);
            } else if let Some(m) = ScreenRemoved::from_bytes(msg) {
                let screen = m.screen;
                if self.screens.remove(&screen).is_some() {
                    events.push(Event::Removed(screen));
                }
            } else if let Some(m) = Released::from_bytes(msg) {
                let (screen, buffer) = (m.screen, m.buffer);
                let free = self.screens.get_mut(&screen)
                    .and_then(|s| s.free.get_mut(buffer as usize));
                if let Some(free) = free {
                    *free = true;
                    events.push(Event::Released(screen));
                }
            }
            // Anything else is unknown to this version: skipped.
        }
        Ok(events)
    }

    pub fn screens(&self) -> impl Iterator<Item = &Screen> {
        self.screens.values()
    }

    pub fn screen(&self, id: u32) -> Option<&Screen> {
        self.screens.get(&id)
    }

    /// Paint the next frame of screen `id` with `paint` and show it. False (and `paint` not called)
    /// if the screen doesn't exist or has no free buffer.
    pub fn draw(&mut self, id: u32, paint: impl FnOnce(&mut FrameMut)) -> Result<bool> {
        let Some(scr) = self.screens.get_mut(&id) else { return Ok(false) };
        let Some(k) = scr.free.iter().position(|&f| f) else { return Ok(false) };
        let (size, width, height, stride) = (scr.buffer_size, scr.width, scr.height, scr.stride);
        let pixels = &mut scr.shm.as_mut_slice()[k * size..(k + 1) * size];
        paint(&mut FrameMut { pixels, width, height, stride });
        scr.free[k] = false;
        self.sock.send(Frame::new(id, k as u32).as_bytes(), None)?;
        Ok(true)
    }
}

impl AsFd for Client {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.sock.as_fd()
    }
}

/// Check a `ScreenAdded` and map its memory.
fn new_screen(m: &ScreenAdded, fd: BorrowedFd) -> Result<Screen> {
    let (width, height, stride) = (m.width, m.height, m.stride);
    let (format, buffers, buffer_size) = (m.format, m.buffers, m.buffer_size as usize);
    if format != FORMAT_XRGB8888 || buffers != BUFFERS {
        return Err(Error::Protocol(format!("unsupported format {format:#x} / {buffers} buffers")));
    }
    if (stride as u64) < width as u64 * 4 || (buffer_size as u64) < stride as u64 * height as u64 {
        return Err(Error::Protocol("inconsistent screen geometry".into()));
    }
    let shm = Shm::map(fd, buffer_size * BUFFERS as usize)?;
    Ok(Screen {
        id: m.screen,
        serial: text_str(&{ m.serial }),
        port: text_str(&{ m.port }),
        width,
        height,
        stride,
        buffer_size,
        shm,
        free: [true; BUFFERS as usize],
    })
}

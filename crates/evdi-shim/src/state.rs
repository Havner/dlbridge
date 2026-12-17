//! The shim's whole state behind one mutex: the screens the daemon opened, the connected client,
//! and every transition between them. Daemon threads (the evdi API) and the server thread (client
//! messages) both lock it; nothing here blocks (client sends are non-blocking) and the lock is
//! never held while the daemon's callbacks run.
//!
//! What the daemon sees, mirroring kernel evdi with a compositor:
//! - a client attaches (or a screen connects while one is attached) = the compositor enables the
//!   output: events `dpms(ON)`, `mode_changed(preferred mode)`, `dpms(ON)`;
//! - `evdi_connect` on a screen already shown = the next commit after a reconnect does a full
//!   modeset again: `mode_changed`, `dpms(ON)`;
//! - the client goes away / the screen is withdrawn = output disabled: `dpms(OFF)`; the daemon
//!   falls back to its idle picture.
//!
//! Threading rule: only the server thread sets or clears `client` (attach/detach), so the fd it
//! polls stays valid. Other threads only send; on a send failure they shut the socket down, which
//! the server thread sees as a hang-up and detaches properly.

use std::collections::BTreeMap;
use std::ffi::c_int;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::sync::{Mutex, MutexGuard, Once, OnceLock};

use dlbridge_proto::protocol::*;
use dlbridge_proto::sys::{EventFd, Seqpacket, Shm};
use evdi_abi::{EvdiBuffer, EvdiMode, EvdiRect};

use crate::edid;
use crate::frames::Frames;
use crate::log::{debug, info};
use crate::sys::sealed_memfd;

/// DRM DPMS levels carried by the `dpms` event.
pub const DPMS_ON: c_int = 0;
pub const DPMS_OFF: c_int = 3;

/// An event for the daemon, delivered from `evdi_handle_events`.
#[derive(Clone, Copy, Debug)]
pub enum Event {
    Dpms(c_int),
    ModeChanged(EvdiMode),
    UpdateReady(c_int),
}

/// A buffer the daemon registered (`evdi_register_buffer`); the address is the daemon's memory.
struct DaemonBuffer {
    id: c_int,
    addr: usize,
    width: c_int,
    height: c_int,
    stride: c_int,
}

/// One screen = one daemon handle. Its key doubles as the screen id on the wire.
struct Screen {
    /// The daemon's name for the device, `usb:<bus>-<ports>`.
    name: String,
    /// USB serial (the client-visible identity).
    serial: String,
    event: EventFd,
    queue: Vec<Event>,
    /// Preferred mode from the EDID of the last `evdi_connect`; `None` while disconnected.
    mode: Option<EvdiMode>,
    buffers: Vec<DaemonBuffer>,
    /// Daemon buffer named by the last `evdi_request_update`: where `grab_pixels` copies to.
    target: c_int,
    frames: Frames,
    /// The client's frame memory; `Some` exactly while the screen is shown to a client.
    shm: Option<Shm>,
}

impl Screen {
    fn push(&mut self, event: Event) {
        self.queue.push(event);
        self.event.signal();
    }

    /// Bytes of one client buffer (rows of `width * 4`).
    fn buffer_size(mode: &EvdiMode) -> usize {
        mode.width as usize * 4 * mode.height as usize
    }
}

pub struct State {
    screens: BTreeMap<u32, Screen>,
    next_key: u32,
    client: Option<Seqpacket>,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();
static SERVER: Once = Once::new();

/// The global state, starting the server thread on first use.
pub fn lock() -> MutexGuard<'static, State> {
    let state = STATE.get_or_init(|| {
        Mutex::new(State { screens: BTreeMap::new(), next_key: 1, client: None })
    });
    SERVER.call_once(crate::server::spawn);
    // panic = "abort": a poisoned lock can't be observed; take the data either way.
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Send to the client if there is one; on failure shut the socket down (see module docs).
fn send(client: Option<&Seqpacket>, msg: &[u8], fd: Option<BorrowedFd>) {
    let Some(client) = client else { return };
    if let Err(e) = client.send(msg, fd) {
        // EPIPE/ECONNRESET = the client is going away (the server thread logs the detach).
        if !matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset) {
            info!("client send failed: {e}; dropping the client");
        }
        client.shutdown();
    }
}

impl State {
    // --- daemon side -------------------------------------------------------------------------

    /// `evdi_open_attached_to`: a new screen for USB device `name` (`usb:<bus>-<ports>`).
    pub fn open(&mut self, name: String) -> Option<u32> {
        let event = match EventFd::new() {
            Ok(e) => e,
            Err(e) => {
                info!("{name}: eventfd: {e}");
                return None;
            }
        };
        let serial = usb_serial(&name);
        let key = self.next_key;
        self.next_key += 1;
        info!("{name}: opened as screen {key}, serial {serial}");
        self.screens.insert(key, Screen {
            name,
            serial,
            event,
            queue: Vec::new(),
            mode: None,
            buffers: Vec::new(),
            target: -1,
            frames: Frames::default(),
            shm: None,
        });
        Some(key)
    }

    /// `evdi_connect[2]`: the monitor with `edid` is attached.
    pub fn connect(&mut self, key: u32, edid: &[u8]) {
        let Some(scr) = self.screens.get_mut(&key) else { return };
        let Some(mode) = edid::preferred_mode(edid) else {
            info!("{}: connect with an unusable EDID ({} bytes), ignored", scr.name, edid.len());
            return;
        };
        let was = scr.mode.replace(mode);
        info!("{}: connected, {}x{}@{}", scr.name, mode.width, mode.height, mode.refresh_rate);
        match (was, scr.shm.is_some()) {
            (Some(old), true) if old == mode => {
                scr.push(Event::ModeChanged(mode));
                scr.push(Event::Dpms(DPMS_ON));
            }
            (_, true) => {
                self.withdraw(key, true);
                self.show(key);
            }
            (_, false) => self.show(key),
        }
    }

    /// `evdi_disconnect`: the monitor is gone.
    pub fn disconnect(&mut self, key: u32) {
        self.withdraw(key, true);
        if let Some(scr) = self.screens.get_mut(&key)
            && scr.mode.take().is_some()
        {
            info!("{}: disconnected", scr.name);
        }
    }

    /// `evdi_close`: the handle is gone.
    pub fn close(&mut self, key: u32) {
        self.disconnect(key);
        if let Some(scr) = self.screens.remove(&key) {
            info!("{}: closed", scr.name);
        }
    }

    pub fn register_buffer(&mut self, key: u32, b: &EvdiBuffer) {
        let Some(scr) = self.screens.get_mut(&key) else { return };
        debug!("{}: register buffer {} {}x{} stride {}", scr.name, b.id, b.width, b.height, b.stride);
        scr.buffers.retain(|d| d.id != b.id);
        scr.buffers.push(DaemonBuffer {
            id: b.id,
            addr: b.buffer as usize,
            width: b.width,
            height: b.height,
            stride: b.stride,
        });
    }

    pub fn unregister_buffer(&mut self, key: u32, id: c_int) {
        let Some(scr) = self.screens.get_mut(&key) else { return };
        debug!("{}: unregister buffer {id}", scr.name);
        scr.buffers.retain(|d| d.id != id);
    }

    /// `evdi_request_update`: true = grab now, false = wait for `update_ready`.
    pub fn request_update(&mut self, key: u32, id: c_int) -> bool {
        let Some(scr) = self.screens.get_mut(&key) else { return false };
        scr.target = id;
        scr.frames.request()
    }

    /// `evdi_grab_pixels`: copy the pending frame into the requested daemon buffer and give the
    /// client its buffer back. The damage rect, or `None` if there was nothing to copy.
    pub fn grab(&mut self, key: u32) -> Option<EvdiRect> {
        let State { screens, client, .. } = self;
        let scr = screens.get_mut(&key)?;
        let k = scr.frames.take()?;
        let rect = copy_frame(scr, k);
        send(client.as_ref(), Released::new(key, k).as_bytes(), None);
        if rect.is_none() {
            info!("{}: grab into unknown buffer {}, frame dropped", scr.name, scr.target);
        }
        rect
    }

    /// `evdi_handle_events`: the events queued for the daemon, oldest first.
    pub fn take_events(&mut self, key: u32) -> Vec<Event> {
        let Some(scr) = self.screens.get_mut(&key) else { return Vec::new() };
        // Drain before taking: an event queued after this is signalled anew.
        scr.event.drain();
        std::mem::take(&mut scr.queue)
    }

    /// `evdi_get_event_ready`: the fd the daemon polls.
    pub fn event_fd(&self, key: u32) -> RawFd {
        self.screens.get(&key).map_or(-1, |s| s.event.as_fd().as_raw_fd())
    }

    // --- client side (server thread only) ----------------------------------------------------

    pub fn has_client(&self) -> bool {
        self.client.is_some()
    }

    /// The client's fd, for the server thread to poll.
    pub fn client_fd(&self) -> Option<RawFd> {
        use std::os::fd::AsRawFd;
        self.client.as_ref().map(|c| c.as_fd().as_raw_fd())
    }

    /// The client socket, for the server thread to receive on.
    pub fn client(&self) -> Option<&Seqpacket> {
        self.client.as_ref()
    }

    /// A client connected: greet it and show it every connected screen.
    pub fn attach(&mut self, client: Seqpacket) {
        send(Some(&client), Hello::new().as_bytes(), None);
        self.client = Some(client);
        let keys: Vec<u32> = self.screens.keys().copied().collect();
        for key in keys {
            self.show(key);
        }
    }

    /// The client is gone: every screen it had goes dark.
    pub fn detach(&mut self) {
        self.client = None;
        let keys: Vec<u32> = self.screens.keys().copied().collect();
        for key in keys {
            self.withdraw(key, false);
        }
    }

    /// A message from the client (already length-checked by the decoders).
    pub fn on_message(&mut self, msg: &[u8]) {
        let Some(frame) = Frame::from_bytes(msg) else {
            info!("bad client message (id {:?}, {} bytes), ignored", message_id(msg), msg.len());
            return;
        };
        let (key, k) = (frame.screen, frame.buffer);
        let State { screens, client, .. } = self;
        let Some(scr) = screens.get_mut(&key).filter(|s| s.shm.is_some()) else {
            debug!("frame for unknown screen {key}, ignored");
            return;
        };
        if k >= BUFFERS {
            info!("{}: frame in buffer {k} out of range, ignored", scr.name);
            return;
        }
        let done = scr.frames.submit(k);
        if let Some(old) = done.released {
            send(client.as_ref(), Released::new(key, old).as_bytes(), None);
        }
        if done.notify {
            let target = scr.target;
            scr.push(Event::UpdateReady(target));
        }
    }

    // --- transitions -------------------------------------------------------------------------

    /// Show screen `key` to the client, if both are there: hand over fresh frame memory, enable
    /// the daemon's output.
    fn show(&mut self, key: u32) {
        let State { screens, client, .. } = self;
        let Some(scr) = screens.get_mut(&key) else { return };
        let (Some(mode), Some(sock)) = (scr.mode, client.as_ref()) else { return };
        if scr.shm.is_some() {
            return;
        }
        let size = Screen::buffer_size(&mode);
        let (fd, shm) = match new_frame_memory(size * BUFFERS as usize) {
            Ok(v) => v,
            Err(e) => {
                info!("{}: frame memory: {e}", scr.name);
                return;
            }
        };
        let added = ScreenAdded {
            msg: MSG_SCREEN_ADDED,
            screen: key,
            serial: text_field(&scr.serial),
            port: text_field(scr.name.strip_prefix("usb:").unwrap_or(&scr.name)),
            width: mode.width as u32,
            height: mode.height as u32,
            stride: mode.width as u32 * 4,
            format: FORMAT_XRGB8888,
            buffers: BUFFERS,
            buffer_size: size as u32,
        };
        send(Some(sock), added.as_bytes(), Some(fd.as_fd()));
        scr.shm = Some(shm);
        scr.frames.clear_pending();
        scr.push(Event::Dpms(DPMS_ON));
        scr.push(Event::ModeChanged(mode));
        scr.push(Event::Dpms(DPMS_ON));
        info!("{}: shown to the client as screen {key}", scr.name);
    }

    /// Stop showing screen `key`: tell the client (if `tell`), drop the memory, output off.
    fn withdraw(&mut self, key: u32, tell: bool) {
        let State { screens, client, .. } = self;
        let Some(scr) = screens.get_mut(&key) else { return };
        if scr.shm.take().is_none() {
            return;
        }
        if tell {
            send(client.as_ref(), ScreenRemoved::new(key).as_bytes(), None);
        }
        scr.frames.clear_pending();
        scr.push(Event::Dpms(DPMS_OFF));
        info!("{}: withdrawn", scr.name);
    }
}

/// A sealed memfd of `len` bytes and the shim's own mapping of it.
fn new_frame_memory(len: usize) -> std::io::Result<(OwnedFd, Shm)> {
    let fd = sealed_memfd(len)?;
    let shm = Shm::map(fd.as_fd(), len)?;
    Ok((fd, shm))
}

/// Copy client buffer `k` of `scr` into the daemon buffer named by the last request. Copies the
/// area both buffers cover, row by row (strides may differ).
fn copy_frame(scr: &Screen, k: u32) -> Option<EvdiRect> {
    let mode = scr.mode?;
    let shm = scr.shm.as_ref()?;
    let dst = scr.buffers.iter().find(|b| b.id == scr.target)?;
    let size = Screen::buffer_size(&mode);
    let src_stride = mode.width as usize * 4;
    let cols = mode.width.min(dst.width).max(0) as usize;
    let rows = mode.height.min(dst.height).max(0) as usize;
    let row_bytes = cols * 4;
    if dst.addr == 0 || (dst.stride as usize) < row_bytes || (k as usize + 1) * size > shm.len() {
        return None;
    }
    for y in 0..rows {
        // SAFETY: the source row lies inside buffer `k` of the mapping (checked above, the memfd is
        // sealed at that size); the destination row lies inside the daemon's registered buffer of
        // `dst.height` rows of `dst.stride` bytes, which it keeps alive while registered.
        unsafe {
            std::ptr::copy_nonoverlapping(
                shm.as_ptr().add(k as usize * size + y * src_stride),
                (dst.addr as *mut u8).add(y * dst.stride as usize),
                row_bytes,
            );
        }
    }
    Some(EvdiRect { x1: 0, y1: 0, x2: cols as c_int, y2: rows as c_int })
}

/// The USB serial of `name` (`usb:<bus>-<ports>`, as the daemon names devices) from sysfs; falls
/// back to the name itself so the screen still has a stable id.
fn usb_serial(name: &str) -> String {
    let dev = name.strip_prefix("usb:").unwrap_or(name);
    let valid = !dev.is_empty() && dev.bytes().all(|b| b.is_ascii_digit() || b == b'-' || b == b'.');
    let serial = valid
        .then(|| std::fs::read_to_string(format!("/sys/bus/usb/devices/{dev}/serial")).ok())
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    serial.unwrap_or_else(|| {
        info!("{name}: no USB serial, using the name as the id");
        name.to_string()
    })
}

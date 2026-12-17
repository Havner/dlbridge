//! The wire: socket location, message ids, the fixed-size message structs, the frame buffer layout.
//!
//! Transport is a `SOCK_SEQPACKET` Unix socket: every `send` is one message, boundaries are kept,
//! and a file descriptor can ride along (`SCM_RIGHTS`). Each message is one `#[repr(C, packed)]`
//! struct whose bytes are the wire form, starting with its `u32` message id. Both ends are on the
//! same host, so integers are in native byte order.
//!
//! Conversation:
//! - shim -> client, on connect: [`Hello`] (protocol version), or [`Busy`] and close (one client at
//!   a time).
//! - shim -> client: [`ScreenAdded`] + the screen's frame memory (a sealed memfd) for every screen
//!   present now or later; [`ScreenRemoved`] when one goes away.
//! - client -> shim: [`Frame`] = buffer `k` of a screen holds a complete new frame.
//! - shim -> client: [`Released`] = buffer `k` is free again (its frame was copied out, or a newer
//!   frame replaced it before it was shown). A buffer is the client's from `ScreenAdded` or
//!   `Released` until it sends it in a `Frame`.
//!
//! The shim decodes untrusted input (it runs as root): decoders require the exact length and
//! return `None` for anything else, never panic.

/// Bumped on any incompatible change to this module; the client refuses a different version.
pub const PROTOCOL_VERSION: u32 = 2;

/// Default socket path. The directory comes from the service (systemd `RuntimeDirectory=dlbridge`).
pub const DEFAULT_SOCKET: &str = "/run/dlbridge/dlbridge.sock";
/// Environment variable overriding [`DEFAULT_SOCKET`], read by both ends.
pub const SOCKET_ENV: &str = "DLBRIDGE_SOCKET";

/// Frame buffers per screen (double buffering).
pub const BUFFERS: u32 = 2;
/// DRM fourcc `XR24`: 32-bit pixels, little-endian bytes B, G, R, unused.
pub const FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
/// Bytes of each text field in [`ScreenAdded`] (serial, port), NUL-padded.
pub const TEXT_LEN: usize = 32;
/// Receive buffer size: larger than any message, so an oversized one shows up as truncated.
pub const MAX_MESSAGE: usize = 128;

pub const MSG_HELLO: u32 = 1;
pub const MSG_BUSY: u32 = 2;
pub const MSG_SCREEN_ADDED: u32 = 3;
pub const MSG_SCREEN_REMOVED: u32 = 4;
pub const MSG_RELEASED: u32 = 5;
pub const MSG_FRAME: u32 = 16;

/// A message struct whose in-memory bytes are its wire form.
///
/// # Safety
/// Implementors are `#[repr(C, packed)]` (align 1, no padding) with only plain integer/array
/// fields, so every bit pattern is a valid value; their first field is the `u32` message id.
/// Fields are read by value, never by reference. Each has a `size_of` assert.
pub unsafe trait Wire: Copy {
    /// This message's id (the first 4 bytes on the wire).
    const MSG: u32;

    /// The struct's bytes - the wire form.
    fn as_bytes(&self) -> &[u8] {
        // SAFETY: packed POD (trait contract): its `size_of` bytes are exactly the wire layout.
        unsafe {
            core::slice::from_raw_parts((self as *const Self).cast::<u8>(), size_of::<Self>())
        }
    }

    /// Parse a whole message: `None` unless the length is exact and the id is `Self::MSG`.
    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != size_of::<Self>() || message_id(bytes) != Some(Self::MSG) {
            return None;
        }
        // SAFETY: length checked; `read_unaligned` copes with any alignment; every bit pattern is
        // a valid `Self` (trait contract).
        Some(unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast::<Self>()) })
    }
}

/// The message id of a received message, to dispatch on (`None` if shorter than an id).
pub fn message_id(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?))
}

/// shim -> client, first message after connecting.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct Hello {
    pub msg: u32,
    pub version: u32,
}
const _: () = assert!(size_of::<Hello>() == 8);
unsafe impl Wire for Hello {
    const MSG: u32 = MSG_HELLO;
}

impl Hello {
    pub fn new() -> Hello {
        Hello { msg: MSG_HELLO, version: PROTOCOL_VERSION }
    }
}

/// shim -> client instead of [`Hello`]: another client is connected; the shim closes the socket.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct Busy {
    pub msg: u32,
}
const _: () = assert!(size_of::<Busy>() == 4);
unsafe impl Wire for Busy {
    const MSG: u32 = MSG_BUSY;
}

impl Busy {
    pub fn new() -> Busy {
        Busy { msg: MSG_BUSY }
    }
}

/// shim -> client, with the screen's frame memory as `SCM_RIGHTS` fd: a memfd of
/// `buffers * buffer_size` bytes, sealed against resizing; buffer `k` starts at
/// `k * buffer_size`, rows `stride` bytes apart, pixels in `format`. All buffers start free.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct ScreenAdded {
    pub msg: u32,
    /// The screen's id in this connection (in every later message about it).
    pub screen: u32,
    /// USB serial of the device, NUL-padded: identifies the physical screen across replugs.
    pub serial: [u8; TEXT_LEN],
    /// USB port path of the device (`<bus>-<port>[.<port>...]`, e.g. `2-9.3`), NUL-padded:
    /// identifies the socket it is plugged into, whatever device that is.
    pub port: [u8; TEXT_LEN],
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: u32,
    pub buffers: u32,
    pub buffer_size: u32,
}
const _: () = assert!(size_of::<ScreenAdded>() == 96);
unsafe impl Wire for ScreenAdded {
    const MSG: u32 = MSG_SCREEN_ADDED;
}

/// Pack `text` into a fixed text field (cut at [`TEXT_LEN`] bytes, NUL-padded).
pub fn text_field(text: &str) -> [u8; TEXT_LEN] {
    let mut field = [0; TEXT_LEN];
    let n = text.len().min(TEXT_LEN);
    field[..n].copy_from_slice(&text.as_bytes()[..n]);
    field
}

/// A fixed text field as text (up to the first NUL; invalid UTF-8 replaced).
pub fn text_str(field: &[u8; TEXT_LEN]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(TEXT_LEN);
    String::from_utf8_lossy(&field[..end]).into_owned()
}

/// shim -> client: the screen is gone; unmap its memory, forget its id.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct ScreenRemoved {
    pub msg: u32,
    pub screen: u32,
}
const _: () = assert!(size_of::<ScreenRemoved>() == 8);
unsafe impl Wire for ScreenRemoved {
    const MSG: u32 = MSG_SCREEN_REMOVED;
}

impl ScreenRemoved {
    pub fn new(screen: u32) -> ScreenRemoved {
        ScreenRemoved { msg: MSG_SCREEN_REMOVED, screen }
    }
}

/// shim -> client: `buffer` of `screen` is free for the client again.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct Released {
    pub msg: u32,
    pub screen: u32,
    pub buffer: u32,
}
const _: () = assert!(size_of::<Released>() == 12);
unsafe impl Wire for Released {
    const MSG: u32 = MSG_RELEASED;
}

impl Released {
    pub fn new(screen: u32, buffer: u32) -> Released {
        Released { msg: MSG_RELEASED, screen, buffer }
    }
}

/// client -> shim: `buffer` of `screen` holds a complete frame; show it (replacing any frame not
/// shown yet).
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct Frame {
    pub msg: u32,
    pub screen: u32,
    pub buffer: u32,
}
const _: () = assert!(size_of::<Frame>() == 12);
unsafe impl Wire for Frame {
    const MSG: u32 = MSG_FRAME;
}

impl Frame {
    pub fn new(screen: u32, buffer: u32) -> Frame {
        Frame { msg: MSG_FRAME, screen, buffer }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let f = Frame::new(7, 1);
        let back = Frame::from_bytes(f.as_bytes()).unwrap();
        assert_eq!({ back.screen }, 7);
        assert_eq!({ back.buffer }, 1);
        assert_eq!(message_id(f.as_bytes()), Some(MSG_FRAME));
    }

    #[test]
    fn rejects_wrong_length_and_id() {
        let f = Frame::new(1, 0);
        let b = f.as_bytes();
        assert!(Frame::from_bytes(&b[..11]).is_none());
        let mut long = b.to_vec();
        long.push(0);
        assert!(Frame::from_bytes(&long).is_none());
        assert!(Released::from_bytes(b).is_none());
        assert!(message_id(&b[..3]).is_none());
    }

    #[test]
    fn text_fields() {
        let added = ScreenAdded {
            msg: MSG_SCREEN_ADDED,
            screen: 1,
            serial: text_field("WWIN123"),
            port: text_field("2-9.3"),
            width: 1024,
            height: 768,
            stride: 4096,
            format: FORMAT_XRGB8888,
            buffers: BUFFERS,
            buffer_size: 4096 * 768,
        };
        let back = ScreenAdded::from_bytes(added.as_bytes()).unwrap();
        let (serial, port) = (back.serial, back.port);
        assert_eq!(text_str(&serial), "WWIN123");
        assert_eq!(text_str(&port), "2-9.3");
        assert_eq!(text_field(&"x".repeat(40)), [b'x'; TEXT_LEN]);
    }
}

//! `evdi-abi` - the libevdi C ABI, the single canonical Rust mirror of evdi's `library/evdi_lib.h`
//! (libevdi 1.15.1): the structs passed across the API, the event callbacks, the constants, and
//! the exact signature of every exported function.
//!
//! The ABI is fixed by libevdi and consumed by a closed program (DisplayLinkManager), so nothing
//! here is ours to redesign: field order, types and padding follow the C header exactly, checked by
//! size asserts on 64-bit targets. Every crate that implements or forwards the libevdi API
//! (`evdi-shim`, `evdi-trace`) takes its types from here, and pins each exported function against
//! its alias in [`sig`] (`const _: sig::evdi_open = evdi_open;`), so a signature can't drift.
//!
//! Pure data, no dependencies, no logic.

use std::ffi::{c_char, c_int, c_uint, c_void};

/// The libevdi version this ABI mirrors; `evdi_get_lib_version` reports it. The daemon refuses a
/// library whose version it considers incompatible.
pub const LIBEVDI_VERSION_MAJOR: c_int = 1;
pub const LIBEVDI_VERSION_MINOR: c_int = 15;
pub const LIBEVDI_VERSION_PATCH: c_int = 1;

/// Capacity the caller's `rects` array must have for `evdi_grab_pixels`: the real library writes up
/// to this many and ignores the `*num_rects` value passed in (it is output only). Not in the header
/// (`MAX_DIRTS` in `evdi_lib.c`), but part of the contract callers rely on.
pub const GRAB_PIXELS_MAX_RECTS: usize = 16;

/// `enum evdi_device_status`, returned by `evdi_check_device` (a C enum: int-sized).
pub type EvdiDeviceStatus = c_int;
pub const AVAILABLE: EvdiDeviceStatus = 0;
pub const UNRECOGNIZED: EvdiDeviceStatus = 1;
pub const NOT_PRESENT: EvdiDeviceStatus = 2;

/// `struct evdi_device_context`: opaque to callers, defined by the implementation.
#[repr(C)]
pub struct EvdiDeviceContext {
    _opaque: [u8; 0],
}

/// `evdi_handle`; null (`EVDI_INVALID_HANDLE`) means failure.
pub type EvdiHandle = *mut EvdiDeviceContext;

/// `evdi_selectable`: a file descriptor the caller polls for readability, then calls
/// `evdi_handle_events`.
pub type EvdiSelectable = c_int;

/// `struct evdi_lib_version`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct EvdiLibVersion {
    pub version_major: c_int,
    pub version_minor: c_int,
    pub version_patchlevel: c_int,
}

/// `struct evdi_rect`: a damage rectangle, `x2`/`y2` exclusive.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct EvdiRect {
    pub x1: c_int,
    pub y1: c_int,
    pub x2: c_int,
    pub y2: c_int,
}

/// `struct evdi_mode`: what the compositor set, delivered by `mode_changed_handler`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EvdiMode {
    pub width: c_int,
    pub height: c_int,
    pub refresh_rate: c_int,
    pub bits_per_pixel: c_int,
    /// DRM fourcc.
    pub pixel_format: c_uint,
}

/// `struct evdi_buffer`: a caller-owned pixel buffer registered under `id`; `evdi_grab_pixels`
/// copies the frame into it.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct EvdiBuffer {
    pub id: c_int,
    pub buffer: *mut c_void,
    pub width: c_int,
    pub height: c_int,
    pub stride: c_int,
    pub rects: *mut EvdiRect,
    pub rect_count: c_int,
}

/// `struct evdi_cursor_set`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct EvdiCursorSet {
    pub hot_x: i32,
    pub hot_y: i32,
    pub width: u32,
    pub height: u32,
    pub enabled: u8,
    pub buffer_length: u32,
    pub buffer: *mut u32,
    pub pixel_format: u32,
    pub stride: u32,
}

/// `struct evdi_cursor_move`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct EvdiCursorMove {
    pub x: i32,
    pub y: i32,
}

/// `struct evdi_ddcci_data`: a DDC/CI request from the host side, answered by
/// `evdi_ddcci_response`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct EvdiDdcciData {
    pub address: u16,
    pub flags: u16,
    pub buffer_length: u32,
    pub buffer: *mut u8,
}

/// `struct evdi_event_context`: the caller's callbacks, invoked from inside `evdi_handle_events`.
/// A null handler is skipped. `user_data` is passed back to every handler.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct EvdiEventContext {
    pub dpms_handler: Option<unsafe extern "C" fn(dpms_mode: c_int, user_data: *mut c_void)>,
    pub mode_changed_handler: Option<unsafe extern "C" fn(mode: EvdiMode, user_data: *mut c_void)>,
    pub update_ready_handler:
        Option<unsafe extern "C" fn(buffer_to_be_updated: c_int, user_data: *mut c_void)>,
    pub crtc_state_handler: Option<unsafe extern "C" fn(state: c_int, user_data: *mut c_void)>,
    pub cursor_set_handler:
        Option<unsafe extern "C" fn(cursor_set: EvdiCursorSet, user_data: *mut c_void)>,
    pub cursor_move_handler:
        Option<unsafe extern "C" fn(cursor_move: EvdiCursorMove, user_data: *mut c_void)>,
    pub ddcci_data_handler:
        Option<unsafe extern "C" fn(ddcci_data: EvdiDdcciData, user_data: *mut c_void)>,
    pub user_data: *mut c_void,
}

/// `struct evdi_logging`: a printf-style sink for the library's messages; with a null `function`
/// the real library prints to stdout.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct EvdiLogging {
    pub function: Option<unsafe extern "C" fn(user_data: *mut c_void, fmt: *const c_char, ...)>,
    pub user_data: *mut c_void,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::size_of;
    assert!(size_of::<EvdiLibVersion>() == 12);
    assert!(size_of::<EvdiRect>() == 16);
    assert!(size_of::<EvdiMode>() == 20);
    assert!(size_of::<EvdiBuffer>() == 48);
    assert!(size_of::<EvdiCursorSet>() == 40);
    assert!(size_of::<EvdiCursorMove>() == 8);
    assert!(size_of::<EvdiDdcciData>() == 16);
    assert!(size_of::<EvdiEventContext>() == 64);
    assert!(size_of::<EvdiLogging>() == 16);
};

/// The signature of every function libevdi exports, as a function pointer type named like the
/// function. DisplayLinkManager 6.x imports all of these but `evdi_open_attached_to_fixed` and
/// `Xorg_running`.
#[allow(non_camel_case_types)]
pub mod sig {
    use super::*;

    pub type evdi_check_device = unsafe extern "C" fn(device: c_int) -> EvdiDeviceStatus;
    pub type evdi_open = unsafe extern "C" fn(device: c_int) -> EvdiHandle;
    pub type evdi_add_device = unsafe extern "C" fn() -> c_int;
    /// Deprecated upstream in favour of `evdi_open_attached_to_fixed`, but it is the one the
    /// daemon imports. The argument is a NUL-terminated USB sysfs path (or null).
    pub type evdi_open_attached_to =
        unsafe extern "C" fn(sysfs_parent_device: *const c_char) -> EvdiHandle;
    pub type evdi_open_attached_to_fixed =
        unsafe extern "C" fn(sysfs_parent_device: *const c_char, length: usize) -> EvdiHandle;
    pub type evdi_close = unsafe extern "C" fn(handle: EvdiHandle);
    pub type evdi_connect = unsafe extern "C" fn(
        handle: EvdiHandle,
        edid: *const u8,
        edid_length: c_uint,
        sku_area_limit: u32,
    );
    pub type evdi_connect2 = unsafe extern "C" fn(
        handle: EvdiHandle,
        edid: *const u8,
        edid_length: c_uint,
        pixel_area_limit: u32,
        pixel_per_second_limit: u32,
    );
    pub type evdi_disconnect = unsafe extern "C" fn(handle: EvdiHandle);
    pub type evdi_enable_cursor_events = unsafe extern "C" fn(handle: EvdiHandle, enable: bool);
    pub type evdi_grab_pixels =
        unsafe extern "C" fn(handle: EvdiHandle, rects: *mut EvdiRect, num_rects: *mut c_int);
    pub type evdi_register_buffer = unsafe extern "C" fn(handle: EvdiHandle, buffer: EvdiBuffer);
    pub type evdi_unregister_buffer = unsafe extern "C" fn(handle: EvdiHandle, buffer_id: c_int);
    /// True = a frame is ready, grab now; false = wait for `update_ready_handler`.
    pub type evdi_request_update =
        unsafe extern "C" fn(handle: EvdiHandle, buffer_id: c_int) -> bool;
    pub type evdi_ddcci_response = unsafe extern "C" fn(
        handle: EvdiHandle,
        buffer: *const u8,
        buffer_length: u32,
        result: bool,
    );
    pub type evdi_handle_events =
        unsafe extern "C" fn(handle: EvdiHandle, evtctx: *mut EvdiEventContext);
    pub type evdi_get_event_ready = unsafe extern "C" fn(handle: EvdiHandle) -> EvdiSelectable;
    pub type evdi_get_lib_version = unsafe extern "C" fn(version: *mut EvdiLibVersion);
    pub type evdi_set_logging = unsafe extern "C" fn(logging: EvdiLogging);
    #[allow(non_snake_case)]
    pub type Xorg_running = unsafe extern "C" fn() -> bool;
}

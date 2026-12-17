//! `evdi-shim` - a replacement `libevdi.so.1` loaded by DisplayLink's closed `DisplayLinkManager`.
//!
//! The real libevdi is the daemon's only link to the desktop: it talks to the `evdi` kernel module,
//! whose virtual DRM cards a compositor draws into. This library implements the same C API, but
//! plays the compositor itself: it accepts the monitors the daemon connects, drives each at the
//! preferred mode of its EDID, and answers the daemon's pixel grabs with frames pushed by a
//! `dlbridge` client over a Unix socket + shared memory (see `dlbridge-proto`). No kernel evdi, no
//! DRM card, nothing a compositor can see. With no client attached the screens are off, and the
//! daemon shows its idle picture.
//!
//! Runs as root inside a foreign process: no panics across the ABI (`panic = "abort"`), no heavy
//! dependencies, every client message length-checked, the shared memory sealed against resizing.
//!
//! Handles given to the daemon are screen keys, not pointers: a stale or bogus handle finds no
//! screen and the call does nothing, instead of touching freed memory.
//!
//! Modules: [`state`] (all state and transitions), [`server`] (the client socket thread),
//! [`frames`] (frame hand-off logic), [`edid`] (mode from EDID), [`sys`] (eventfd, memfd), [`log`].

use std::ffi::{CStr, c_char, c_int, c_uint};

use evdi_abi::*;

mod edid;
mod frames;
mod log;
mod server;
mod state;
mod sys;

use log::{debug, info};
use state::Event;

fn key(handle: EvdiHandle) -> u32 {
    handle as usize as u32
}

fn handle(key: u32) -> EvdiHandle {
    key as usize as EvdiHandle
}

/// Bytes at `ptr`, or empty for null.
///
/// # Safety
/// `ptr` is null or points to `len` readable bytes for the returned lifetime.
unsafe fn bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if ptr.is_null() { &[] } else { unsafe { std::slice::from_raw_parts(ptr, len) } }
}

fn open(name: String) -> EvdiHandle {
    state::lock().open(name).map_or(std::ptr::null_mut(), handle)
}

// Every export is pinned to its `evdi_abi::sig` alias by a `const _`, so a signature mismatch is a
// compile error.

/// Numbered evdi cards don't exist here; only USB-attached screens.
#[unsafe(no_mangle)]
pub extern "C" fn evdi_check_device(device: c_int) -> EvdiDeviceStatus {
    debug!("evdi_check_device({device}): not supported");
    NOT_PRESENT
}
const _: sig::evdi_check_device = evdi_check_device;

#[unsafe(no_mangle)]
pub extern "C" fn evdi_open(device: c_int) -> EvdiHandle {
    info!("evdi_open({device}): numbered cards not supported");
    std::ptr::null_mut()
}
const _: sig::evdi_open = evdi_open;

#[unsafe(no_mangle)]
pub extern "C" fn evdi_add_device() -> c_int {
    info!("evdi_add_device: not supported");
    0
}
const _: sig::evdi_add_device = evdi_add_device;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_open_attached_to(sysfs_parent_device: *const c_char) -> EvdiHandle {
    if sysfs_parent_device.is_null() {
        info!("evdi_open_attached_to(null): a generic card is not supported");
        return std::ptr::null_mut();
    }
    // SAFETY: the caller passes a NUL-terminated string.
    let name = unsafe { CStr::from_ptr(sysfs_parent_device) };
    open(name.to_string_lossy().into_owned())
}
const _: sig::evdi_open_attached_to = evdi_open_attached_to;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_open_attached_to_fixed(
    sysfs_parent_device: *const c_char,
    length: usize,
) -> EvdiHandle {
    // SAFETY: the caller passes `length` readable bytes (or null).
    let b = unsafe { bytes(sysfs_parent_device.cast(), length) };
    let b = b.split(|&c| c == 0).next().unwrap_or(b);
    if b.is_empty() {
        info!("evdi_open_attached_to_fixed(empty): a generic card is not supported");
        return std::ptr::null_mut();
    }
    open(String::from_utf8_lossy(b).into_owned())
}
const _: sig::evdi_open_attached_to_fixed = evdi_open_attached_to_fixed;

#[unsafe(no_mangle)]
pub extern "C" fn evdi_close(handle: EvdiHandle) {
    state::lock().close(key(handle));
}
const _: sig::evdi_close = evdi_close;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_connect(
    handle: EvdiHandle,
    edid: *const u8,
    edid_length: c_uint,
    _sku_area_limit: u32,
) {
    // SAFETY: the caller passes `edid_length` readable bytes.
    let edid = unsafe { bytes(edid, edid_length as usize) };
    state::lock().connect(key(handle), edid);
}
const _: sig::evdi_connect = evdi_connect;

/// The limits are the device's; the mode comes from its own EDID, which stays within them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_connect2(
    handle: EvdiHandle,
    edid: *const u8,
    edid_length: c_uint,
    _pixel_area_limit: u32,
    _pixel_per_second_limit: u32,
) {
    // SAFETY: the caller passes `edid_length` readable bytes.
    let edid = unsafe { bytes(edid, edid_length as usize) };
    state::lock().connect(key(handle), edid);
}
const _: sig::evdi_connect2 = evdi_connect2;

#[unsafe(no_mangle)]
pub extern "C" fn evdi_disconnect(handle: EvdiHandle) {
    state::lock().disconnect(key(handle));
}
const _: sig::evdi_disconnect = evdi_disconnect;

/// No cursor exists here, so no cursor events either way.
#[unsafe(no_mangle)]
pub extern "C" fn evdi_enable_cursor_events(_handle: EvdiHandle, _enable: bool) {}
const _: sig::evdi_enable_cursor_events = evdi_enable_cursor_events;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_grab_pixels(
    handle: EvdiHandle,
    rects: *mut EvdiRect,
    num_rects: *mut c_int,
) {
    if num_rects.is_null() {
        return;
    }
    let rect = if rects.is_null() { None } else { state::lock().grab(key(handle)) };
    // SAFETY: non-null pointers from the caller: `rects` holds at least one rect (the contract is
    // GRAB_PIXELS_MAX_RECTS), `num_rects` one int.
    unsafe {
        match rect {
            Some(r) => {
                *rects = r;
                *num_rects = 1;
            }
            None => *num_rects = 0,
        }
    }
}
const _: sig::evdi_grab_pixels = evdi_grab_pixels;

#[unsafe(no_mangle)]
pub extern "C" fn evdi_register_buffer(handle: EvdiHandle, buffer: EvdiBuffer) {
    state::lock().register_buffer(key(handle), &buffer);
}
const _: sig::evdi_register_buffer = evdi_register_buffer;

#[unsafe(no_mangle)]
pub extern "C" fn evdi_unregister_buffer(handle: EvdiHandle, buffer_id: c_int) {
    state::lock().unregister_buffer(key(handle), buffer_id);
}
const _: sig::evdi_unregister_buffer = evdi_unregister_buffer;

#[unsafe(no_mangle)]
pub extern "C" fn evdi_request_update(handle: EvdiHandle, buffer_id: c_int) -> bool {
    state::lock().request_update(key(handle), buffer_id)
}
const _: sig::evdi_request_update = evdi_request_update;

/// DDC/CI requests never come (no host side to send them).
#[unsafe(no_mangle)]
pub extern "C" fn evdi_ddcci_response(
    _handle: EvdiHandle,
    _buffer: *const u8,
    _buffer_length: u32,
    _result: bool,
) {
}
const _: sig::evdi_ddcci_response = evdi_ddcci_response;

/// Deliver the queued events to the caller's handlers, with the state unlocked (a handler may call
/// back into the API, e.g. `evdi_grab_pixels` from `update_ready`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_handle_events(handle: EvdiHandle, evtctx: *mut EvdiEventContext) {
    let events = state::lock().take_events(key(handle));
    if evtctx.is_null() {
        return;
    }
    // SAFETY: non-null, the caller's context for the duration of the call.
    let ctx = unsafe { *evtctx };
    for event in events {
        debug!("screen {}: event {event:?}", key(handle));
        // SAFETY: the caller's handlers, called with its own user_data as the API specifies.
        unsafe {
            match event {
                Event::Dpms(mode) => {
                    if let Some(f) = ctx.dpms_handler {
                        f(mode, ctx.user_data);
                    }
                }
                Event::ModeChanged(mode) => {
                    if let Some(f) = ctx.mode_changed_handler {
                        f(mode, ctx.user_data);
                    }
                }
                Event::UpdateReady(buffer) => {
                    if let Some(f) = ctx.update_ready_handler {
                        f(buffer, ctx.user_data);
                    }
                }
            }
        }
    }
}
const _: sig::evdi_handle_events = evdi_handle_events;

#[unsafe(no_mangle)]
pub extern "C" fn evdi_get_event_ready(handle: EvdiHandle) -> EvdiSelectable {
    state::lock().event_fd(key(handle))
}
const _: sig::evdi_get_event_ready = evdi_get_event_ready;

/// The libevdi version whose API this implements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_get_lib_version(version: *mut EvdiLibVersion) {
    if version.is_null() {
        return;
    }
    // SAFETY: non-null pointer from the caller to a version struct.
    unsafe {
        *version = EvdiLibVersion {
            version_major: LIBEVDI_VERSION_MAJOR,
            version_minor: LIBEVDI_VERSION_MINOR,
            version_patchlevel: LIBEVDI_VERSION_PATCH,
        };
    }
    // First call the daemon makes: start the server now rather than on the first screen.
    drop(state::lock());
}
const _: sig::evdi_get_lib_version = evdi_get_lib_version;

/// The shim logs to stderr on its own; the caller's sink is not needed.
#[unsafe(no_mangle)]
pub extern "C" fn evdi_set_logging(_logging: EvdiLogging) {}
const _: sig::evdi_set_logging = evdi_set_logging;

/// No X server is involved, whatever runs on the desktop.
#[unsafe(no_mangle)]
pub extern "C" fn Xorg_running() -> bool {
    false
}
const _: sig::Xorg_running = Xorg_running;

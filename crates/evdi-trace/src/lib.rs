//! `evdi-trace` - a logging pass-through `libevdi.so.1`: exports the whole libevdi API, forwards
//! every call to the real libevdi and logs it (arguments, results, time spent), including the
//! events the real library delivers to the caller's callbacks inside `evdi_handle_events`.
//!
//! Loaded by DisplayLinkManager in place of the real library (via `LD_LIBRARY_PATH`), it records
//! exactly how the daemon drives libevdi: the call sequence, how USB devices map to handles, the
//! EDIDs, the buffer and frame flow. Useful for any libevdi consumer, not tied to this one.
//!
//! Environment:
//! - `EVDI_TRACE_REAL` - path of the real library (default `/usr/lib64/libevdi.so.1`). It is
//!   loaded with `RTLD_DEEPBIND`, so its internal calls to its own exported functions stay inside
//!   it instead of resolving back to the same-named functions here.
//! - `EVDI_TRACE_LOG` - file to append the log to (default stderr).
//!
//! The real library is loaded on the first call; if it can't be, the process is aborted (there is
//! nothing to forward to, and the caller can't be given a correct answer).

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::fmt::{self, Write as _};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use evdi_abi::*;

const DEFAULT_REAL: &str = "/usr/lib64/libevdi.so.1";

// --- log sink ---------------------------------------------------------------------------------

struct Log {
    start: Instant,
    out: Mutex<Box<dyn Write + Send>>,
}

static LOG: OnceLock<Log> = OnceLock::new();

fn log_line(args: fmt::Arguments) {
    let log = LOG.get_or_init(|| {
        let mut note = None;
        let out: Box<dyn Write + Send> = match std::env::var_os("EVDI_TRACE_LOG") {
            Some(path) => match OpenOptions::new().create(true).append(true).open(&path) {
                Ok(f) => Box::new(f),
                Err(e) => {
                    note = Some(format!("cannot open EVDI_TRACE_LOG {path:?}: {e}, using stderr"));
                    Box::new(io::stderr())
                }
            },
            None => Box::new(io::stderr()),
        };
        let log = Log { start: Instant::now(), out: Mutex::new(out) };
        if let Some(note) = note {
            let mut out = log.out.lock().unwrap_or_else(|e| e.into_inner());
            let _ = writeln!(out, "evdi-trace: {note}");
        }
        log
    });
    let t = log.start.elapsed().as_secs_f64();
    // SAFETY: gettid has no preconditions.
    let tid = unsafe { libc::gettid() };
    let mut out = log.out.lock().unwrap_or_else(|e| e.into_inner());
    let _ = writeln!(out, "{t:11.6} t{tid} {args}");
    let _ = out.flush();
}

macro_rules! trace {
    ($($arg:tt)*) => { log_line(format_args!($($arg)*)) };
}

/// Microseconds since `t0`, for the time a forwarded call took.
fn us(t0: Instant) -> u128 {
    t0.elapsed().as_micros()
}

/// `len` bytes at `ptr` as hex (`-` for null).
fn hex(ptr: *const u8, len: usize) -> String {
    if ptr.is_null() {
        return "-".into();
    }
    // SAFETY: the caller of the traced function promises `len` readable bytes at `ptr`.
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    let mut s = String::with_capacity(len * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// A C string argument for the log (`-` for null).
fn cstr(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return "-".into();
    }
    // SAFETY: the caller of the traced function passes a NUL-terminated string.
    format!("{:?}", unsafe { CStr::from_ptr(ptr) })
}

fn status_name(s: EvdiDeviceStatus) -> &'static str {
    match s {
        AVAILABLE => "AVAILABLE",
        UNRECOGNIZED => "UNRECOGNIZED",
        NOT_PRESENT => "NOT_PRESENT",
        _ => "?",
    }
}

fn rect(r: &EvdiRect) -> String {
    format!("({},{})-({},{})", r.x1, r.y1, r.x2, r.y2)
}

// --- the real library -------------------------------------------------------------------------

/// Declares `Real`, one function pointer per libevdi export (typed by `evdi_abi::sig`), and its
/// loader resolving each by name.
macro_rules! real_api {
    ($($name:ident),* $(,)?) => {
        #[allow(non_snake_case)]
        struct Real {
            $($name: sig::$name,)*
        }

        impl Real {
            fn load(lib: *mut c_void) -> Result<Real, String> {
                Ok(Real {
                    $($name: {
                        let p = sym(lib, concat!(stringify!($name), "\0"))?;
                        // SAFETY: `p` is the real libevdi's function of that name, whose C
                        // signature is `sig::$name` (evdi_lib.h).
                        unsafe { std::mem::transmute::<*mut c_void, sig::$name>(p) }
                    },)*
                })
            }
        }
    };
}

real_api!(
    evdi_check_device,
    evdi_open,
    evdi_add_device,
    evdi_open_attached_to,
    evdi_open_attached_to_fixed,
    evdi_close,
    evdi_connect,
    evdi_connect2,
    evdi_disconnect,
    evdi_enable_cursor_events,
    evdi_grab_pixels,
    evdi_register_buffer,
    evdi_unregister_buffer,
    evdi_request_update,
    evdi_ddcci_response,
    evdi_handle_events,
    evdi_get_event_ready,
    evdi_get_lib_version,
    evdi_set_logging,
    Xorg_running,
);

fn sym(lib: *mut c_void, name: &'static str) -> Result<*mut c_void, String> {
    // SAFETY: `lib` is a live dlopen handle, `name` is NUL-terminated.
    let p = unsafe { libc::dlsym(lib, name.as_ptr().cast()) };
    if p.is_null() {
        Err(format!("symbol {} missing", name.trim_end_matches('\0')))
    } else {
        Ok(p)
    }
}

fn dlerror() -> String {
    // SAFETY: dlerror returns null or a valid C string.
    let e = unsafe { libc::dlerror() };
    if e.is_null() { "unknown error".into() } else { cstr(e) }
}

static REAL: OnceLock<Real> = OnceLock::new();

fn real() -> &'static Real {
    REAL.get_or_init(|| {
        let path = std::env::var("EVDI_TRACE_REAL").unwrap_or_else(|_| DEFAULT_REAL.into());
        trace!("evdi-trace: pid {}, loading real libevdi {path}", std::process::id());
        let Ok(cpath) = CString::new(path.as_str()) else {
            trace!("evdi-trace: bad path, aborting");
            std::process::abort();
        };
        let flags = libc::RTLD_NOW | libc::RTLD_LOCAL | libc::RTLD_DEEPBIND;
        // SAFETY: `cpath` is a valid C string; loading libevdi runs no unusual initializers.
        let lib = unsafe { libc::dlopen(cpath.as_ptr(), flags) };
        if lib.is_null() {
            trace!("evdi-trace: dlopen failed: {}, aborting", dlerror());
            std::process::abort();
        }
        match Real::load(lib) {
            Ok(real) => real,
            Err(e) => {
                trace!("evdi-trace: {e}, aborting");
                std::process::abort();
            }
        }
    })
}

// --- event callbacks --------------------------------------------------------------------------

/// Passed as `user_data` to the real library in place of the caller's: our handlers log, then call
/// the caller's handler with the caller's `user_data`. Lives on `evdi_handle_events`' stack, which
/// outlives every callback (they run inside that call).
struct Wrapped {
    handle: EvdiHandle,
    orig: EvdiEventContext,
}

/// # Safety
/// `user_data` is the `Wrapped` set up by `evdi_handle_events`, still on its stack.
unsafe fn wrapped<'a>(user_data: *mut c_void) -> &'a Wrapped {
    unsafe { &*(user_data as *const Wrapped) }
}

unsafe extern "C" fn on_dpms(dpms_mode: c_int, user_data: *mut c_void) {
    let w = unsafe { wrapped(user_data) };
    trace!("  event dpms({dpms_mode}) h={:p}", w.handle);
    if let Some(f) = w.orig.dpms_handler {
        unsafe { f(dpms_mode, w.orig.user_data) }
    }
}

unsafe extern "C" fn on_mode_changed(mode: EvdiMode, user_data: *mut c_void) {
    let w = unsafe { wrapped(user_data) };
    let fourcc = mode.pixel_format.to_le_bytes().map(|b| b as char);
    trace!(
        "  event mode_changed({}x{}@{} {}bpp {:?}) h={:p}",
        mode.width, mode.height, mode.refresh_rate, mode.bits_per_pixel,
        fourcc.iter().collect::<String>(), w.handle,
    );
    if let Some(f) = w.orig.mode_changed_handler {
        unsafe { f(mode, w.orig.user_data) }
    }
}

unsafe extern "C" fn on_update_ready(buffer: c_int, user_data: *mut c_void) {
    let w = unsafe { wrapped(user_data) };
    trace!("  event update_ready(buf {buffer}) h={:p}", w.handle);
    if let Some(f) = w.orig.update_ready_handler {
        unsafe { f(buffer, w.orig.user_data) }
    }
}

unsafe extern "C" fn on_crtc_state(state: c_int, user_data: *mut c_void) {
    let w = unsafe { wrapped(user_data) };
    trace!("  event crtc_state({state}) h={:p}", w.handle);
    if let Some(f) = w.orig.crtc_state_handler {
        unsafe { f(state, w.orig.user_data) }
    }
}

unsafe extern "C" fn on_cursor_set(c: EvdiCursorSet, user_data: *mut c_void) {
    let w = unsafe { wrapped(user_data) };
    trace!(
        "  event cursor_set(enabled {} {}x{} hot ({},{}) stride {} fmt {:#x} len {}) h={:p}",
        c.enabled, c.width, c.height, c.hot_x, c.hot_y, c.stride, c.pixel_format,
        c.buffer_length, w.handle,
    );
    if let Some(f) = w.orig.cursor_set_handler {
        unsafe { f(c, w.orig.user_data) }
    }
}

unsafe extern "C" fn on_cursor_move(m: EvdiCursorMove, user_data: *mut c_void) {
    let w = unsafe { wrapped(user_data) };
    trace!("  event cursor_move({},{}) h={:p}", m.x, m.y, w.handle);
    if let Some(f) = w.orig.cursor_move_handler {
        unsafe { f(m, w.orig.user_data) }
    }
}

unsafe extern "C" fn on_ddcci_data(d: EvdiDdcciData, user_data: *mut c_void) {
    let w = unsafe { wrapped(user_data) };
    trace!(
        "  event ddcci_data(addr {:#x} flags {:#x} [{}]) h={:p}",
        d.address, d.flags, hex(d.buffer, d.buffer_length as usize), w.handle,
    );
    if let Some(f) = w.orig.ddcci_data_handler {
        unsafe { f(d, w.orig.user_data) }
    }
}

// --- the exported API -------------------------------------------------------------------------
//
// Every export is pinned to its `evdi_abi::sig` alias by a `const _`, so a signature mismatch
// is a compile error.

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_check_device(device: c_int) -> EvdiDeviceStatus {
    let t0 = Instant::now();
    let r = unsafe { (real().evdi_check_device)(device) };
    trace!("evdi_check_device({device}) -> {} ({} us)", status_name(r), us(t0));
    r
}
const _: sig::evdi_check_device = evdi_check_device;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_open(device: c_int) -> EvdiHandle {
    let t0 = Instant::now();
    let r = unsafe { (real().evdi_open)(device) };
    trace!("evdi_open({device}) -> {r:p} ({} us)", us(t0));
    r
}
const _: sig::evdi_open = evdi_open;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_add_device() -> c_int {
    let t0 = Instant::now();
    let r = unsafe { (real().evdi_add_device)() };
    trace!("evdi_add_device() -> {r} ({} us)", us(t0));
    r
}
const _: sig::evdi_add_device = evdi_add_device;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_open_attached_to(sysfs_parent_device: *const c_char) -> EvdiHandle {
    let t0 = Instant::now();
    let r = unsafe { (real().evdi_open_attached_to)(sysfs_parent_device) };
    trace!("evdi_open_attached_to({}) -> {r:p} ({} us)", cstr(sysfs_parent_device), us(t0));
    r
}
const _: sig::evdi_open_attached_to = evdi_open_attached_to;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_open_attached_to_fixed(
    sysfs_parent_device: *const c_char,
    length: usize,
) -> EvdiHandle {
    let t0 = Instant::now();
    let r = unsafe { (real().evdi_open_attached_to_fixed)(sysfs_parent_device, length) };
    let path = if sysfs_parent_device.is_null() {
        "-".into()
    } else {
        // SAFETY: the caller passes `length` readable bytes.
        let b = unsafe { std::slice::from_raw_parts(sysfs_parent_device.cast::<u8>(), length) };
        format!("{:?}", String::from_utf8_lossy(b.split(|&c| c == 0).next().unwrap_or(b)))
    };
    trace!("evdi_open_attached_to_fixed({path}, {length}) -> {r:p} ({} us)", us(t0));
    r
}
const _: sig::evdi_open_attached_to_fixed = evdi_open_attached_to_fixed;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_close(handle: EvdiHandle) {
    let t0 = Instant::now();
    unsafe { (real().evdi_close)(handle) };
    trace!("evdi_close({handle:p}) ({} us)", us(t0));
}
const _: sig::evdi_close = evdi_close;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_connect(
    handle: EvdiHandle,
    edid: *const u8,
    edid_length: c_uint,
    sku_area_limit: u32,
) {
    let t0 = Instant::now();
    unsafe { (real().evdi_connect)(handle, edid, edid_length, sku_area_limit) };
    trace!(
        "evdi_connect({handle:p}, sku_area_limit {sku_area_limit}, edid[{edid_length}] {}) ({} us)",
        hex(edid, edid_length as usize), us(t0),
    );
}
const _: sig::evdi_connect = evdi_connect;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_connect2(
    handle: EvdiHandle,
    edid: *const u8,
    edid_length: c_uint,
    pixel_area_limit: u32,
    pixel_per_second_limit: u32,
) {
    let t0 = Instant::now();
    unsafe {
        (real().evdi_connect2)(handle, edid, edid_length, pixel_area_limit, pixel_per_second_limit)
    };
    trace!(
        "evdi_connect2({handle:p}, pixel_area_limit {pixel_area_limit}, pixel_per_second_limit \
         {pixel_per_second_limit}, edid[{edid_length}] {}) ({} us)",
        hex(edid, edid_length as usize), us(t0),
    );
}
const _: sig::evdi_connect2 = evdi_connect2;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_disconnect(handle: EvdiHandle) {
    let t0 = Instant::now();
    unsafe { (real().evdi_disconnect)(handle) };
    trace!("evdi_disconnect({handle:p}) ({} us)", us(t0));
}
const _: sig::evdi_disconnect = evdi_disconnect;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_enable_cursor_events(handle: EvdiHandle, enable: bool) {
    let t0 = Instant::now();
    unsafe { (real().evdi_enable_cursor_events)(handle, enable) };
    trace!("evdi_enable_cursor_events({handle:p}, {enable}) ({} us)", us(t0));
}
const _: sig::evdi_enable_cursor_events = evdi_enable_cursor_events;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_grab_pixels(
    handle: EvdiHandle,
    rects: *mut EvdiRect,
    num_rects: *mut c_int,
) {
    // The value passed in is not used by the real library; logged to learn what the caller sends.
    let n_in = if num_rects.is_null() { None } else { Some(unsafe { *num_rects }) };
    let t0 = Instant::now();
    unsafe { (real().evdi_grab_pixels)(handle, rects, num_rects) };
    let t = us(t0);
    let n_out = if num_rects.is_null() { 0 } else { unsafe { *num_rects } };
    let list = if rects.is_null() || n_out <= 0 {
        String::new()
    } else {
        let n = (n_out as usize).min(GRAB_PIXELS_MAX_RECTS);
        // SAFETY: the real library just wrote `n_out` rects there.
        let rs = unsafe { std::slice::from_raw_parts(rects, n) };
        rs.iter().map(rect).collect::<Vec<_>>().join(" ")
    };
    trace!("evdi_grab_pixels({handle:p}, num_rects in {n_in:?}) -> {n_out} [{list}] ({t} us)");
}
const _: sig::evdi_grab_pixels = evdi_grab_pixels;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_register_buffer(handle: EvdiHandle, buffer: EvdiBuffer) {
    let t0 = Instant::now();
    unsafe { (real().evdi_register_buffer)(handle, buffer) };
    trace!(
        "evdi_register_buffer({handle:p}, id {} {}x{} stride {} at {:p}, rects {:p}[{}]) ({} us)",
        buffer.id, buffer.width, buffer.height, buffer.stride, buffer.buffer, buffer.rects,
        buffer.rect_count, us(t0),
    );
}
const _: sig::evdi_register_buffer = evdi_register_buffer;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_unregister_buffer(handle: EvdiHandle, buffer_id: c_int) {
    let t0 = Instant::now();
    unsafe { (real().evdi_unregister_buffer)(handle, buffer_id) };
    trace!("evdi_unregister_buffer({handle:p}, id {buffer_id}) ({} us)", us(t0));
}
const _: sig::evdi_unregister_buffer = evdi_unregister_buffer;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_request_update(handle: EvdiHandle, buffer_id: c_int) -> bool {
    let t0 = Instant::now();
    let r = unsafe { (real().evdi_request_update)(handle, buffer_id) };
    trace!("evdi_request_update({handle:p}, id {buffer_id}) -> {r} ({} us)", us(t0));
    r
}
const _: sig::evdi_request_update = evdi_request_update;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_ddcci_response(
    handle: EvdiHandle,
    buffer: *const u8,
    buffer_length: u32,
    result: bool,
) {
    let t0 = Instant::now();
    unsafe { (real().evdi_ddcci_response)(handle, buffer, buffer_length, result) };
    trace!(
        "evdi_ddcci_response({handle:p}, [{}], {result}) ({} us)",
        hex(buffer, buffer_length as usize), us(t0),
    );
}
const _: sig::evdi_ddcci_response = evdi_ddcci_response;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_handle_events(handle: EvdiHandle, evtctx: *mut EvdiEventContext) {
    trace!("evdi_handle_events({handle:p})");
    if evtctx.is_null() {
        unsafe { (real().evdi_handle_events)(handle, evtctx) };
        return;
    }
    // SAFETY: non-null, points to the caller's context for the duration of the call.
    let orig = unsafe { *evtctx };
    let mut w = Wrapped { handle, orig };
    // Only wrap the handlers the caller set: a null handler must stay null (the event is skipped).
    let mut ctx = EvdiEventContext {
        dpms_handler: orig.dpms_handler.map(|_| on_dpms as _),
        mode_changed_handler: orig.mode_changed_handler.map(|_| on_mode_changed as _),
        update_ready_handler: orig.update_ready_handler.map(|_| on_update_ready as _),
        crtc_state_handler: orig.crtc_state_handler.map(|_| on_crtc_state as _),
        cursor_set_handler: orig.cursor_set_handler.map(|_| on_cursor_set as _),
        cursor_move_handler: orig.cursor_move_handler.map(|_| on_cursor_move as _),
        ddcci_data_handler: orig.ddcci_data_handler.map(|_| on_ddcci_data as _),
        user_data: (&raw mut w).cast(),
    };
    unsafe { (real().evdi_handle_events)(handle, &mut ctx) };
}
const _: sig::evdi_handle_events = evdi_handle_events;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_get_event_ready(handle: EvdiHandle) -> EvdiSelectable {
    let r = unsafe { (real().evdi_get_event_ready)(handle) };
    trace!("evdi_get_event_ready({handle:p}) -> fd {r}");
    r
}
const _: sig::evdi_get_event_ready = evdi_get_event_ready;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_get_lib_version(version: *mut EvdiLibVersion) {
    unsafe { (real().evdi_get_lib_version)(version) };
    if version.is_null() {
        trace!("evdi_get_lib_version(null)");
    } else {
        let v = unsafe { *version };
        trace!(
            "evdi_get_lib_version() -> {}.{}.{}",
            v.version_major, v.version_minor, v.version_patchlevel,
        );
    }
}
const _: sig::evdi_get_lib_version = evdi_get_lib_version;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn evdi_set_logging(logging: EvdiLogging) {
    unsafe { (real().evdi_set_logging)(logging) };
    trace!(
        "evdi_set_logging(function {:?}, user_data {:p})",
        logging.function.map(|f| f as *const c_void), logging.user_data,
    );
}
const _: sig::evdi_set_logging = evdi_set_logging;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Xorg_running() -> bool {
    let r = unsafe { (real().Xorg_running)() };
    trace!("Xorg_running() -> {r}");
    r
}
const _: sig::Xorg_running = Xorg_running;

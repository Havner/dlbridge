//! `kms-bench` - the baseline measurement for the stock path (DisplayLinkManager + real libevdi +
//! kernel evdi), with the compositor taken out: becomes DRM master on an evdi card the compositor
//! ignores (udev tag `mutter-device-ignore`, see `69-evdi-mutter-ignore.rules`), sets the mode,
//! flips dumb buffers with test patterns and reports the frame rate the daemon actually takes.
//!
//! Kept even once `evdi-shim` exists: it tells whether the stock evdi path, minus the compositor,
//! is fast enough, and gives a number to compare the shim against.
//!
//! What is measured: evdi holds a page flip's completion event back until the daemon has grabbed
//! that frame's pixels (`evdi_painter_set_vblank` parks the event while the frame is dirty,
//! `evdi_painter_grabpix_ioctl` releases it). So "flip, wait for the event, flip again" runs at
//! exactly the rate the daemon consumes frames, and flip -> event is the time the daemon took to
//! come and get one. With no daemon attached the event fires at once (absurd fps = no consumer).
//!
//! Two buffers per screen: the scanout switches to the new buffer when the flip is committed, so
//! the old one is free immediately and the next frame is drawn while the daemon grabs, keeping the
//! drawing out of the measured cycle. All cards run together from one `poll()` loop, so the shared
//! USB link is part of the picture.
//!
//! The modeset commit carries an (internal) completion event too, parked the same way until the
//! daemon grabs the first frame, which after a fresh mode takes it a while; a flip before that
//! fails with EBUSY. So flips are retried from the loop until one is accepted.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use drm::Device as _;
use drm::buffer::{Buffer as _, DrmFourcc};
use drm::control::dumbbuffer::DumbBuffer;
use drm::control::{
    Device as ControlDevice, Event, ModeTypeFlags, PageFlipFlags, connector, crtc, framebuffer,
};

#[derive(Parser)]
#[command(about = "Measure the frame rate DisplayLinkManager takes from evdi cards driven via KMS")]
struct Args {
    /// DRM card node to drive, repeatable (default: every evdi card)
    #[arg(long)]
    card: Vec<PathBuf>,
    /// Picture drawn into each frame
    #[arg(long, value_enum, default_value_t = Pattern::Bar)]
    pattern: Pattern,
    /// Seconds between report lines
    #[arg(long, default_value_t = 1.0)]
    interval: f64,
}

#[derive(Clone, Copy, ValueEnum)]
enum Pattern {
    /// A bar sweeping over a static gradient (small change per frame)
    Bar,
    /// Fresh pseudo-random pixels every frame (incompressible, the worst case)
    Noise,
}

/// How long to wait at exit for a flip still in flight before tearing the CRTC down.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
/// `poll()` timeout, so Ctrl-C is noticed even when no flip completes.
const POLL_MS: i32 = 100;
/// `poll()` timeout while a screen waits for the modeset commit to complete (flip retry rate).
const RETRY_MS: i32 = 5;
/// Bar pattern: horizontal speed and width, in pixels.
const BAR_STEP: usize = 8;
const BAR_WIDTH: usize = 32;

/// `println!`/`eprintln!` that ignore write errors: a closed stdout/stderr (reader gone) must not
/// panic, since with `panic = "abort"` that skips `Drop` and leaves the screens as they are.
macro_rules! out {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(io::stdout(), $($arg)*);
    }};
}
macro_rules! eout {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(io::stderr(), $($arg)*);
    }};
}

/// An open DRM card node; the `drm` crate's traits work on anything with an fd.
struct Card(File);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl drm::Device for Card {}
impl ControlDevice for Card {}

/// Frame counts and flip -> grab times since the last report (and since the start).
#[derive(Default)]
struct Stats {
    frames: u64,
    wait_sum: Duration,
    wait_max: Duration,
    total_frames: u64,
}

impl Stats {
    fn record(&mut self, wait: Duration) {
        self.frames += 1;
        self.total_frames += 1;
        self.wait_sum += wait;
        self.wait_max = self.wait_max.max(wait);
    }

    /// One report line for `elapsed`, then start a new interval.
    fn report(&mut self, elapsed: Duration) -> String {
        let fps = self.frames as f64 / elapsed.as_secs_f64();
        let line = if self.frames == 0 {
            format!("{fps:6.1} fps")
        } else {
            let avg = self.wait_sum.as_secs_f64() * 1e3 / self.frames as f64;
            let max = self.wait_max.as_secs_f64() * 1e3;
            format!("{fps:6.1} fps, flip->grab avg {avg:5.1} ms, max {max:5.1} ms")
        };
        *self = Stats { total_frames: self.total_frames, ..Stats::default() };
        line
    }
}

/// One evdi card with its single connector, driven by page flips between two dumb buffers.
struct Screen {
    name: String,
    card: Card,
    crtc: crtc::Handle,
    bufs: Vec<(DumbBuffer, framebuffer::Handle)>,
    /// Index into `bufs` of the buffer last committed (scanned out, or being flipped to).
    committed: usize,
    /// When the in-flight flip was submitted; `None` while no flip is pending.
    flipped_at: Option<Instant>,
    /// Frames drawn so far; animates the patterns.
    drawn: u64,
    pattern: Pattern,
    /// xorshift64 state for the noise pattern.
    rng: u64,
    stats: Stats,
}

impl Screen {
    /// Open `path`, check it is evdi and that we are DRM master, set the preferred mode on the
    /// connected connector and show the first frame.
    fn open(path: &PathBuf, pattern: Pattern) -> Result<Screen, String> {
        let err = |what: &str, e: io::Error| format!("{}: {what}: {e}", path.display());
        let file = OpenOptions::new().read(true).write(true).open(path)
            .map_err(|e| err("open", e))?;
        let card = Card(file);

        let driver = card.get_driver().map_err(|e| err("get driver", e))?;
        if driver.name() != "evdi" {
            return Err(format!("{}: driver {:?}, not evdi", path.display(), driver.name()));
        }
        // The first opener of a card with no master becomes master implicitly; this only checks.
        card.acquire_master_lock().map_err(|e| {
            err("not DRM master (does the compositor still hold it, rule not applied?)", e)
        })?;

        let res = card.resource_handles().map_err(|e| err("get resources", e))?;
        let conn = res.connectors().iter()
            .filter_map(|&c| card.get_connector(c, true).ok())
            .find(|c| c.state() == connector::State::Connected)
            .ok_or_else(|| format!("{}: no connected connector", path.display()))?;
        let mode = conn.modes().iter()
            .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
            .or_else(|| conn.modes().first())
            .copied()
            .ok_or_else(|| format!("{}: connector has no modes", path.display()))?;
        let crtc = conn.current_encoder()
            .and_then(|e| card.get_encoder(e).ok())
            .and_then(|e| e.crtc())
            .or_else(|| {
                conn.encoders().iter()
                    .filter_map(|&e| card.get_encoder(e).ok())
                    .find_map(|e| res.filter_crtcs(e.possible_crtcs()).first().copied())
            })
            .ok_or_else(|| format!("{}: no usable CRTC", path.display()))?;

        let (w, h) = mode.size();
        let name = format!(
            "{} {}-{} {w}x{h}@{}",
            path.file_name().unwrap_or_default().to_string_lossy(),
            conn.interface().as_str(),
            conn.interface_id(),
            mode.vrefresh(),
        );

        let mut screen = Screen {
            name,
            card,
            crtc,
            bufs: Vec::with_capacity(2),
            committed: 0,
            flipped_at: None,
            drawn: 0,
            pattern,
            rng: 0x9e37_79b9_7f4a_7c15,
            stats: Stats::default(),
        };
        for _ in 0..2 {
            let db = screen.card
                .create_dumb_buffer((w.into(), h.into()), DrmFourcc::Xrgb8888, 32)
                .map_err(|e| err("create dumb buffer", e))?;
            let fb = screen.card.add_framebuffer(&db, 24, 32);
            match fb {
                Ok(fb) => screen.bufs.push((db, fb)),
                Err(e) => {
                    let _ = screen.card.destroy_dumb_buffer(db);
                    return Err(err("add framebuffer", e));
                }
            }
        }

        screen.draw(0).map_err(|e| err("draw", e))?;
        screen.card
            .set_crtc(crtc, Some(screen.bufs[0].1), (0, 0), &[conn.handle()], Some(mode))
            .map_err(|e| err("set CRTC", e))?;
        screen.draw(1).map_err(|e| err("draw", e))?;
        Ok(screen)
    }

    /// Flip to the back buffer (drawn already), then draw the following frame into the buffer
    /// the flip just released. False (nothing changed) if the previous commit is still pending.
    fn flip(&mut self, now: Instant) -> io::Result<bool> {
        let next = 1 - self.committed;
        match self.card.page_flip(self.crtc, self.bufs[next].1, PageFlipFlags::EVENT, None) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => return Ok(false),
            Err(e) => return Err(e),
        }
        self.committed = next;
        self.flipped_at = Some(now);
        self.draw(1 - next)?;
        Ok(true)
    }

    /// Read this card's pending DRM events; a completed flip of ours updates the stats.
    fn complete(&mut self, now: Instant) -> io::Result<()> {
        for event in self.card.receive_events()? {
            if let Event::PageFlip(e) = event
                && e.crtc == self.crtc
                && let Some(at) = self.flipped_at.take()
            {
                self.stats.record(now - at);
            }
        }
        Ok(())
    }

    /// Draw frame number `self.drawn` into `bufs[idx]`.
    fn draw(&mut self, idx: usize) -> io::Result<()> {
        let frame = self.drawn as usize;
        self.drawn += 1;
        let (db, _) = &mut self.bufs[idx];
        let (w, h) = db.size();
        let (w, h, pitch) = (w as usize, h as usize, db.pitch() as usize);
        let mut map = self.card.map_dumb_buffer(db)?;
        let rows = map.as_mut().chunks_exact_mut(pitch).take(h);
        match self.pattern {
            Pattern::Bar => {
                let bar = (frame * BAR_STEP) % w;
                for (y, row) in rows.enumerate() {
                    for (x, px) in row[..w * 4].chunks_exact_mut(4).enumerate() {
                        let on_bar = x.wrapping_sub(bar) % w < BAR_WIDTH;
                        let rgb = if on_bar {
                            0x00ff_ffff
                        } else {
                            ((x * 255 / w) << 16 | (y * 255 / h) << 8 | 0x40) as u32
                        };
                        px.copy_from_slice(&rgb.to_le_bytes());
                    }
                }
            }
            Pattern::Noise => {
                for row in rows {
                    for px in row[..w * 4].chunks_exact_mut(4) {
                        self.rng ^= self.rng << 13;
                        self.rng ^= self.rng >> 7;
                        self.rng ^= self.rng << 17;
                        px.copy_from_slice(&(self.rng as u32).to_le_bytes());
                    }
                }
            }
        }
        Ok(())
    }
}

impl Drop for Screen {
    /// Disable the CRTC (the daemon sees the monitor go off and shows its idle picture), then free
    /// the framebuffers and dumb buffers.
    fn drop(&mut self) {
        if let Err(e) = self.card.set_crtc(self.crtc, None, (0, 0), &[], None) {
            eout!("{}: disable CRTC: {e}", self.name);
        }
        for (db, fb) in self.bufs.drain(..) {
            let _ = self.card.destroy_framebuffer(fb);
            let _ = self.card.destroy_dumb_buffer(db);
        }
    }
}

/// Every DRM card node whose kernel driver is evdi, sorted.
fn evdi_cards() -> io::Result<Vec<PathBuf>> {
    let mut cards = Vec::new();
    for entry in fs::read_dir("/sys/class/drm")? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(num) = name.strip_prefix("card") else { continue };
        if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let driver = fs::read_link(entry.path().join("device/driver")).ok();
        if driver.as_ref().and_then(|d| d.file_name()).is_some_and(|d| d == "evdi") {
            cards.push(PathBuf::from("/dev/dri").join(&name));
        }
    }
    cards.sort();
    Ok(cards)
}

/// Wait up to `timeout_ms` for any of `screens` to have DRM events; returns which do.
fn poll(screens: &[Screen], timeout_ms: i32) -> io::Result<Vec<bool>> {
    let mut fds: Vec<libc::pollfd> = screens.iter()
        .map(|s| libc::pollfd { fd: s.card.as_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 })
        .collect();
    // SAFETY: `fds` is a valid, exclusively borrowed array of `fds.len()` pollfd structs.
    let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    if n < 0 {
        let e = io::Error::last_os_error();
        // SIGINT lands here as EINTR: treat it as a timeout so the loop sees the stop flag.
        return if e.kind() == io::ErrorKind::Interrupted { Ok(vec![false; fds.len()]) } else { Err(e) };
    }
    Ok(fds.iter().map(|f| f.revents & libc::POLLIN != 0).collect())
}

fn run(args: Args, stop: &AtomicBool) -> Result<(), String> {
    let paths = if args.card.is_empty() {
        evdi_cards().map_err(|e| format!("scan /sys/class/drm: {e}"))?
    } else {
        args.card
    };
    if paths.is_empty() {
        return Err("no evdi cards found (is DisplayLinkManager running?)".into());
    }
    let interval = Duration::from_secs_f64(args.interval.max(0.1));

    let mut screens = Vec::new();
    for path in &paths {
        let screen = Screen::open(path, args.pattern)?;
        out!("{}: driving", screen.name);
        screens.push(screen);
    }

    let start = Instant::now();
    let mut last_report = start;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        let mut retry = false;
        for s in screens.iter_mut().filter(|s| s.flipped_at.is_none()) {
            retry |= !s.flip(now).map_err(|e| format!("{}: page flip: {e}", s.name))?;
        }
        let timeout = if retry { RETRY_MS } else { POLL_MS };
        let ready = poll(&screens, timeout).map_err(|e| format!("poll: {e}"))?;
        let now = Instant::now();
        for (s, _) in screens.iter_mut().zip(ready).filter(|(_, r)| *r) {
            s.complete(now).map_err(|e| format!("{}: read events: {e}", s.name))?;
        }
        if now - last_report >= interval {
            for s in &mut screens {
                out!("{}: {}", s.name, s.stats.report(now - last_report));
            }
            last_report = now;
        }
    }

    // Let flips in flight finish, so the CRTC is torn down with nothing pending on it.
    let deadline = Instant::now() + DRAIN_TIMEOUT;
    while screens.iter().any(|s| s.flipped_at.is_some()) && Instant::now() < deadline {
        let ready = poll(&screens, POLL_MS).map_err(|e| format!("poll: {e}"))?;
        let now = Instant::now();
        for (s, _) in screens.iter_mut().zip(ready).filter(|(_, r)| *r) {
            s.complete(now).map_err(|e| format!("{}: read events: {e}", s.name))?;
        }
    }

    let elapsed = start.elapsed().as_secs_f64();
    for s in &screens {
        let frames = s.stats.total_frames;
        out!("{}: total {frames} frames in {elapsed:.1} s = {:.1} fps",
            s.name, frames as f64 / elapsed);
    }
    Ok(())
}

fn main() -> ExitCode {
    let args = Args::parse();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    if let Err(e) = ctrlc::set_handler(move || flag.store(true, Ordering::Relaxed)) {
        eout!("kms-bench: install Ctrl-C handler: {e}");
        return ExitCode::FAILURE;
    }
    match run(args, &stop) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eout!("kms-bench: {e}");
            ExitCode::FAILURE
        }
    }
}

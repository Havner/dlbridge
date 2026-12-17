//! `pattern` - drive every screen the shim exposes with a test pattern, through the whole stack
//! (daemon + `evdi-shim` + this client), and report the frame rate each screen takes.
//!
//! A frame is drawn whenever the shim releases a buffer, so the rate printed is the rate the
//! daemon consumes frames. The white square marks the top-left corner of the native (unrotated)
//! picture. `--pattern orient` instead tells screens and edges apart where part of the panel is
//! hidden (a bezel): a solid colour per screen and a differently coloured band on each native
//! edge (legend printed at start). Ctrl-C disconnects (its handler wakes the poll through a
//! [`Waker`](dlbridge::Waker)); the shim turns the screens off.
//!
//! Run it with `--release`: the patterns are painted pixel by pixel, which in a debug build is
//! slower than the screens (~11 fps instead of 60), and the drawing then sets the frame rate.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use dlbridge::{Client, Event, FrameMut, Waker};

#[derive(Parser)]
#[command(about = "Show a test pattern on every dlbridge screen and report the frame rate")]
struct Args {
    /// Shim socket (default: $DLBRIDGE_SOCKET or the standard path)
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Picture drawn into each frame
    #[arg(long, value_enum, default_value_t = Pattern::Bar)]
    pattern: Pattern,
}

#[derive(Clone, Copy, ValueEnum)]
enum Pattern {
    /// A bar sweeping over a static gradient (small change per frame)
    Bar,
    /// Fresh pseudo-random pixels every frame (incompressible, the worst case)
    Noise,
    /// Static: a colour per screen, a coloured band on each native edge
    Orient,
}

const BAR_STEP: usize = 8;
const BAR_WIDTH: usize = 32;
const MARKER: usize = 64;
/// Orient pattern: edge band width, band colours (native top, bottom, left, right), and the fill
/// per screen (by id).
const BAND: usize = 48;
const BANDS: [(u32, &str); 4] =
    [(0x00ff_ffff, "white"), (0x0000_ff00, "green"), (0x00ff_00ff, "magenta"), (0x00ff_ff00, "yellow")];
const FILLS: [(u32, &str); 4] =
    [(0x0080_0000, "dark red"), (0x0000_0080, "dark blue"), (0x0000_6060, "teal"), (0x0060_6060, "grey")];

fn fill(id: u32) -> (u32, &'static str) {
    FILLS[(id as usize).wrapping_sub(1) % FILLS.len()]
}

/// Per-screen animation state.
struct Anim {
    frame: u64,
    rng: u64,
    shown: u64,
}

fn paint(f: &mut FrameMut, id: u32, anim: &mut Anim, pattern: Pattern) {
    let (w, h, stride) = (f.width as usize, f.height as usize, f.stride as usize);
    let bar = (anim.frame as usize * BAR_STEP) % w;
    for (y, row) in f.pixels.chunks_exact_mut(stride).take(h).enumerate() {
        for (x, px) in row[..w * 4].chunks_exact_mut(4).enumerate() {
            let marker = x < MARKER && y < MARKER;
            let rgb = match pattern {
                Pattern::Orient if y < BAND => BANDS[0].0,
                Pattern::Orient if y >= h - BAND => BANDS[1].0,
                Pattern::Orient if x < BAND => BANDS[2].0,
                Pattern::Orient if x >= w - BAND => BANDS[3].0,
                Pattern::Orient => fill(id).0,
                _ if marker => 0x00ff_ffff,
                Pattern::Bar if x.wrapping_sub(bar) % w < BAR_WIDTH => 0x00ff_ffff,
                Pattern::Bar => ((x * 255 / w) << 16 | (y * 255 / h) << 8 | 0x40) as u32,
                Pattern::Noise => {
                    anim.rng ^= anim.rng << 13;
                    anim.rng ^= anim.rng >> 7;
                    anim.rng ^= anim.rng << 17;
                    anim.rng as u32
                }
            };
            px.copy_from_slice(&rgb.to_le_bytes());
        }
    }
    anim.frame += 1;
}

fn run(args: Args, stop: &AtomicBool, waker: &Waker) -> dlbridge::Result<()> {
    let mut client = match &args.socket {
        Some(path) => Client::connect_to(path)?,
        None => Client::connect()?,
    };
    println!("connected; Ctrl-C to stop");
    if let Pattern::Orient = args.pattern {
        let [t, b, l, r] = BANDS.map(|(_, name)| name);
        println!("native edges: top {t}, bottom {b}, left {l}, right {r}");
    }
    let mut anims: BTreeMap<u32, Anim> = BTreeMap::new();
    let mut last_report = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        for event in client.poll(Some(Duration::from_millis(100)), Some(waker))? {
            match event {
                Event::Added(id) => {
                    if let Some(s) = client.screen(id) {
                        println!("screen {id}: serial {} port {} {}x{}, orient fill {}",
                            s.serial(), s.port(), s.width(), s.height(), fill(id).1);
                    }
                    anims.insert(id, Anim { frame: 0, rng: 0x9e37_79b9_7f4a_7c15 ^ id as u64, shown: 0 });
                }
                Event::Removed(id) => {
                    println!("screen {id}: removed");
                    anims.remove(&id);
                    continue;
                }
                Event::Released(id) => {
                    if let Some(a) = anims.get_mut(&id) {
                        a.shown += 1;
                    }
                }
            }
            let id = match event { Event::Added(id) | Event::Released(id) | Event::Removed(id) => id };
            if let Some(anim) = anims.get_mut(&id) {
                client.draw(id, |f| paint(f, id, anim, args.pattern))?;
            }
        }
        let now = Instant::now();
        let elapsed = now - last_report;
        if elapsed >= Duration::from_secs(1) {
            for (id, a) in &mut anims {
                println!("screen {id}: {:5.1} fps", a.shown as f64 / elapsed.as_secs_f64());
                a.shown = 0;
            }
            last_report = now;
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let args = Args::parse();
    let waker = match Waker::new() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("pattern: {e}");
            return ExitCode::FAILURE;
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    let (flag, wake) = (stop.clone(), waker.clone());
    let handler = move || {
        flag.store(true, Ordering::Relaxed);
        wake.wake();
    };
    if let Err(e) = ctrlc::set_handler(handler) {
        eprintln!("pattern: install Ctrl-C handler: {e}");
        return ExitCode::FAILURE;
    }
    match run(args, &stop, &waker) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("pattern: {e}");
            ExitCode::FAILURE
        }
    }
}

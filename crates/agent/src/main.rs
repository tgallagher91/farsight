// The modules are stubs until the parts are built; remove this when main uses them.
#![allow(dead_code, unused_imports)]

mod config;
#[cfg(not(windows))]
mod fake;
mod net;
mod platform;
mod session;
mod vp9;
#[cfg(windows)]
mod win;

use std::time::{Duration, Instant};

const USAGE: &str = "usage: farsight [--version | --help]";

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--version" | "-V") => println!("farsight {}", env!("CARGO_PKG_VERSION")),
        Some("--help" | "-h") | None => println!("{USAGE}"),
        // Hidden: encoder benchmark on a synthetic pattern. Touches no screen.
        Some("selftest-encode") => {
            if let Err(e) = selftest_encode() {
                eprintln!("selftest-encode: {e}");
                std::process::exit(1);
            }
        }
        Some(other) => {
            eprintln!("unknown argument: {other}\n{USAGE}");
            std::process::exit(2);
        }
    }
}

fn selftest_encode() -> Result<(), String> {
    let (w, h, frames, kbps) = (2560, 1440, 120, 8000);
    let mut enc = vp9::Encoder::new(w as u32, h as u32, kbps)?;
    let (mut wall, mut cpu, mut bytes, mut keys) = (Duration::ZERO, Duration::ZERO, 0, 0);
    for n in 0..frames {
        let [y, u, v] = vp9::test_frame(w, h, n);
        let (t, c) = (Instant::now(), cpu_time());
        let packets = enc.encode(&y, &u, &v, n as i64 * 16, false)?;
        wall += t.elapsed();
        cpu += cpu_time() - c;
        bytes += packets.iter().map(|p| p.data.len()).sum::<usize>();
        keys += packets.iter().filter(|p| p.key).count();
    }
    println!(
        "{w}x{h}, {frames} frames, {kbps} kbps target: {:.1} fps, CPU {:.2} s ({:.1} cores busy), \
         encode wall {:.2} s, {} KiB out, {keys} keyframes",
        frames as f64 / wall.as_secs_f64(),
        cpu.as_secs_f64(),
        cpu.as_secs_f64() / wall.as_secs_f64(),
        wall.as_secs_f64(),
        bytes / 1024,
    );
    Ok(())
}

/// User plus kernel CPU time of the whole process, encoder threads included.
#[cfg(windows)]
fn cpu_time() -> Duration {
    use windows::Win32::{Foundation::FILETIME, System::Threading::*};
    let mut t = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut t;
    // SAFETY: the pseudo handle needs no closing and the out pointers are valid.
    unsafe { GetProcessTimes(GetCurrentProcess(), created, exited, kernel, user) }
        .expect("GetProcessTimes");
    let ticks = |f: &FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    Duration::from_nanos((ticks(kernel) + ticks(user)) * 100)
}

/// User plus kernel CPU time of the whole process, encoder threads included.
#[cfg(unix)]
fn cpu_time() -> Duration {
    // SAFETY: getrusage fills the zeroed struct.
    let ru = unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut ru);
        ru
    };
    let tv = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

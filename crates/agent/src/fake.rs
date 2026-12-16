//! A platform for tests on Linux: a test pattern, and input that is only recorded.
//!
//! Screen: monitor 0 is 1280x720 at (0, 0), primary; monitor 1 is 1001x601 at (1280, 0).
//! Each shows grey (128, 128, 128) with 64x64 squares in the corners: red top left, green
//! top right, blue bottom left, white bottom right. Centred on the bottom edge, four more
//! 64x64 squares in mid tones, from the left: (64, 64, 64), (192, 192, 192), (192, 64, 64)
//! and (64, 192, 192). The corners clip, so only these show a wrong colour range. A black
//! bar 32 pixels wide moves 8 pixels a frame through the middle half of the rows, about
//! 30 frames a second. Creating a `Screen` writes `fake screen: capture started` to stderr.
//! Across the top 16 rows from x = 96, 24 squares of 16x16 hold the capture time: Unix
//! time in milliseconds modulo 2^24, least significant bit first, white for 1 and black
//! for 0, so a test can measure the delay from capture to the decoded picture. The next
//! 24 squares hold the same bits inverted, so a misread can be told.
//! The pointer moves along the middle row and has one shape: an 8x8 white square with a
//! black border, hot spot at the top left.
//!
//! Environment:
//! - `FARSIGHT_FAKE_LOG`: input events are appended to this file as JSON lines, in the
//!   form of `ViewerToAgent` messages, mouse positions clamped to the monitor.
//!   Releasing what is held writes one key or button up line each.
//! - `FARSIGHT_FAKE_NOISE`: `WIDTHxHEIGHT`, a rectangle in the middle of the screen that
//!   shows new random colour in every frame, which no encoder can compress, for load tests.
//! - `FARSIGHT_FAKE_ANSWER`: `control`, `view` or `decline`, the answer to a consent
//!   question. Anything else declines.
//! - `FARSIGHT_FAKE_FILES`: where received files go, through the same code as on
//!   Windows; a new temporary directory if unset.
//!
//! The UI prints assist codes to stdout, sends any clipboard text it is given straight
//! back as a clipboard change and notes it on stderr without the text, and checks
//! received files against their hash.

use crate::platform::{Answer, CodeState, Frame, FromUi, Shape, ToUi, UiLink, Update};
use farsight_proto::msg::{Monitor, Notice, ViewerToAgent, to_json};
use std::collections::BTreeSet;
use std::io::Write;
use std::time::{Duration, Instant};

const SIZES: [(u32, u32, i32); 2] = [(1280, 720, 0), (1001, 601, 1280)];
const FRAME: Duration = Duration::from_micros(33_334);
const SQUARE: u32 = 64;
const BAR: u32 = 32;
const MID_TONES: [[u8; 3]; 4] = [[64, 64, 64], [192, 192, 192], [192, 64, 64], [64, 192, 192]];

fn monitors() -> Vec<Monitor> {
    SIZES
        .iter()
        .enumerate()
        .map(|(i, &(width, height, x))| Monitor {
            id: i as u32,
            name: format!("Fake {}", i + 1),
            width,
            height,
            x,
            y: 0,
            primary: i == 0,
        })
        .collect()
}

/// The colour of pixel (`x`, `y`) of monitor `id` in frame `n`, as RGB.
pub fn pixel(id: u32, n: u64, x: u32, y: u32) -> [u8; 3] {
    let (w, h, _) = SIZES[id as usize];
    let (left, top) = (x < SQUARE, y < SQUARE);
    let (right, bottom) = (x >= w - SQUARE, y >= h - SQUARE);
    match (left, right, top, bottom) {
        (true, _, true, _) => [255, 0, 0],
        (_, true, true, _) => [0, 255, 0],
        (true, _, _, true) => [0, 0, 255],
        (_, true, _, true) => [255, 255, 255],
        (_, _, _, true) if (w / 2 - 2 * SQUARE..w / 2 + 2 * SQUARE).contains(&x) => {
            MID_TONES[((x + 2 * SQUARE - w / 2) / SQUARE) as usize]
        }
        _ if (h / 4..h * 3 / 4).contains(&y) && (x + w - bar_x(w, n)) % w < BAR => [0, 0, 0],
        _ => [128, 128, 128],
    }
}

fn bar_x(w: u32, n: u64) -> u32 {
    (n * 8 % u64::from(w)) as u32
}

pub struct Screen {
    active: u32,
    n: u64,
    bgra: Vec<u8>,
    drawn: Option<(u32, u64)>,
    next_at: Instant,
    report_monitors: bool,
    shape_sent: bool,
    noise: Option<(u32, u32)>,
}

impl Screen {
    pub fn new() -> Self {
        // Tests check that assist mode captures nothing before the person agrees.
        eprintln!("fake screen: capture started");
        Screen {
            active: 0,
            n: 0,
            bgra: Vec::new(),
            drawn: None,
            next_at: Instant::now(),
            report_monitors: true,
            shape_sent: false,
            noise: std::env::var("FARSIGHT_FAKE_NOISE").ok().and_then(|v| {
                let (w, h) = v.split_once('x')?;
                Some((w.parse().ok()?, h.parse().ok()?))
            }),
        }
    }

    pub fn select(&mut self, id: u32) {
        if (id as usize) < SIZES.len() && id != self.active {
            self.active = id;
            self.report_monitors = true;
        }
    }

    pub fn next(&mut self, timeout: Duration, on_frame: &mut dyn FnMut(&Frame<'_>)) -> Update {
        let now = Instant::now();
        if now < self.next_at {
            std::thread::sleep(timeout.min(self.next_at - now));
            if Instant::now() < self.next_at {
                return Update::default();
            }
        }
        self.next_at = Instant::now() + FRAME;
        let (w, h, _) = SIZES[self.active as usize];
        self.draw();
        on_frame(&Frame {
            width: w,
            height: h,
            stride: w as usize * 4,
            bgra: &self.bgra,
        });
        let update = Update {
            pointer: Some(((self.n * 4 % u64::from(w)) as i32, (h / 2) as i32, true)),
            shape: (!self.shape_sent).then(shape),
            monitors: self.report_monitors.then(|| (monitors(), self.active)),
            notice: None,
        };
        self.shape_sent = true;
        self.report_monitors = false;
        self.n += 1;
        update
    }

    /// Draws the whole pattern for a new monitor, otherwise only the bar's columns.
    fn draw(&mut self) {
        let (id, n) = (self.active, self.n);
        let (w, h, _) = SIZES[id as usize];
        let cols: Vec<u32> = match self.drawn {
            Some((d, old)) if d == id => {
                let (a, b) = (bar_x(w, old), bar_x(w, n));
                (0..BAR).flat_map(|i| [(a + i) % w, (b + i) % w]).collect()
            }
            _ => {
                self.bgra = vec![0; (w * h * 4) as usize];
                (0..w).collect()
            }
        };
        for y in 0..h {
            for &x in &cols {
                let [r, g, b] = pixel(id, n, x, y);
                let i = ((y * w + x) * 4) as usize;
                self.bgra[i..i + 4].copy_from_slice(&[b, g, r, 255]);
            }
        }
        self.drawn = Some((id, n));
        if let Some((nw, nh)) = self.noise {
            let (nw, nh) = (nw.min(w) & !1, nh.min(h));
            let (x0, y0) = ((w - nw) / 2, (h - nh) / 2);
            let mut r = n << 1 | 1;
            for y in y0..y0 + nh {
                let i = ((y * w + x0) * 4) as usize;
                for px in self.bgra[i..i + nw as usize * 4].as_chunks_mut::<8>().0 {
                    r ^= r << 13;
                    r ^= r >> 7;
                    r ^= r << 17;
                    *px = (r | 0xff00_0000_ff00_0000).to_le_bytes();
                }
            }
        }
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u32);
        for bit in 0..48 {
            let v = if (ms >> (bit % 24) & 1 == 1) == (bit < 24) {
                255
            } else {
                0
            };
            for y in 0..16 {
                let i = ((y * w + 96 + bit * 16) * 4) as usize;
                self.bgra[i..i + 64].copy_from_slice(&[v; 64]);
            }
        }
    }
}

fn shape() -> Shape {
    let rgba = (0..64)
        .flat_map(|i| {
            let (x, y) = (i % 8, i / 8);
            let edge = x == 0 || y == 0 || x == 7 || y == 7;
            if edge { [0, 0, 0, 255] } else { [255; 4] }
        })
        .collect();
    Shape {
        hot_x: 0,
        hot_y: 0,
        width: 8,
        height: 8,
        rgba,
    }
}

pub struct Input {
    log: Option<std::fs::File>,
    keys: BTreeSet<String>,
    buttons: BTreeSet<u8>,
}

impl Input {
    pub fn new() -> Self {
        let log = std::env::var_os("FARSIGHT_FAKE_LOG").and_then(|p| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .ok()
        });
        Input {
            log,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
        }
    }

    fn log(&mut self, m: &ViewerToAgent) {
        if let Some(f) = &mut self.log {
            let _ = writeln!(f, "{}", to_json(m));
        }
    }

    pub fn handle(&mut self, msg: &ViewerToAgent, monitors: &[Monitor]) -> Option<Notice> {
        match msg {
            ViewerToAgent::Mouse { monitor, x, y } => {
                let m = monitors.iter().find(|m| m.id == *monitor)?;
                let clamp = |v: i32, len: u32| v.clamp(0, len.saturating_sub(1) as i32);
                let clamped = ViewerToAgent::Mouse {
                    monitor: *monitor,
                    x: clamp(*x, m.width),
                    y: clamp(*y, m.height),
                };
                self.log(&clamped);
            }
            ViewerToAgent::Button { button, down } => {
                if *down {
                    self.buttons.insert(*button);
                } else {
                    self.buttons.remove(button);
                }
                self.log(msg);
            }
            ViewerToAgent::Key { code, down } => {
                if *down {
                    self.keys.insert(code.clone());
                } else {
                    self.keys.remove(code);
                }
                self.log(msg);
            }
            ViewerToAgent::Wheel { .. } | ViewerToAgent::Text { .. } => self.log(msg),
            ViewerToAgent::ReleaseAll {} => self.release_all(),
            _ => {}
        }
        None
    }

    pub fn release_all(&mut self) {
        for code in std::mem::take(&mut self.keys) {
            self.log(&ViewerToAgent::Key { code, down: false });
        }
        for button in std::mem::take(&mut self.buttons) {
            self.log(&ViewerToAgent::Button {
                button,
                down: false,
            });
        }
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// The UI on its own thread, scripted by the environment.
pub fn start_ui() -> Option<UiLink> {
    let (tx, mut to_ui) = tokio::sync::mpsc::channel(crate::platform::UI_QUEUE);
    let (from_ui, rx) = tokio::sync::mpsc::channel(crate::platform::UI_QUEUE);
    let dir = match std::env::var_os("FARSIGHT_FAKE_FILES") {
        Some(d) => d.into(),
        None => {
            let unique = farsight_proto::keys::new_token();
            std::env::temp_dir().join(format!("farsight-fake-{unique}"))
        }
    };
    std::thread::spawn(move || {
        let mut files = crate::files::Files::new(Some(dir));
        while let Some(m) = to_ui.blocking_recv() {
            for reply in ui_step(m, &mut files) {
                if from_ui.blocking_send(reply).is_err() {
                    return;
                }
            }
        }
    });
    Some(UiLink { tx, rx })
}

fn ui_step(m: ToUi, files: &mut crate::files::Files) -> Vec<FromUi> {
    match m {
        ToUi::Code(CodeState::Ready(code)) => {
            println!("{code}");
            let _ = std::io::stdout().flush();
        }
        ToUi::Code(other) => eprintln!("fake ui: code {}", code_text(&other)),
        ToUi::Ask { operator, server } => {
            let answer = match std::env::var("FARSIGHT_FAKE_ANSWER").as_deref() {
                Ok("control") => Answer::Control,
                Ok("view") => Answer::ViewOnly,
                _ => Answer::Decline,
            };
            // The operator name is hostile text, as on Windows.
            let operator = crate::files::one_line(&operator, 64);
            eprintln!("fake ui: {operator} from {server} asks to connect");
            // A person takes time, so a test can see that nothing happens before the answer.
            std::thread::sleep(Duration::from_millis(300));
            eprintln!("fake ui: answered");
            return vec![FromUi::Answer(answer)];
        }
        ToUi::SessionStarted { operator, control } => {
            eprintln!(
                "fake ui: session with {}, control {control}",
                crate::files::one_line(&operator, 64)
            );
        }
        ToUi::Clipboard(text) => {
            eprintln!("fake ui: clipboard received");
            return vec![FromUi::Clipboard(text)];
        }
        other => {
            if other == ToUi::SessionEnded {
                eprintln!("fake ui: session ended");
            }
            return files.handle(other);
        }
    }
    vec![]
}

fn code_text(c: &CodeState) -> String {
    match c {
        CodeState::Connecting => "connecting".into(),
        CodeState::Ready(code) => code.clone(),
        CodeState::TooManyAttempts => "too many wrong attempts".into(),
        CodeState::Failed(why) => format!("failed: {why}"),
    }
}

pub fn send_cad() -> bool {
    false
}

pub fn log_event(text: &str) {
    eprintln!("{text}");
}

/// Enrols with `token` and writes a configuration file with every feature allowed.
pub fn enroll(
    server: &str,
    token: &str,
    access_key: &str,
    path: &std::path::Path,
) -> Result<(), String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let server = crate::net::parse_origin(server)?;
    let access_key =
        farsight_proto::keys::normalize_access_key(access_key).ok_or("bad access key")?;
    let identity = farsight_proto::keys::new_signing_key();
    let machine =
        crate::runtime().block_on(crate::net::enroll(&server, token, &identity, "fake"))?;
    let config = crate::config::Config {
        server,
        machine,
        name: "fake".into(),
        identity: STANDARD.encode(identity.to_bytes()),
        access_key,
        scope: farsight_proto::msg::Scope {
            control: true,
            clipboard: true,
            files: true,
        },
    };
    let json = serde_json::to_vec_pretty(&config).expect("Config serialises");
    std::fs::write(path, json).map_err(|e| format!("{}: {e}", path.display()))
}

/// Runs an unattended agent from a configuration file, for ever.
pub fn run_unattended(config: &std::path::Path) -> Result<(), String> {
    let config = crate::config::Config::load(config)?;
    crate::runtime().block_on(crate::net::run_unattended(config, std::future::pending()));
    Ok(())
}

/// Runs an assist agent that prints each code to stdout and answers as
/// `FARSIGHT_FAKE_ANSWER` says.
pub fn run_assist(server: &str) -> Result<(), String> {
    let server = crate::net::parse_origin(server)?;
    let ui = start_ui().ok_or("no ui")?;
    crate::runtime().block_on(crate::net::run_assist(server, ui));
    Ok(())
}

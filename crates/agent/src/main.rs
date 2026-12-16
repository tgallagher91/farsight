// GUI subsystem, so a double-click opens no console. The command-line roles attach to the
// console of the shell that started them; see `win::attach_console`.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod config;
#[cfg(not(windows))]
mod fake;
mod files;
mod net;
mod platform;
mod session;
mod vp9;
#[cfg(windows)]
mod win;

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

const USAGE: &str = "\
usage:
  farsight                  Assist mode: shows a code to read out to the operator.
  farsight install --server URL --token TOKEN [--access-key KEY] [--name NAME]
                   [--view-only] [--no-clipboard] [--no-files] [--no-cad]
                            Installs the unattended agent as a service. Needs an
                            administrator. Prints the access key once; store it.
                            On an installed machine it updates the program and keeps
                            the identity, the access key and the limits. --access-key
                            replaces the key, --token enrols again, and --view-only,
                            --no-clipboard and --no-files turn those features off.
                            --no-cad leaves the Ctrl+Alt+Del policy alone.
  farsight uninstall        Removes everything install added. Needs an administrator.
  farsight --version | --help

Exit code 0 means success. From cmd or PowerShell, use `start /wait` or
`Start-Process -Wait` to wait for the result; batch files wait by themselves.";

/// What the command line asks for.
#[derive(Debug, PartialEq)]
enum Cmd {
    Help,
    Version,
    Assist,
    Install(InstallArgs),
    Uninstall,
    Service,
    Host,
    Ui,
    SelftestEncode,
    SelftestCapture,
    FakeEnroll([String; 4]),
    FakeConfig(String),
    FakeAssist(String),
}

#[derive(Debug, Default, PartialEq)]
pub struct InstallArgs {
    pub server: Option<String>,
    pub token: Option<String>,
    /// Normalised.
    pub access_key: Option<String>,
    pub name: Option<String>,
    pub view_only: bool,
    pub no_clipboard: bool,
    pub no_files: bool,
    pub no_cad: bool,
}

/// An argument that is not valid Unicode is an error, not a panic.
fn parse_os(args: impl Iterator<Item = std::ffi::OsString>) -> Result<Cmd, String> {
    let args = args.map(|a| {
        a.into_string()
            .map_err(|a| format!("not valid Unicode: {}", a.to_string_lossy()))
    });
    parse(&args.collect::<Result<Vec<_>, _>>()?)
}

fn parse(args: &[String]) -> Result<Cmd, String> {
    let rest = args.get(1..).unwrap_or_default();
    let only = |cmd: Cmd| match rest {
        [] => Ok(cmd),
        [extra, ..] => Err(format!("unexpected argument: {extra}")),
    };
    let Some(first) = args.first() else {
        return Ok(Cmd::Assist);
    };
    match first.as_str() {
        "--help" | "-h" | "/?" => only(Cmd::Help),
        "--version" | "-V" => only(Cmd::Version),
        "install" => parse_install(rest).map(Cmd::Install),
        "uninstall" => only(Cmd::Uninstall),
        "service" => only(Cmd::Service),
        "host" => only(Cmd::Host),
        "ui" => only(Cmd::Ui),
        // Hidden: encoder benchmark on a synthetic pattern. Touches no screen.
        "selftest-encode" => only(Cmd::SelftestEncode),
        // Hidden: captures for a few seconds and reports rates. Stores no pixels.
        "selftest-capture" => only(Cmd::SelftestCapture),
        // Linux tests: an agent with a test pattern instead of a screen.
        "fake-agent" => match rest {
            [flag, file] if flag == "--config" => Ok(Cmd::FakeConfig(file.clone())),
            [flag, origin] if flag == "--assist" => Ok(Cmd::FakeAssist(origin.clone())),
            [flag, a, b, c, d] if flag == "--enroll" => {
                Ok(Cmd::FakeEnroll([a, b, c, d].map(String::clone)))
            }
            _ => Err(
                "usage: farsight fake-agent --config FILE | --assist ORIGIN | \
                      --enroll ORIGIN TOKEN ACCESS_KEY FILE"
                    .into(),
            ),
        },
        other => Err(format!("unknown argument: {other}")),
    }
}

fn parse_install(args: &[String]) -> Result<InstallArgs, String> {
    let mut a = InstallArgs::default();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = |slot: &mut Option<String>| match (slot.is_some(), it.next()) {
            (true, _) => Err(format!("{flag} given twice")),
            (_, Some(v)) if !v.is_empty() && !v.starts_with("--") => {
                *slot = Some(v.clone());
                Ok(())
            }
            _ => Err(format!("{flag} needs a value")),
        };
        match flag.as_str() {
            "--server" => value(&mut a.server)?,
            "--token" => value(&mut a.token)?,
            "--access-key" => value(&mut a.access_key)?,
            "--name" => value(&mut a.name)?,
            "--view-only" => a.view_only = true,
            "--no-clipboard" => a.no_clipboard = true,
            "--no-files" => a.no_files = true,
            "--no-cad" => a.no_cad = true,
            other => return Err(format!("unknown install option: {other}")),
        }
    }
    if let Some(k) = &a.access_key {
        a.access_key = Some(farsight_proto::keys::normalize_access_key(k).ok_or(format!(
            "--access-key needs at least {} letters and digits",
            farsight_proto::keys::MIN_ACCESS_KEY
        ))?);
    }
    if a.token
        .as_deref()
        .is_some_and(|t| !farsight_proto::keys::is_token(t))
    {
        return Err("--token must be the 32-character token the server showed".into());
    }
    if a.name
        .as_ref()
        .is_some_and(|n| n.len() > farsight_proto::MAX_FIELD)
    {
        return Err("--name is too long".into());
    }
    Ok(a)
}

/// Quotes one argument for a Windows command line, as `CommandLineToArgvW` and the C
/// runtime split it. Always quotes, so a path is never searched piece by piece.
pub fn quote_arg(arg: &str) -> String {
    let mut out = String::from('"');
    let mut slashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            slashes += 1;
        } else {
            if c == '"' {
                // Backslashes before a quote are doubled, and the quote is escaped.
                out.extend(std::iter::repeat_n('\\', slashes + 1));
            }
            slashes = 0;
        }
        out.push(c);
    }
    // Backslashes before the closing quote are doubled too.
    out.extend(std::iter::repeat_n('\\', slashes));
    out.push('"');
    out
}

/// Largest frame on the pipe between `host` and `ui`. JSON escapes a control character
/// as `\u00XX`, so clipboard text can grow six times; that plus the message envelope.
pub const MAX_FRAME: usize = 6 * farsight_proto::MAX_CLIPBOARD + 1024;

/// Writes one frame: a u32 little-endian length, then that many bytes.
pub fn write_frame(w: &mut impl Write, data: &[u8]) -> io::Result<()> {
    if data.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame too large",
        ));
    }
    w.write_all(&(data.len() as u32).to_le_bytes())?;
    w.write_all(data)?;
    w.flush()
}

/// Reads one frame. `None` at a clean end of stream; an error for a truncated or
/// oversized frame, before allocating for it.
pub fn read_frame(r: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0; 4];
    match r.read(&mut len[..1])? {
        0 => return Ok(None),
        _ => r.read_exact(&mut len[1..])?,
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

/// A single-threaded runtime: every role here runs one connection at a time.
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

fn main() {
    #[cfg(windows)]
    win::harden_dll_search();
    let cmd = match parse_os(std::env::args_os().skip(1)) {
        Ok(cmd) => cmd,
        Err(e) => {
            // Without a console the message would vanish, as it did from cmd and PowerShell.
            #[cfg(windows)]
            win::attach_console();
            die(2, &format!("{e}\n\n{USAGE}"))
        }
    };
    #[cfg(windows)]
    if !matches!(cmd, Cmd::Assist | Cmd::Service | Cmd::Host | Cmd::Ui) {
        win::attach_console();
    }
    let result = match cmd {
        Cmd::Help => {
            say(USAGE);
            Ok(())
        }
        Cmd::Version => {
            say(&format!("farsight {}", env!("CARGO_PKG_VERSION")));
            Ok(())
        }
        Cmd::SelftestEncode => selftest_encode(),
        Cmd::Assist
        | Cmd::Install(_)
        | Cmd::Uninstall
        | Cmd::Service
        | Cmd::Host
        | Cmd::Ui
        | Cmd::SelftestCapture
        | Cmd::FakeEnroll(_)
        | Cmd::FakeConfig(_)
        | Cmd::FakeAssist(_) => platform_main(cmd),
    };
    if let Err(e) = result {
        die(1, &e);
    }
}

/// Prints to the console the command was started from, or shows a message box when there
/// is none, for example when Settings runs `uninstall`.
fn say(text: &str) {
    #[cfg(windows)]
    if win::no_console() {
        return win::message_box(text, false);
    }
    println!("{text}");
}

fn die(code: i32, text: &str) -> ! {
    #[cfg(windows)]
    if win::no_console() {
        win::message_box(text, true);
        std::process::exit(code);
    }
    eprintln!("{text}");
    std::process::exit(code)
}

#[cfg(windows)]
fn platform_main(cmd: Cmd) -> Result<(), String> {
    match cmd {
        Cmd::Assist => assist(),
        Cmd::Install(a) => win::install::install(&a),
        Cmd::Uninstall => win::install::uninstall(),
        Cmd::Service => win::service::run().inspect_err(|e| win::log_event(e)),
        Cmd::Host => {
            let config = win::install::load_config().inspect_err(|e| win::log_event(e))?;
            runtime().block_on(net::run_unattended(config, win::service::stop_requested()));
            Ok(())
        }
        Cmd::Ui => {
            win::spawn::ui_main();
            Ok(())
        }
        Cmd::SelftestCapture => {
            say(&win::screen::selftest(3));
            Ok(())
        }
        _ => Err("this command is for the Linux tests".into()),
    }
}

/// Assist mode: the UI on this thread, the network on another.
#[cfg(windows)]
fn assist() -> Result<(), String> {
    use platform::{CodeState, FromUi, ToUi, UI_QUEUE, UiLink};
    use tokio::sync::mpsc::channel;

    let remembered = win::remembered_server();
    let server = match &remembered {
        Some(s) => s.clone(),
        None => {
            let mut last = None;
            loop {
                let Some(typed) = win::ui::ask_server(last.as_deref()) else {
                    return Ok(());
                };
                match net::parse_origin(&typed) {
                    Ok(origin) => break origin,
                    Err(_) => last = Some(typed),
                }
            }
        }
    };
    let (ui_tx, ui_rx) = channel::<ToUi>(UI_QUEUE);
    let (from_tx, from_rx) = channel::<FromUi>(UI_QUEUE);
    let (net_tx, mut net_rx) = channel::<ToUi>(UI_QUEUE);
    let shown = server.clone();
    std::thread::spawn(move || {
        // Remembers the server once it hands out a code, and forgets a remembered one
        // that fails, so the next start asks again.
        let forward = async {
            while let Some(m) = net_rx.recv().await {
                match &m {
                    ToUi::Code(CodeState::Ready(_)) if remembered.is_none() => {
                        win::remember_server(Some(&server))
                    }
                    ToUi::Code(CodeState::Failed(_)) if remembered.is_some() => {
                        win::remember_server(None)
                    }
                    _ => {}
                }
                if ui_tx.send(m).await.is_err() {
                    break;
                }
            }
        };
        let link = UiLink {
            tx: net_tx,
            rx: from_rx,
        };
        runtime().block_on(async { tokio::join!(net::run_assist(server.clone(), link), forward) });
    });
    win::ui::run(Some(&shown), ui_rx, from_tx);
    Ok(())
}

#[cfg(not(windows))]
fn platform_main(cmd: Cmd) -> Result<(), String> {
    match cmd {
        Cmd::FakeEnroll([server, token, key, file]) => {
            fake::enroll(&server, &token, &key, file.as_ref())
        }
        Cmd::FakeConfig(file) => fake::run_unattended(file.as_ref()),
        Cmd::FakeAssist(origin) => fake::run_assist(&origin),
        Cmd::Assist => {
            say(USAGE);
            Ok(())
        }
        _ => Err("this command needs Windows".into()),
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
    say(&format!(
        "{w}x{h}, {frames} frames, {kbps} kbps target: {:.1} fps, CPU {:.2} s ({:.1} cores busy), \
         encode wall {:.2} s, {} KiB out, {keys} keyframes",
        frames as f64 / wall.as_secs_f64(),
        cpu.as_secs_f64(),
        cpu.as_secs_f64() / wall.as_secs_f64(),
        wall.as_secs_f64(),
        bytes / 1024,
    ));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn parses_roles() {
        assert_eq!(parse(&[]), Ok(Cmd::Assist));
        assert_eq!(parse(&args("--help")), Ok(Cmd::Help));
        assert_eq!(parse(&args("--version")), Ok(Cmd::Version));
        assert_eq!(parse(&args("service")), Ok(Cmd::Service));
        assert_eq!(parse(&args("ui")), Ok(Cmd::Ui));
        assert_eq!(parse(&args("selftest-capture")), Ok(Cmd::SelftestCapture));
        assert_eq!(
            parse(&args("fake-agent --assist http://127.0.0.1:8080")),
            Ok(Cmd::FakeAssist("http://127.0.0.1:8080".into()))
        );
        assert!(parse(&args("host extra")).is_err());
        assert!(parse(&args("ui --assist")).is_err());
        assert!(parse(&args("bogus")).is_err());
        assert!(parse(&args("fake-agent --config")).is_err());
    }

    #[test]
    fn an_argument_that_is_not_unicode_is_an_error() {
        #[cfg(unix)]
        let bad: std::ffi::OsString = std::os::unix::ffi::OsStringExt::from_vec(vec![0xff]);
        #[cfg(windows)]
        let bad: std::ffi::OsString = std::os::windows::ffi::OsStringExt::from_wide(&[0xd800]);
        let r = parse_os(["install".into(), bad].into_iter());
        assert!(r.is_err_and(|e| e.starts_with("not valid Unicode")));
        assert_eq!(parse_os(["--help".into()].into_iter()), Ok(Cmd::Help));
    }

    #[test]
    fn parses_install() {
        let token = "0123456789abcdef0123456789abcdef";
        let Ok(Cmd::Install(a)) = parse(&args(&format!(
            "install --server remote.example.com --token {token} --access-key abcd-efgh-jkmn-pqrs-tvwx --view-only --no-cad"
        ))) else {
            panic!()
        };
        assert_eq!(a.server.as_deref(), Some("remote.example.com"));
        assert_eq!(a.access_key.as_deref(), Some("ABCDEFGHJKMNPQRSTVWX"));
        assert!(a.view_only && a.no_cad && !a.no_files && !a.no_clipboard);
        assert_eq!(
            parse(&args("install")),
            Ok(Cmd::Install(InstallArgs::default()))
        );
        for bad in [
            "install --server",
            "install --server --token x",
            "install --server a --server b",
            "install --token ABC",
            "install --access-key short",
            "install --force",
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn quotes_like_commandlinetoargvw() {
        assert_eq!(
            quote_arg(r"C:\Program Files\Farsight\farsight.exe"),
            r#""C:\Program Files\Farsight\farsight.exe""#
        );
        assert_eq!(quote_arg(""), r#""""#);
        assert_eq!(quote_arg(r"C:\dir\"), r#""C:\dir\\""#);
        assert_eq!(quote_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_arg(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(quote_arg(r"a\\b"), r#""a\\b""#);
    }

    #[cfg(windows)]
    #[test]
    fn quoting_round_trips_through_commandlinetoargvw() {
        use windows::Win32::UI::Shell::CommandLineToArgvW;
        let args = [
            r"C:\Program Files\x.exe",
            "",
            r"a\",
            r#"a"b"#,
            r#"\\"x\"#,
            "tab\there",
        ];
        let line: Vec<String> = args.iter().map(|a| quote_arg(a)).collect();
        let line = windows::core::HSTRING::from(line.join(" "));
        let mut n = 0;
        // SAFETY: valid string and out pointer; the array is leaked, which a test can afford.
        let argv = unsafe { CommandLineToArgvW(&line, &mut n) };
        let parsed: Vec<String> = (0..n as usize)
            // SAFETY: `argv` holds `n` valid strings.
            .map(|i| unsafe { (*argv.add(i)).to_string().unwrap() })
            .collect();
        assert_eq!(parsed, args);
    }

    #[test]
    fn frames_round_trip_and_reject_bad_input() {
        let mut pipe = Vec::new();
        write_frame(&mut pipe, b"{}").unwrap();
        write_frame(&mut pipe, b"").unwrap();
        let mut r = &pipe[..];
        assert_eq!(read_frame(&mut r).unwrap().as_deref(), Some(&b"{}"[..]));
        assert_eq!(read_frame(&mut r).unwrap().as_deref(), Some(&b""[..]));
        assert_eq!(read_frame(&mut r).unwrap(), None);

        let truncated = [5, 0, 0, 0, b'a'];
        assert!(read_frame(&mut &truncated[..]).is_err());
        assert!(read_frame(&mut &[1, 0][..]).is_err());
        let huge = ((MAX_FRAME + 1) as u32).to_le_bytes();
        assert!(read_frame(&mut &huge[..]).is_err());
    }

    #[test]
    fn largest_clipboard_fits_a_frame() {
        use platform::{FromUi, ToUi};
        let worst = "\u{1}".repeat(farsight_proto::MAX_CLIPBOARD);
        let to = serde_json::to_vec(&ToUi::Clipboard(worst.clone())).unwrap();
        let from = serde_json::to_vec(&FromUi::Clipboard(worst)).unwrap();
        assert!(to.len() > 6 * farsight_proto::MAX_CLIPBOARD);
        assert!(to.len() <= MAX_FRAME && from.len() <= MAX_FRAME);
    }
}

//! Mouse and keyboard with SendInput.

use super::desktop::{InputDesktop, per_monitor_dpi};
use farsight_proto::msg::{Monitor, Notice, ViewerToAgent};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TokenIntegrityLevel,
};
use windows::Win32::System::SystemServices::SECURITY_MANDATORY_SYSTEM_RID;
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_SWAPBUTTON, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, XBUTTON1, XBUTTON2,
};

/// A key as SendInput takes it. `scan` carries the 0xE0 prefix in its high byte. A non-zero
/// `vk` means inject by virtual key, for the keys whose scan codes do not inject reliably.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Key {
    vk: u16,
    scan: u16,
}

/// `KeyboardEvent.code` to Windows set-1 scan code. Values agree with Chromium's
/// dom_code_data.inc. Pause, NumLock and PrintScreen are in `key()`.
const KEYS: &[(&str, u16)] = &[
    ("Escape", 0x01),
    ("Digit1", 0x02),
    ("Digit2", 0x03),
    ("Digit3", 0x04),
    ("Digit4", 0x05),
    ("Digit5", 0x06),
    ("Digit6", 0x07),
    ("Digit7", 0x08),
    ("Digit8", 0x09),
    ("Digit9", 0x0A),
    ("Digit0", 0x0B),
    ("Minus", 0x0C),
    ("Equal", 0x0D),
    ("Backspace", 0x0E),
    ("Tab", 0x0F),
    ("KeyQ", 0x10),
    ("KeyW", 0x11),
    ("KeyE", 0x12),
    ("KeyR", 0x13),
    ("KeyT", 0x14),
    ("KeyY", 0x15),
    ("KeyU", 0x16),
    ("KeyI", 0x17),
    ("KeyO", 0x18),
    ("KeyP", 0x19),
    ("BracketLeft", 0x1A),
    ("BracketRight", 0x1B),
    ("Enter", 0x1C),
    ("ControlLeft", 0x1D),
    ("KeyA", 0x1E),
    ("KeyS", 0x1F),
    ("KeyD", 0x20),
    ("KeyF", 0x21),
    ("KeyG", 0x22),
    ("KeyH", 0x23),
    ("KeyJ", 0x24),
    ("KeyK", 0x25),
    ("KeyL", 0x26),
    ("Semicolon", 0x27),
    ("Quote", 0x28),
    ("Backquote", 0x29),
    ("ShiftLeft", 0x2A),
    ("Backslash", 0x2B),
    ("KeyZ", 0x2C),
    ("KeyX", 0x2D),
    ("KeyC", 0x2E),
    ("KeyV", 0x2F),
    ("KeyB", 0x30),
    ("KeyN", 0x31),
    ("KeyM", 0x32),
    ("Comma", 0x33),
    ("Period", 0x34),
    ("Slash", 0x35),
    ("ShiftRight", 0x36),
    ("NumpadMultiply", 0x37),
    ("AltLeft", 0x38),
    ("Space", 0x39),
    ("CapsLock", 0x3A),
    ("F1", 0x3B),
    ("F2", 0x3C),
    ("F3", 0x3D),
    ("F4", 0x3E),
    ("F5", 0x3F),
    ("F6", 0x40),
    ("F7", 0x41),
    ("F8", 0x42),
    ("F9", 0x43),
    ("F10", 0x44),
    ("ScrollLock", 0x46),
    ("Numpad7", 0x47),
    ("Numpad8", 0x48),
    ("Numpad9", 0x49),
    ("NumpadSubtract", 0x4A),
    ("Numpad4", 0x4B),
    ("Numpad5", 0x4C),
    ("Numpad6", 0x4D),
    ("NumpadAdd", 0x4E),
    ("Numpad1", 0x4F),
    ("Numpad2", 0x50),
    ("Numpad3", 0x51),
    ("Numpad0", 0x52),
    ("NumpadDecimal", 0x53),
    ("IntlBackslash", 0x56),
    ("F11", 0x57),
    ("F12", 0x58),
    ("NumpadEqual", 0x59),
    ("F13", 0x64),
    ("F14", 0x65),
    ("F15", 0x66),
    ("F16", 0x67),
    ("F17", 0x68),
    ("F18", 0x69),
    ("F19", 0x6A),
    ("F20", 0x6B),
    ("F21", 0x6C),
    ("F22", 0x6D),
    ("F23", 0x6E),
    ("KanaMode", 0x70),
    ("Lang2", 0x71),
    ("Lang1", 0x72),
    ("IntlRo", 0x73),
    ("F24", 0x76),
    ("Lang4", 0x77),
    ("Lang3", 0x78),
    ("Convert", 0x79),
    ("NonConvert", 0x7B),
    ("IntlYen", 0x7D),
    ("NumpadComma", 0x7E),
    ("MediaTrackPrevious", 0xE010),
    ("MediaTrackNext", 0xE019),
    ("NumpadEnter", 0xE01C),
    ("ControlRight", 0xE01D),
    ("AudioVolumeMute", 0xE020),
    ("LaunchApp2", 0xE021),
    ("MediaPlayPause", 0xE022),
    ("MediaStop", 0xE024),
    ("AudioVolumeDown", 0xE02E),
    ("AudioVolumeUp", 0xE030),
    ("BrowserHome", 0xE032),
    ("NumpadDivide", 0xE035),
    ("AltRight", 0xE038),
    ("Home", 0xE047),
    ("ArrowUp", 0xE048),
    ("PageUp", 0xE049),
    ("ArrowLeft", 0xE04B),
    ("ArrowRight", 0xE04D),
    ("End", 0xE04F),
    ("ArrowDown", 0xE050),
    ("PageDown", 0xE051),
    ("Insert", 0xE052),
    ("Delete", 0xE053),
    ("MetaLeft", 0xE05B),
    ("MetaRight", 0xE05C),
    ("ContextMenu", 0xE05D),
    ("BrowserSearch", 0xE065),
    ("BrowserFavorites", 0xE066),
    ("BrowserRefresh", 0xE067),
    ("BrowserStop", 0xE068),
    ("BrowserForward", 0xE069),
    ("BrowserBack", 0xE06A),
    ("LaunchApp1", 0xE06B),
    ("LaunchMail", 0xE06C),
    ("MediaSelect", 0xE06D),
];

fn key(code: &str) -> Option<Key> {
    // Their make codes (Pause E1 1D 45, NumLock 45, PrintScreen E0 2A E0 37) differ from the
    // legacy values in the table above, so they go by virtual key, flagged as Windows itself
    // reports them.
    let (vk, scan) = match code {
        "Pause" => (VK_PAUSE, 0x45),
        "NumLock" => (VK_NUMLOCK, 0xE045),
        "PrintScreen" => (VK_SNAPSHOT, 0xE037),
        _ => {
            let &(_, scan) = KEYS.iter().find(|(c, _)| *c == code)?;
            return Some(Key { vk: 0, scan });
        }
    };
    Some(Key { vk: vk.0, scan })
}

const ENTER: Key = Key { vk: 0, scan: 0x1C };
const TAB: Key = Key { vk: 0, scan: 0x0F };

pub struct Input {
    desk: InputDesktop,
    /// Keys this agent holds down.
    keys: Vec<Key>,
    /// For each viewer button 0 to 4, the physical button this agent holds down for it.
    buttons: [Option<u8>; 5],
    /// An InputBlocked notice was sent and nothing has got through since.
    blocked: bool,
    own_integrity: u32,
    /// The last foreground window looked at, and whether it is above our integrity.
    foreground: (HWND, bool),
}

impl Input {
    pub fn new() -> Self {
        per_monitor_dpi();
        // SAFETY: the pseudo handle needs no closing. If our level is unknown, the
        // foreground check is skipped rather than reporting every click as blocked.
        let own_integrity = unsafe { integrity(GetCurrentProcess()) }
            .unwrap_or(SECURITY_MANDATORY_SYSTEM_RID as u32);
        Self {
            desk: InputDesktop::new(),
            keys: Vec::new(),
            buttons: [None; 5],
            blocked: false,
            own_integrity,
            foreground: (HWND::default(), false),
        }
    }

    pub fn handle(&mut self, msg: &ViewerToAgent, monitors: &[Monitor]) -> Option<Notice> {
        use ViewerToAgent as V;
        match msg {
            V::Mouse { .. }
            | V::Button { .. }
            | V::Wheel { .. }
            | V::Key { .. }
            | V::Text { .. } => {}
            V::ReleaseAll {} => {
                self.release_all();
                return None;
            }
            _ => return None,
        }
        // Before the state below changes, so a key-up that cannot be delivered stays tracked.
        if self.desk.follow().is_err() {
            return self.report(true);
        }
        let batch = match msg {
            V::Mouse { monitor, x, y } => {
                let m = monitors.iter().find(|m| m.id == *monitor)?;
                let (nx, ny) = absolute(m, *x, *y, virtual_screen());
                vec![mouse(
                    nx,
                    ny,
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                )]
            }
            V::Button { button, down } => {
                let slot = self.buttons.get_mut(usize::from(*button))?;
                let phys = match (down, *slot) {
                    // Release the button that was pressed, even if the swap setting changed.
                    (false, Some(p)) => p,
                    // SAFETY: plain call.
                    _ => physical(*button, unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0),
                };
                *slot = down.then_some(phys);
                vec![button_event(phys, *down)]
            }
            V::Wheel { dx, dy } => {
                let mut v = Vec::new();
                // Windows: positive WHEEL scrolls up and positive HWHEEL scrolls right.
                if *dy != 0 {
                    v.push(mouse(0, 0, dy.saturating_neg() as u32, MOUSEEVENTF_WHEEL));
                }
                if *dx != 0 {
                    v.push(mouse(0, 0, *dx as u32, MOUSEEVENTF_HWHEEL));
                }
                v
            }
            V::Key { code, down } => {
                let k = key(code)?;
                // A repeated keydown is passed on: Windows does not auto-repeat injected
                // keys, so the viewer's repeats are the only way a held key repeats.
                if *down && !self.keys.contains(&k) {
                    self.keys.push(k);
                } else if !down {
                    self.keys.retain(|h| *h != k);
                }
                vec![key_event(k, !down)]
            }
            V::Text { text } => text_events(text),
            _ => return None,
        };
        if batch.is_empty() {
            return None;
        }
        // SAFETY: the slice is valid and the size matches INPUT.
        let sent = unsafe { SendInput(&batch, size_of::<INPUT>() as i32) };
        let blocked = sent as usize != batch.len() || self.foreground_is_higher();
        self.report(blocked)
    }

    /// Lets go of everything this agent holds. If the input desktop cannot be opened, as
    /// the secure desktop cannot in assist mode, it stays tracked for a later try.
    pub fn release_all(&mut self) {
        if self.desk.follow().is_ok() {
            self.send_releases();
        }
    }

    fn send_releases(&mut self) {
        let mut batch: Vec<INPUT> = self.keys.drain(..).map(|k| key_event(k, true)).collect();
        batch.extend(
            self.buttons
                .iter_mut()
                .filter_map(Option::take)
                .map(|p| button_event(p, false)),
        );
        if !batch.is_empty() {
            // SAFETY: as in `handle`.
            unsafe { SendInput(&batch, size_of::<INPUT>() as i32) };
        }
    }

    /// One notice per episode: a new one only after input got through again.
    fn report(&mut self, blocked: bool) -> Option<Notice> {
        let first = blocked && !self.blocked;
        self.blocked = blocked;
        first.then_some(Notice::InputBlocked)
    }

    /// UIPI silently drops input to a window of higher integrity. Cached per window, so this
    /// costs one GetForegroundWindow per batch while the foreground stays the same.
    fn foreground_is_higher(&mut self) -> bool {
        if self.own_integrity >= SECURITY_MANDATORY_SYSTEM_RID as u32 {
            return false;
        }
        // SAFETY: plain calls; the process handle is closed.
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.is_invalid() {
                return false;
            }
            if hwnd == self.foreground.0 {
                return self.foreground.1;
            }
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let level = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
                .ok()
                .and_then(|p| {
                    let level = integrity(p);
                    CloseHandle(p).ok();
                    level
                });
            // A token we may not query is almost always an elevated process.
            let higher = level.is_none_or(|l| l > self.own_integrity);
            self.foreground = (hwnd, higher);
            higher
        }
    }
}

impl Drop for Input {
    /// Keeps trying for `RELEASE_TRIES`, for a UAC prompt to close.
    fn drop(&mut self) {
        let end = Instant::now() + RELEASE_TRIES;
        self.release_all();
        while (!self.keys.is_empty() || self.buttons.iter().any(Option::is_some))
            && Instant::now() < end
        {
            std::thread::sleep(Duration::from_millis(100));
            self.release_all();
        }
        // Last, on whatever desktop this thread is on, in case that still reaches it.
        self.send_releases();
    }
}

const RELEASE_TRIES: Duration = Duration::from_secs(5);

/// The mandatory integrity level RID of a process, such as 0x2000 for medium.
unsafe fn integrity(process: HANDLE) -> Option<u32> {
    // SAFETY: the token is closed, and the buffer is aligned and large enough for the label.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
        let mut buf = [0u64; 16];
        let mut len = 0;
        let ok = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buf.as_mut_ptr().cast()),
            size_of_val(&buf) as u32,
            &mut len,
        );
        CloseHandle(token).ok();
        ok.ok()?;
        let sid = (*buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let last = u32::from(*GetSidSubAuthorityCount(sid)).checked_sub(1)?;
        Some(*GetSidSubAuthority(sid, last))
    }
}

/// Left, right, middle, X1, X2.
fn physical(button: u8, swapped: bool) -> u8 {
    match (button, swapped) {
        (0, false) | (2, true) => 0,
        (2, false) | (0, true) => 1,
        (1, _) => 2,
        (b, _) => b,
    }
}

fn button_event(phys: u8, down: bool) -> INPUT {
    let (flags, data) = match (phys, down) {
        (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (0, false) => (MOUSEEVENTF_LEFTUP, 0),
        (1, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (1, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (3, d) => (
            if d {
                MOUSEEVENTF_XDOWN
            } else {
                MOUSEEVENTF_XUP
            },
            XBUTTON1,
        ),
        (_, d) => (
            if d {
                MOUSEEVENTF_XDOWN
            } else {
                MOUSEEVENTF_XUP
            },
            XBUTTON2,
        ),
    };
    mouse(0, 0, u32::from(data), flags)
}

fn mouse(dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn key_event(k: Key, up: bool) -> INPUT {
    let mut flags = if k.vk == 0 {
        KEYEVENTF_SCANCODE
    } else {
        KEYBD_EVENT_FLAGS(0)
    };
    if k.scan >> 8 == 0xE0 {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    keyboard(k.vk, k.scan & 0xFF, flags)
}

fn keyboard(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

/// Newline and tab go as keys, other control characters are dropped, and the rest go as
/// Unicode, one press per UTF-16 unit.
fn text_events(text: &str) -> Vec<INPUT> {
    let mut v = Vec::new();
    for c in text.replace("\r\n", "\n").chars() {
        let k = match c {
            '\n' | '\r' => ENTER,
            '\t' => TAB,
            c if c.is_control() => continue,
            c => {
                for &unit in c.encode_utf16(&mut [0; 2]).iter() {
                    v.push(keyboard(0, unit, KEYEVENTF_UNICODE));
                    v.push(keyboard(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                }
                continue;
            }
        };
        v.extend([key_event(k, false), key_event(k, true)]);
    }
    v
}

/// The virtual desktop as left, top, width, height, in this thread's (physical) pixels.
fn virtual_screen() -> [i32; 4] {
    // SAFETY: plain calls.
    unsafe {
        [
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        ]
    }
}

/// A pixel of monitor `m`, clamped to it, as MOUSEEVENTF_VIRTUALDESK coordinates. Each
/// value aims at the centre of its pixel, so rounding either way lands on the right one.
fn absolute(m: &Monitor, x: i32, y: i32, [vx, vy, vw, vh]: [i32; 4]) -> (i32, i32) {
    let axis = |p: i32, len: u32, origin: i32, v0: i32, vlen: i32| {
        let p = i64::from(p).clamp(0, i64::from(len.max(1)) - 1) + i64::from(origin);
        let n = ((p - i64::from(v0)) * 2 + 1) * 32768 / i64::from(vlen.max(1));
        n.clamp(0, 65535) as i32
    };
    (
        axis(x, m.width, m.x, vx, vw),
        axis(y, m.height, m.y, vy, vh),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_table_is_complete_and_unique() {
        let letters = ('A'..='Z').map(|c| format!("Key{c}"));
        let digits = (0..10).map(|d| format!("Digit{d}"));
        let fkeys = (1..=24).map(|n| format!("F{n}"));
        let numpad = (0..10).map(|d| format!("Numpad{d}"));
        let rest = [
            "Escape",
            "Minus",
            "Equal",
            "Backspace",
            "Tab",
            "BracketLeft",
            "BracketRight",
            "Enter",
            "Semicolon",
            "Quote",
            "Backquote",
            "Backslash",
            "Comma",
            "Period",
            "Slash",
            "Space",
            "CapsLock",
            "ScrollLock",
            "Pause",
            "PrintScreen",
            "Insert",
            "Delete",
            "Home",
            "End",
            "PageUp",
            "PageDown",
            "ArrowUp",
            "ArrowDown",
            "ArrowLeft",
            "ArrowRight",
            "NumLock",
            "NumpadDivide",
            "NumpadMultiply",
            "NumpadSubtract",
            "NumpadAdd",
            "NumpadEnter",
            "NumpadDecimal",
            "NumpadEqual",
            "NumpadComma",
            "ShiftLeft",
            "ShiftRight",
            "ControlLeft",
            "ControlRight",
            "AltLeft",
            "AltRight",
            "MetaLeft",
            "MetaRight",
            "ContextMenu",
            "IntlBackslash",
            "IntlRo",
            "IntlYen",
            "KanaMode",
            "Convert",
            "NonConvert",
            "Lang1",
            "Lang2",
            "Lang3",
            "Lang4",
            "AudioVolumeMute",
            "AudioVolumeDown",
            "AudioVolumeUp",
            "MediaPlayPause",
            "MediaStop",
            "MediaTrackNext",
            "MediaTrackPrevious",
            "MediaSelect",
            "LaunchMail",
            "LaunchApp1",
            "LaunchApp2",
            "BrowserBack",
            "BrowserForward",
            "BrowserRefresh",
            "BrowserStop",
            "BrowserSearch",
            "BrowserFavorites",
            "BrowserHome",
        ]
        .map(String::from);
        let all: Vec<String> = letters
            .chain(digits)
            .chain(fkeys)
            .chain(numpad)
            .chain(rest)
            .collect();
        let mut found: Vec<Key> = all
            .iter()
            .map(|c| key(c).unwrap_or_else(|| panic!("{c} missing")))
            .collect();
        assert_eq!(all.len(), KEYS.len() + 3, "table has keys the list lacks");
        found.sort_by_key(|k| (k.vk, k.scan));
        found.dedup();
        assert_eq!(found.len(), all.len(), "two codes share a key");
        assert_eq!(key("KeyA"), Some(Key { vk: 0, scan: 0x1E }));
        assert_eq!(
            key("NumLock"),
            Some(Key {
                vk: VK_NUMLOCK.0,
                scan: 0xE045
            })
        );
        assert_eq!(key("Fn"), None);
    }

    #[test]
    fn mouse_maps_to_the_virtual_desktop() {
        let mon = |id, x, y, width, height| Monitor {
            id,
            name: String::new(),
            width,
            height,
            x,
            y,
            primary: x == 0 && y == 0,
        };
        // A 1920x1080 primary, a 2560x1440 to its left and 360 px higher.
        let left = mon(2, -2560, -360, 2560, 1440);
        let primary = mon(1, 0, 0, 1920, 1080);
        let virt = [-2560, -360, 4480, 1440];
        let px = |(nx, ny): (i32, i32)| (nx * 4480 / 65536 - 2560, ny * 1440 / 65536 - 360);
        for (m, x, y, want) in [
            (&left, 0, 0, (-2560, -360)),
            (&left, 2559, 1439, (-1, 1079)),
            (&left, 5000, -7, (-1, -360)),
            (&primary, 0, 0, (0, 0)),
            (&primary, 1919, 1079, (1919, 1079)),
            (&primary, 1234, 567, (1234, 567)),
            (&primary, -50, 99999, (0, 1079)),
        ] {
            let n = absolute(m, x, y, virt);
            assert!((0..=65535).contains(&n.0) && (0..=65535).contains(&n.1));
            assert_eq!(px(n), want, "monitor {} at {x},{y}", m.id);
        }
    }

    #[test]
    fn buttons_follow_the_swap_setting() {
        assert_eq!([0, 1, 2, 3, 4].map(|b| physical(b, false)), [0, 2, 1, 3, 4]);
        assert_eq!([0, 1, 2, 3, 4].map(|b| physical(b, true)), [1, 2, 0, 3, 4]);
    }

    #[test]
    fn text_sends_newline_and_tab_as_keys() {
        let v = text_events("a\r\n\t\u{1F600}\u{7}");
        // a: 2, enter: 2, tab: 2, emoji: 2 units x 2, bell: dropped.
        assert_eq!(v.len(), 10);
        // SAFETY: text_events makes keyboard inputs only.
        let ki = |i: usize| unsafe { v[i].Anonymous.ki };
        assert_eq!(
            (ki(0).wScan, ki(0).dwFlags),
            (u16::from(b'a'), KEYEVENTF_UNICODE)
        );
        assert_eq!((ki(2).wScan, ki(2).dwFlags), (0x1C, KEYEVENTF_SCANCODE));
        assert_eq!(ki(4).wScan, 0x0F);
        assert_eq!(ki(6).wScan, 0xD83D);
        assert_eq!(ki(8).wScan, 0xDE00);
    }
}

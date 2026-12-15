//! Clipboard text, CF_UNICODETEXT only, through the UI thread's message-only window.
//! It reports changes only between `start` and `stop`, never echoes what it wrote, and
//! skips text that its source marked as excluded from clipboard monitors.

use crate::platform::FromUi;
use farsight_proto::MAX_CLIPBOARD;
use std::cell::Cell;
use std::time::Duration;
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::core::w;

thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    /// The last sequence number already dealt with: ours, or one reported or skipped.
    static SEEN: Cell<u32> = const { Cell::new(0) };
}

fn formats() -> [u32; 3] {
    // SAFETY: registering a format name has no preconditions; the same name gives the same id.
    unsafe {
        [
            RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing")),
            RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory")),
            RegisterClipboardFormatW(w!("CanUploadToCloudClipboard")),
        ]
    }
}

/// Starts reporting changes made from now on. What is on the clipboard already stays here.
pub fn start() {
    // SAFETY: no preconditions.
    SEEN.set(unsafe { GetClipboardSequenceNumber() });
    ACTIVE.set(true);
}

pub fn stop() {
    ACTIVE.set(false);
}

pub fn active() -> bool {
    ACTIVE.get()
}

/// Open clipboard; closed on drop.
struct Open;

impl Open {
    /// Another program may hold the clipboard for a moment, so this retries.
    // ponytail: up to 200 ms on the UI thread, then gives up on this change.
    fn new(owner: HWND) -> Option<Open> {
        for _ in 0..10 {
            // SAFETY: `owner` is a window of this thread.
            if unsafe { OpenClipboard(Some(owner)) }.is_ok() {
                return Some(Open);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: this thread opened the clipboard.
        let _ = unsafe { CloseClipboard() };
    }
}

/// Handles WM_CLIPBOARDUPDATE: the text to send to the viewer, if any.
pub fn changed(owner: HWND) -> Option<FromUi> {
    // SAFETY: no preconditions.
    let seq = unsafe { GetClipboardSequenceNumber() };
    if !ACTIVE.get() || seq == SEEN.get() {
        return None;
    }
    SEEN.set(seq);
    let _open = Open::new(owner)?;
    // SAFETY: the clipboard is open; the data handle is only read while locked, within
    // the size Windows reports for it.
    unsafe {
        if IsClipboardFormatAvailable(formats()[0]).is_ok() {
            return None;
        }
        let mem = HGLOBAL(GetClipboardData(CF_UNICODETEXT.0.into()).ok()?.0);
        let p = GlobalLock(mem) as *const u16;
        if p.is_null() {
            return None;
        }
        let all = std::slice::from_raw_parts(p, GlobalSize(mem) / 2);
        let units = &all[..all.iter().position(|&u| u == 0).unwrap_or(all.len())];
        // A UTF-16 unit is at least one UTF-8 byte, so this needs no conversion.
        let msg = if units.len() > MAX_CLIPBOARD {
            Some(FromUi::ClipboardTooLarge)
        } else {
            let text = String::from_utf16_lossy(units);
            match text.len() {
                0 => None,
                n if n > MAX_CLIPBOARD => Some(FromUi::ClipboardTooLarge),
                _ => Some(FromUi::Clipboard(text)),
            }
        };
        let _ = GlobalUnlock(mem);
        msg
    }
}

/// Puts text on the clipboard, kept out of clipboard history, cloud sync and other monitors.
pub fn write(owner: HWND, text: &str) -> bool {
    let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
    let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let Some(open) = Open::new(owner) else {
        return false;
    };
    let [exclude, history, cloud] = formats();
    // SAFETY: the clipboard is open and owned by `owner`, which EmptyClipboard requires
    // for SetClipboardData to work.
    let ok = unsafe {
        EmptyClipboard().is_ok()
            && set(CF_UNICODETEXT.0.into(), wide.align_to::<u8>().1)
            && set(exclude, &0u32.to_ne_bytes())
            && set(history, &0u32.to_ne_bytes())
            && set(cloud, &0u32.to_ne_bytes())
    };
    drop(open);
    // SAFETY: no preconditions.
    SEEN.set(unsafe { GetClipboardSequenceNumber() });
    ok
}

/// SetClipboardData with a copy of `bytes`. The clipboard must be open.
unsafe fn set(format: u32, bytes: &[u8]) -> bool {
    // SAFETY: the copy stays within the new allocation; on success the system owns it.
    unsafe {
        let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, bytes.len()) else {
            return false;
        };
        let p = GlobalLock(mem) as *mut u8;
        if p.is_null() {
            let _ = windows::Win32::Foundation::GlobalFree(Some(mem));
            return false;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = GlobalUnlock(mem);
        if SetClipboardData(format, Some(HANDLE(mem.0))).is_err() {
            let _ = windows::Win32::Foundation::GlobalFree(Some(mem));
            return false;
        }
        true
    }
}

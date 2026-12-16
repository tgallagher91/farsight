//! Keeps a window-less thread attached to the desktop that receives input.

use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetThreadDesktop,
    GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;

/// The input desktop this thread is attached to. One per thread; closes its handle on drop.
pub struct InputDesktop {
    /// The desktop the thread started on, which must not be closed.
    original: HDESK,
    /// The handle we opened and attached to, if any.
    owned: Option<HDESK>,
    name: Vec<u16>,
}

impl InputDesktop {
    pub fn new() -> Self {
        // SAFETY: the handle from GetThreadDesktop belongs to the thread and is never closed here.
        let original = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.unwrap_or_default();
        Self {
            original,
            owned: None,
            name: name(original),
        }
    }

    /// The name of the desktop this thread is attached to, such as `Default` or `Winlogon`.
    pub fn name(&self) -> String {
        String::from_utf16_lossy(&self.name)
    }

    /// Re-attaches the calling thread if the input desktop changed. Returns `Ok(true)` if
    /// it did, and `Err` if this process may not open the current input desktop.
    pub fn follow(&mut self) -> Result<bool, windows::core::Error> {
        // GENERIC_WRITE includes DESKTOP_JOURNALPLAYBACK: without it SendInput on the secure
        // desktop does nothing and still reports success. GENERIC_READ covers READOBJECTS.
        let access = DESKTOP_ACCESS_FLAGS(GENERIC_READ.0 | GENERIC_WRITE.0);
        // SAFETY: plain call; the returned handle is closed below or kept in `owned`.
        let desk = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) }?;
        let new = name(desk);
        if !new.is_empty() && new == self.name {
            // SAFETY: we opened it and nothing uses it.
            unsafe { CloseDesktop(desk) }.ok();
            return Ok(false);
        }
        // SAFETY: fails, without effect, if this thread owns windows or hooks.
        if let Err(e) = unsafe { SetThreadDesktop(desk) } {
            // SAFETY: we opened it, and this thread did not switch to it.
            unsafe { CloseDesktop(desk) }.ok();
            return Err(e);
        }
        if let Some(old) = self.owned.replace(desk) {
            // SAFETY: this thread no longer uses the old handle.
            unsafe { CloseDesktop(old) }.ok();
        }
        self.name = new;
        Ok(true)
    }
}

impl Drop for InputDesktop {
    fn drop(&mut self) {
        if let Some(desk) = self.owned.take() {
            // SAFETY: a desktop in use by this thread cannot be closed, so detach first.
            unsafe {
                SetThreadDesktop(self.original).ok();
                CloseDesktop(desk).ok();
            }
        }
    }
}

fn name(desk: HDESK) -> Vec<u16> {
    let mut buf = [0u16; 64];
    // SAFETY: the buffer is valid for its size in bytes.
    let ok = unsafe {
        GetUserObjectInformationW(
            HANDLE(desk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            size_of_val(&buf) as u32,
            None,
        )
    };
    if ok.is_err() {
        return Vec::new();
    }
    buf.iter().copied().take_while(|&c| c != 0).collect()
}

/// Makes the calling thread per-monitor DPI aware (v2, or v1 before Windows 10 1703), so
/// that it sees physical pixels whatever the process manifest says. The capture and input
/// threads both call this, through `Screen::new` and `Input::new`, so their coordinates agree.
pub fn per_monitor_dpi() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        SetThreadDpiAwarenessContext,
    };
    // SAFETY: plain calls; a null result means the context is not supported.
    unsafe {
        if SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
            .0
            .is_null()
        {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
        }
    }
}

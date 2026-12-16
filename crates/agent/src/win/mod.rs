//! Everything that calls Windows.

pub mod desktop;
pub mod input;
pub mod install;
pub mod screen;
pub mod service;
pub mod spawn;
pub mod ui;

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Foundation::{HANDLE, WIN32_ERROR};
use windows::Win32::System::Diagnostics::Debug::IMAGE_LOAD_CONFIG_DIRECTORY64;
use windows::Win32::System::EventLog::{
    EVENTLOG_INFORMATION_TYPE, RegisterEventSourceW, ReportEventW,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW, SetDefaultDllDirectories,
};
use windows::Win32::System::Registry::*;
use windows::Win32::UI::WindowsAndMessaging::{
    MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW,
};
use windows::core::{HSTRING, PCSTR, PCWSTR};

/// The event source, service name and folder name.
pub const NAME: &str = "Farsight";

/// Writes one line to the Windows event log under the source `Farsight`. The source's
/// message file is this exe, whose message 1 is `%1`; see `install`. Without that
/// registration, as in assist mode, the event viewer adds a "description not found" note.
pub fn log_event(text: &str) {
    static SOURCE: OnceLock<usize> = OnceLock::new();
    let source = *SOURCE.get_or_init(|| {
        // SAFETY: plain call with a valid string.
        unsafe { RegisterEventSourceW(None, &HSTRING::from(NAME)) }.map_or(0, |h| h.0 as usize)
    });
    if source == 0 {
        return eprintln!("{text}");
    }
    // An event string may have at most 31839 characters.
    let text: String = text.chars().take(31_000).collect();
    let text = HSTRING::from(text);
    // SAFETY: the handle stays registered for the life of the process; the string is valid.
    let _ = unsafe {
        ReportEventW(
            HANDLE(source as _),
            EVENTLOG_INFORMATION_TYPE,
            0,
            1,
            None,
            0,
            Some(&[PCWSTR(text.as_ptr())]),
            None,
        )
    };
}

/// The image's load configuration. Its `DependentLoadFlags` make the loader resolve the
/// exe's own static imports from System32 only, but not their imports. The assist exe
/// runs from a downloads folder, where a DLL planted beside it would otherwise load
/// before `main`. Imports whose own imports are not KnownDLLs are delay loaded instead;
/// see `DELAYED` in build.rs. GNU ld 2.44 does not point the PE header at this symbol,
/// so `./x agent` does, and checks the flags.
#[used]
#[allow(non_upper_case_globals)]
#[unsafe(no_mangle)]
static _load_config_used: IMAGE_LOAD_CONFIG_DIRECTORY64 = {
    // SAFETY: a plain struct of integers, for which all zeroes is valid and means "unset".
    let mut c: IMAGE_LOAD_CONFIG_DIRECTORY64 = unsafe { std::mem::zeroed() };
    c.Size = size_of::<IMAGE_LOAD_CONFIG_DIRECTORY64>() as u32;
    c.DependentLoadFlags = LOAD_LIBRARY_SEARCH_SYSTEM32.0 as u16;
    c
};

/// Makes `LoadLibrary`, and so the delay loaded imports, search System32 only, for the
/// DLL and its dependencies.
pub fn harden_dll_search() {
    // SAFETY: plain call.
    let _ = unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };
}

/// Finds a function in a DLL loaded from System32 only. For DLLs that are not KnownDLLs,
/// so that they stay out of the static import table. The DLL stays loaded.
///
/// # Safety
/// `F` must be an `unsafe extern "system" fn` type with the function's real signature.
pub unsafe fn system_fn<F: Copy>(dll: &str, name: &std::ffi::CStr) -> Option<F> {
    assert_eq!(size_of::<F>(), size_of::<usize>());
    // SAFETY: plain calls with valid strings; the caller vouches for `F`.
    unsafe {
        let module =
            LoadLibraryExW(&HSTRING::from(dll), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let f = GetProcAddress(module, PCSTR(name.as_ptr().cast()))?;
        Some(std::mem::transmute_copy(&f))
    }
}

// The windows crate has these behind a feature this crate does not enable.
#[link(name = "kernel32")]
unsafe extern "system" {
    fn AttachConsole(process: u32) -> i32;
    fn SetStdHandle(which: u32, handle: HANDLE) -> i32;
}

static NO_CONSOLE: AtomicBool = AtomicBool::new(false);

/// For command-line roles: the exe is a GUI program, so it has no console of its own.
/// Output already redirected to a file or pipe stays there. Otherwise this attaches to the
/// console of the shell that started it. When there is none, `no_console` turns true and
/// messages go to a message box.
pub fn attach_console() {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Storage::FileSystem::*;
    // SAFETY: plain call; a handle that is not open gives FILE_TYPE_UNKNOWN.
    let valid = |h: HANDLE| !h.is_invalid() && unsafe { GetFileType(h) } != FILE_TYPE_UNKNOWN;
    if valid(HANDLE(std::io::stdout().as_raw_handle())) {
        return;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    // SAFETY: plain calls; CONOUT$ is opened only to become the standard handles.
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return NO_CONSOLE.store(true, Ordering::Relaxed);
        }
        let Ok(out) = CreateFileW(
            &HSTRING::from("CONOUT$"),
            (windows::Win32::Foundation::GENERIC_READ | windows::Win32::Foundation::GENERIC_WRITE)
                .0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        ) else {
            return NO_CONSOLE.store(true, Ordering::Relaxed);
        };
        const STD_OUTPUT: u32 = -11i32 as u32;
        const STD_ERROR: u32 = -12i32 as u32;
        SetStdHandle(STD_OUTPUT, out);
        if !valid(HANDLE(std::io::stderr().as_raw_handle())) {
            SetStdHandle(STD_ERROR, out);
        }
    }
}

/// Whether a command-line role found no console to print to.
pub fn no_console() -> bool {
    NO_CONSOLE.load(Ordering::Relaxed)
}

/// Shows `text` to the person at the desktop. Not in session 0, where nobody could
/// answer it and a deployment tool would wait for ever; there the exit code has to do.
pub fn message_box(text: &str, error: bool) {
    let mut session = 0;
    // SAFETY: valid out pointer.
    let found = unsafe {
        windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(
            windows::Win32::System::Threading::GetCurrentProcessId(),
            &mut session,
        )
    };
    if found.is_err() || session == 0 {
        return;
    }
    let style = MB_OK
        | if error {
            MB_ICONERROR
        } else {
            MB_ICONINFORMATION
        };
    // SAFETY: plain call with valid strings.
    unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(NAME), style) };
}

/// A registry value this program reads or writes.
pub enum RegValue<'a> {
    Str(&'a str),
    ExpandStr(&'a str),
    Dword(u32),
}

/// Creates `key` if needed and sets one value.
pub fn reg_set(root: HKEY, key: &str, name: &str, value: RegValue) -> Result<(), String> {
    let (kind, data): (_, Vec<u8>) = match value {
        RegValue::Str(s) => (REG_SZ, wide_bytes(s)),
        RegValue::ExpandStr(s) => (REG_EXPAND_SZ, wide_bytes(s)),
        RegValue::Dword(v) => (REG_DWORD, v.to_le_bytes().to_vec()),
    };
    let mut h = HKEY::default();
    // SAFETY: valid strings and out pointer; the key is closed below.
    unsafe {
        check(RegCreateKeyExW(
            root,
            &HSTRING::from(key),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut h,
            None,
        ))
        .map_err(|e| format!("registry {key}: {e}"))?;
        let r = check(RegSetValueExW(
            h,
            &HSTRING::from(name),
            None,
            kind,
            Some(&data),
        ));
        let _ = RegCloseKey(h);
        r.map_err(|e| format!("registry {key}\\{name}: {e}"))
    }
}

pub fn reg_dword(root: HKEY, key: &str, name: &str) -> Option<u32> {
    let mut v = 0u32;
    let mut size = 4u32;
    // SAFETY: the buffer is 4 bytes, as `size` says.
    let r = unsafe {
        RegGetValueW(
            root,
            &HSTRING::from(key),
            &HSTRING::from(name),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut v).cast()),
            Some(&mut size),
        )
    };
    check(r).ok().map(|_| v)
}

pub fn reg_string(root: HKEY, key: &str, name: &str) -> Option<String> {
    let mut buf = vec![0u16; 2048];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: `size` is the buffer's size in bytes.
    let r = unsafe {
        RegGetValueW(
            root,
            &HSTRING::from(key),
            &HSTRING::from(name),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    check(r).ok()?;
    let len = (size as usize / 2).saturating_sub(1);
    String::from_utf16(&buf[..len]).ok()
}

/// Deletes one value; a missing value is not an error.
pub fn reg_delete_value(root: HKEY, key: &str, name: &str) {
    let mut h = HKEY::default();
    // SAFETY: valid strings and out pointer; the key is closed below.
    unsafe {
        if check(RegOpenKeyExW(
            root,
            &HSTRING::from(key),
            None,
            KEY_SET_VALUE,
            &mut h,
        ))
        .is_ok()
        {
            let _ = RegDeleteValueW(h, &HSTRING::from(name));
            let _ = RegCloseKey(h);
        }
    }
}

/// Deletes a key and everything under it; a missing key is not an error.
pub fn reg_delete_tree(root: HKEY, key: &str) {
    // SAFETY: valid string.
    let _ = unsafe { RegDeleteTreeW(root, &HSTRING::from(key)) };
    // SAFETY: valid string.
    let _ = unsafe { RegDeleteKeyW(root, &HSTRING::from(key)) };
}

fn check(e: WIN32_ERROR) -> windows::core::Result<()> {
    e.ok()
}

fn wide_bytes(s: &str) -> Vec<u8> {
    s.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

const USER_KEY: &str = r"Software\Farsight";

/// Assist mode: the server this user last connected to.
pub fn remembered_server() -> Option<String> {
    reg_string(HKEY_CURRENT_USER, USER_KEY, "Server")
}

pub fn remember_server(server: Option<&str>) {
    match server {
        Some(s) => {
            let _ = reg_set(HKEY_CURRENT_USER, USER_KEY, "Server", RegValue::Str(s));
        }
        None => reg_delete_value(HKEY_CURRENT_USER, USER_KEY, "Server"),
    }
}

/// Closes a kernel handle on drop.
pub struct Owned(pub HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: this wrapper owns the handle.
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.0) };
        }
    }
}

// SAFETY: a kernel handle may be used and closed from any thread.
unsafe impl Send for Owned {}

/// A security descriptor parsed from SDDL, freed on drop.
pub struct Sddl(pub windows::Win32::Security::PSECURITY_DESCRIPTOR);

impl Sddl {
    pub fn new(sddl: &str) -> Result<Self, String> {
        use windows::Win32::Security::Authorization::*;
        let mut sd = windows::Win32::Security::PSECURITY_DESCRIPTOR::default();
        // SAFETY: valid string and out pointer.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        }
        .map_err(|e| format!("SDDL {sddl}: {e}"))?;
        Ok(Sddl(sd))
    }

    /// Non-inheritable attributes that carry this descriptor.
    pub fn attributes(&self) -> windows::Win32::Security::SECURITY_ATTRIBUTES {
        windows::Win32::Security::SECURITY_ATTRIBUTES {
            nLength: size_of::<windows::Win32::Security::SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for Sddl {
    fn drop(&mut self) {
        // SAFETY: the descriptor came from LocalAlloc inside the conversion.
        unsafe {
            windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(
                self.0.0,
            )))
        };
    }
}

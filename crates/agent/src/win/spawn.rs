//! Starting processes in the right session with the right token, and the pipes to `ui`.
//!
//! Logon and logoff during a session: the `ui` process runs with the user's token, so a
//! logoff ends it, `rx` ends and the session ends. A logon in the console session makes
//! the service restart the host (see `service`), which ends a session that started at the
//! logon screen without a banner. The operator reconnects and the banner shows.

use super::{Owned, log_event, system_fn};
use crate::platform::{FromUi, ToUi, UI_QUEUE, UiLink};
use crate::{read_frame, write_frame};
use std::ffi::c_void;
use std::fs::File;
use std::os::windows::io::FromRawHandle;
use std::sync::OnceLock;
use tokio::sync::mpsc::channel;
use windows::Win32::Foundation::*;
use windows::Win32::Security::*;
use windows::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::*;
use windows::core::{BOOL, HSTRING, PWSTR, w};

/// Starts `farsight.exe ui` as the user logged on to this session, linked over inherited
/// anonymous pipes. `None` only if nobody is logged on. If someone may be logged on but the
/// UI cannot start, the link it returns is already closed, so the session ends.
pub fn start_ui() -> Option<UiLink> {
    let mut session = 0;
    // SAFETY: plain call with a valid out pointer.
    let link = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }
        .map_err(|e| format!("ProcessIdToSessionId: {e}"))
        .and_then(|()| user_token(session))
        .and_then(|user| user.map(|u| launch_ui(&u)).transpose());
    ui_or_closed(link.inspect_err(|e| {
        log_event(&format!(
            "Farsight could not start its window for the logged-on user: {e}"
        ))
    }))
}

/// Only `Ok(None)`, nobody logged on, serves without the UI. An error gives a closed link.
fn ui_or_closed(link: Result<Option<UiLink>, String>) -> Option<UiLink> {
    link.unwrap_or_else(|_| {
        let (tx, _) = channel(1);
        let (_, rx) = channel(1);
        Some(UiLink { tx, rx })
    })
}

fn launch_ui(user: &Owned) -> Result<UiLink, String> {
    let token = unelevated(user)?;
    let (child_in, parent_in) = pipe()?;
    let (parent_out, child_out) = pipe()?;
    // SAFETY: plain calls on handles this function owns.
    unsafe {
        SetHandleInformation(parent_in.0, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0))
            .and_then(|_| {
                SetHandleInformation(parent_out.0, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0))
            })
            .map_err(|e| e.to_string())?;
    }
    let (process, job) = launch(token.0, "ui", Some(child_in.0), Some(child_out.0))?;
    drop((child_in, child_out));
    let (mut to_ui, mut from_ui) = (into_file(parent_in), into_file(parent_out));

    let (tx, mut to_rx) = channel::<ToUi>(UI_QUEUE);
    let (from_tx, rx) = channel::<FromUi>(UI_QUEUE);
    std::thread::spawn(move || {
        // Whole values, not the handle fields a closure would otherwise capture.
        let (process, job) = (process, job);
        while let Some(m) = to_rx.blocking_recv() {
            let json = serde_json::to_vec(&m).expect("ToUi serialises");
            if write_frame(&mut to_ui, &json).is_err() {
                break;
            }
        }
        // End of stream tells the UI to exit; the job ends it if it does not.
        drop(to_ui);
        // SAFETY: the process handle is valid until `process` drops.
        unsafe { WaitForSingleObject(process.0, 3000) };
        drop(job);
    });
    std::thread::spawn(move || {
        // The UI runs as the user, so anything the user runs can write here. Parse
        // strictly and stop at the first bad frame.
        while let Ok(Some(frame)) = read_frame(&mut from_ui) {
            let Ok(mut m) = serde_json::from_slice::<FromUi>(&frame) else {
                break;
            };
            if let FromUi::Clipboard(text) = &m
                && text.len() > farsight_proto::MAX_CLIPBOARD
            {
                m = FromUi::ClipboardTooLarge;
            }
            if from_tx.blocking_send(m).is_err() {
                break;
            }
        }
    });
    Ok(UiLink { tx, rx })
}

/// The `ui` role: bridges stdin and stdout to [`super::ui::run`]. Only the host starts it,
/// with two pipes; anything else, such as a console, makes it exit.
pub fn ui_main() {
    use std::os::windows::io::AsRawHandle;
    // SAFETY: plain call on a standard handle; one that is not open gives FILE_TYPE_UNKNOWN.
    let pipe = |h: *mut c_void| unsafe { GetFileType(HANDLE(h)) } == FILE_TYPE_PIPE;
    if !pipe(std::io::stdin().as_raw_handle()) || !pipe(std::io::stdout().as_raw_handle()) {
        return;
    }
    let (to_tx, to_rx) = channel::<ToUi>(UI_QUEUE);
    let (from_tx, mut from_rx) = channel::<FromUi>(UI_QUEUE);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        while let Ok(Some(frame)) = read_frame(&mut stdin) {
            let Ok(m) = serde_json::from_slice::<ToUi>(&frame) else {
                break;
            };
            if to_tx.blocking_send(m).is_err() {
                break;
            }
        }
    });
    std::thread::spawn(move || {
        let mut stdout = std::io::stdout().lock();
        while let Some(m) = from_rx.blocking_recv() {
            let json = serde_json::to_vec(&m).expect("FromUi serialises");
            if write_frame(&mut stdout, &json).is_err() {
                break;
            }
        }
    });
    super::ui::run(None, to_rx, from_tx);
}

/// Starts this exe with `args` under `token` on `winsta0\default`, with an environment
/// built for the token, in a job that kills it when the returned job handle closes.
/// `stdin` and `stdout`, which must be inheritable, are the only handles it inherits.
pub(super) fn launch(
    token: HANDLE,
    args: &str,
    stdin: Option<HANDLE>,
    stdout: Option<HANDLE>,
) -> Result<(Owned, Owned), String> {
    enable_privileges();
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd: Vec<u16> = format!("{} {args}\0", crate::quote_arg(&exe.to_string_lossy()))
        .encode_utf16()
        .collect();
    let mut desktop: Vec<u16> = "winsta0\\default\0".encode_utf16().collect();
    let env = Environment::new(token)?;
    let err = |what: &'static str| move |e: windows::core::Error| format!("{what}: {e}");

    // SAFETY: every pointer passed below outlives the call that uses it, and every handle
    // created here is owned by an `Owned` or closed before returning.
    unsafe {
        let job = Owned(CreateJobObjectW(None, None).map_err(err("CreateJobObject"))?);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        )
        .map_err(err("SetInformationJobObject"))?;

        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.lpDesktop = PWSTR(desktop.as_mut_ptr());
        let mut flags = CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW;
        let handles: Vec<HANDLE> = stdin.into_iter().chain(stdout).collect();
        // Pointer-aligned storage for the attribute list.
        let mut list_buf: Vec<usize> = Vec::new();
        if !handles.is_empty() {
            let mut size = 0;
            let _ = InitializeProcThreadAttributeList(None, 1, None, &mut size);
            list_buf.resize(size.div_ceil(size_of::<usize>()), 0);
            let list = LPPROC_THREAD_ATTRIBUTE_LIST(list_buf.as_mut_ptr().cast());
            InitializeProcThreadAttributeList(Some(list), 1, None, &mut size)
                .map_err(err("InitializeProcThreadAttributeList"))?;
            si.lpAttributeList = list;
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handles.as_ptr().cast()),
                size_of_val(handles.as_slice()),
                None,
                None,
            )
            .map_err(err("UpdateProcThreadAttribute"))?;
            si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            si.StartupInfo.hStdInput = stdin.unwrap_or_default();
            si.StartupInfo.hStdOutput = stdout.unwrap_or_default();
            flags |= EXTENDED_STARTUPINFO_PRESENT;
        } else {
            si.StartupInfo.cb = size_of::<STARTUPINFOW>() as u32;
        }

        let mut pi = PROCESS_INFORMATION::default();
        let created = CreateProcessAsUserW(
            Some(token),
            &HSTRING::from(exe.as_os_str()),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            !handles.is_empty(),
            flags,
            Some(env.0),
            None,
            &si.StartupInfo,
            &mut pi,
        );
        if !si.lpAttributeList.0.is_null() {
            DeleteProcThreadAttributeList(si.lpAttributeList);
        }
        created.map_err(err("CreateProcessAsUser"))?;
        let (process, thread) = (Owned(pi.hProcess), Owned(pi.hThread));
        if let Err(e) = AssignProcessToJobObject(job.0, process.0) {
            let _ = TerminateProcess(process.0, 1);
            return Err(format!("AssignProcessToJobObject: {e}"));
        }
        ResumeThread(thread.0);
        Ok((process, job))
    }
}

/// An environment block from `CreateEnvironmentBlock`, without the caller's variables.
struct Environment(*const c_void);

impl Environment {
    fn new(token: HANDLE) -> Result<Self, String> {
        type Create = unsafe extern "system" fn(*mut *mut c_void, HANDLE, BOOL) -> BOOL;
        // SAFETY: the signature matches the documented one.
        let create = unsafe { system_fn::<Create>("userenv.dll", c"CreateEnvironmentBlock") }
            .ok_or("userenv.dll")?;
        let mut env = std::ptr::null_mut();
        // SAFETY: valid out pointer; the block is freed on drop.
        unsafe { create(&mut env, token, false.into()) }
            .ok()
            .map_err(|e| format!("CreateEnvironmentBlock: {e}"))?;
        Ok(Environment(env))
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        type Destroy = unsafe extern "system" fn(*const c_void) -> BOOL;
        // SAFETY: the signature matches the documented one, and the block came from
        // CreateEnvironmentBlock.
        unsafe {
            if let Some(destroy) = system_fn::<Destroy>("userenv.dll", c"DestroyEnvironmentBlock") {
                let _ = destroy(self.0);
            }
        }
    }
}

/// The primary token of the user logged on to `session`, `None` if nobody is, and an error
/// if that is not known. Needs SYSTEM with SeTcbPrivilege.
pub(super) fn user_token(session: u32) -> Result<Option<Owned>, String> {
    type Query = unsafe extern "system" fn(u32, *mut HANDLE) -> BOOL;
    static QUERY: OnceLock<Option<Query>> = OnceLock::new();
    // SAFETY: the signature matches the documented one.
    let query = (*QUERY.get_or_init(|| unsafe { system_fn("wtsapi32.dll", c"WTSQueryUserToken") }))
        .ok_or("wtsapi32.dll could not be loaded")?;
    let mut token = HANDLE::default();
    // SAFETY: valid out pointer.
    let ok = unsafe { query(session, &mut token) }.as_bool();
    // SAFETY: plain call, straight after the query.
    logged_on(ok.then_some(Owned(token)), unsafe { GetLastError() })
}

/// Only ERROR_NO_TOKEN means that nobody is logged on.
fn logged_on(token: Option<Owned>, error: WIN32_ERROR) -> Result<Option<Owned>, String> {
    match token {
        Some(t) => Ok(Some(t)),
        None if error == ERROR_NO_TOKEN => Ok(None),
        None => Err(format!("WTSQueryUserToken failed with error {}", error.0)),
    }
}

/// The UI must not run elevated. With UAC on, an administrator's session token may be the
/// full one; its linked token is then the filtered one. With UAC off there is no filtered
/// token, and the UI runs with the user's full token, like the rest of their desktop.
fn unelevated(user: &Owned) -> Result<Owned, String> {
    // SAFETY: the out buffers have the sizes passed.
    unsafe {
        let mut kind = TOKEN_ELEVATION_TYPE(0);
        let mut len = 0;
        GetTokenInformation(
            user.0,
            TokenElevationType,
            Some((&raw mut kind).cast()),
            size_of_val(&kind) as u32,
            &mut len,
        )
        .map_err(|e| format!("TokenElevationType: {e}"))?;
        let source = if kind == TokenElevationTypeFull {
            let mut linked = TOKEN_LINKED_TOKEN::default();
            GetTokenInformation(
                user.0,
                TokenLinkedToken,
                Some((&raw mut linked).cast()),
                size_of_val(&linked) as u32,
                &mut len,
            )
            .map_err(|e| format!("TokenLinkedToken: {e}"))?;
            Owned(linked.LinkedToken)
        } else {
            Owned(HANDLE::default())
        };
        let from = if source.0.is_invalid() {
            user.0
        } else {
            source.0
        };
        let mut primary = HANDLE::default();
        DuplicateTokenEx(
            from,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        )
        .map_err(|e| format!("DuplicateTokenEx: {e}"))?;
        Ok(Owned(primary))
    }
}

/// An anonymous pipe whose two handles are inheritable: (read, write).
fn pipe() -> Result<(Owned, Owned), String> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: true.into(),
    };
    let (mut r, mut w) = (HANDLE::default(), HANDLE::default());
    // SAFETY: valid out pointers.
    unsafe { CreatePipe(&mut r, &mut w, Some(&sa), 64 * 1024) }.map_err(|e| e.to_string())?;
    Ok((Owned(r), Owned(w)))
}

fn into_file(h: Owned) -> File {
    let raw = h.0.0;
    std::mem::forget(h);
    // SAFETY: the handle was owned by `h`, which no longer closes it.
    unsafe { File::from_raw_handle(raw) }
}

/// CreateProcessAsUser needs these; a LocalSystem token has them but not enabled.
fn enable_privileges() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: plain calls with valid pointers; the token handle is closed by `Owned`.
        unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token).is_err() {
                return;
            }
            let token = Owned(token);
            for name in [
                w!("SeAssignPrimaryTokenPrivilege"),
                w!("SeIncreaseQuotaPrivilege"),
            ] {
                let mut tp = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    ..Default::default()
                };
                tp.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
                if LookupPrivilegeValueW(None, name, &mut tp.Privileges[0].Luid).is_ok() {
                    let _ = AdjustTokenPrivileges(token.0, false, Some(&tp), 0, None, None);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_starting_the_ui_ends_the_session() {
        assert!(ui_or_closed(Ok(None)).is_none());
        let mut link = ui_or_closed(Err("no".into())).expect("a link");
        assert!(link.tx.is_closed());
        assert!(matches!(
            link.rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn only_no_token_means_nobody_is_logged_on() {
        assert!(matches!(logged_on(None, ERROR_NO_TOKEN), Ok(None)));
        for e in [
            ERROR_ACCESS_DENIED,
            ERROR_PRIVILEGE_NOT_HELD,
            ERROR_NOT_ENOUGH_MEMORY,
        ] {
            assert!(logged_on(None, e).is_err());
        }
    }
}

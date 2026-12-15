//! The service in session 0: keeps one `host` process running in the console session and
//! sends Ctrl+Alt+Del when the host asks for it.
//!
//! Ctrl+Alt+Del: the host sets the auto-reset event `Global\FarsightCad`, which only SYSTEM
//! may open, and the service calls `SendSAS(FALSE)`. Microsoft's SendSAS page says only
//! that a service impersonating another token sends the SAS to that token's session; it
//! does not say where a call without impersonation goes. So the service impersonates its
//! own token set to the console session around the call.

use super::spawn::{launch, user_token};
use super::{NAME, Owned, Sddl, log_event, reg_dword, system_fn};
use std::ffi::OsString;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
use windows::Win32::Security::*;
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Threading::*;
use windows::core::{BOOL, HSTRING};
use windows_service::service::*;
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

const CAD_EVENT: &str = r"Global\FarsightCad";
/// Where the "Disable or enable software Secure Attention Sequence" policy lives.
pub(super) const SAS_POLICY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
pub(super) const SAS_VALUE: &str = "SoftwareSASGeneration";
const POLL: Duration = Duration::from_secs(3);
/// A host that ran this long before exiting resets the back-off.
const STABLE: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

define_windows_service!(ffi_service_main, service_main);

/// The `service` role.
pub fn run() -> Result<(), String> {
    service_dispatcher::start(NAME, ffi_service_main)
        .map_err(|e| format!("the service role runs only under the service manager: {e}"))
}

/// Called in the host: asks the service for Ctrl+Alt+Del. False when the machine policy
/// does not let services send it, or when this process may not signal the service, as in
/// assist mode.
pub fn send_cad() -> bool {
    if !matches!(
        reg_dword(HKEY_LOCAL_MACHINE, SAS_POLICY, SAS_VALUE),
        Some(1 | 3)
    ) {
        return false;
    }
    // SAFETY: plain calls; the handle is closed by `Owned`.
    unsafe {
        OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(CAD_EVENT))
            .is_ok_and(|h| SetEvent(Owned(h).0).is_ok())
    }
}

fn service_main(_args: Vec<OsString>) {
    if let Err(e) = serve() {
        log_event(&format!("Farsight service stopped: {e}"));
    }
}

fn serve() -> Result<(), String> {
    let event = |manual| {
        // SAFETY: plain call.
        unsafe { CreateEventW(None, manual, false, None) }
            .map(Owned)
            .map_err(|e| e.to_string())
    };
    let (stop, wake) = (event(true)?, event(false)?);
    let (stop_raw, wake_raw) = (stop.0.0 as usize, wake.0.0 as usize);
    let status = service_control_handler::register(NAME, move |control| {
        let signal = |raw: usize| {
            // SAFETY: the events live until `serve` returns, after the service stops.
            let _ = unsafe { SetEvent(HANDLE(raw as _)) };
            ServiceControlHandlerResult::NoError
        };
        match control {
            ServiceControl::Stop | ServiceControl::Preshutdown => signal(stop_raw),
            ServiceControl::SessionChange(_) => signal(wake_raw),
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    })
    .map_err(|e| e.to_string())?;
    let set = |state, accept, code| {
        let _ = status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accept,
            exit_code: ServiceExitCode::Win32(code),
            checkpoint: 0,
            wait_hint: Duration::from_secs(5),
            process_id: None,
        });
    };

    let result = cad_event().map(|cad| {
        set(
            ServiceState::Running,
            ServiceControlAccept::STOP
                | ServiceControlAccept::PRESHUTDOWN
                | ServiceControlAccept::SESSION_CHANGE,
            0,
        );
        supervise(&stop, &wake, &cad);
    });
    let code = if result.is_ok() {
        0
    } else {
        ERROR_SERVICE_SPECIFIC_ERROR.0
    };
    set(ServiceState::Stopped, ServiceControlAccept::empty(), code);
    result
}

struct Host {
    /// Console session and whether a user was logged on to it.
    key: (u32, bool),
    process: Owned,
    /// Closing it ends the host and the `ui` it started.
    _job: Owned,
    started: Instant,
}

/// Runs until `stop` is set. Keeps one host in the console session, restarted when the
/// session or its logged-on user changes, and after an exit with a growing back-off.
fn supervise(stop: &Owned, wake: &Owned, cad: &Owned) {
    let mut host: Option<Host> = None;
    let mut backoff = Duration::ZERO;
    let mut not_before = Instant::now();
    let mut last_sas: Option<Instant> = None;
    loop {
        // SAFETY: plain call.
        let console = unsafe { WTSGetActiveConsoleSessionId() };
        // 0xFFFFFFFF: the console is attaching or detaching. Keep things as they are.
        let want = (console != u32::MAX).then(|| (console, user_token(console).is_some()));
        if let Some(h) = &host {
            // SAFETY: the process handle is valid while `h` lives.
            let exited = unsafe { WaitForSingleObject(h.process.0, 0) } == WAIT_OBJECT_0;
            if exited {
                let mut code = 0;
                // SAFETY: valid handle and out pointer.
                let _ = unsafe { GetExitCodeProcess(h.process.0, &mut code) };
                backoff = if h.started.elapsed() >= STABLE {
                    Duration::from_secs(1)
                } else {
                    (backoff * 2).clamp(Duration::from_secs(1), MAX_BACKOFF)
                };
                not_before = Instant::now() + backoff;
                log_event(&format!(
                    "Farsight host exited with code {code:#x}; starting it again in {} s.",
                    backoff.as_secs()
                ));
            }
            if exited || want.is_some_and(|w| w != h.key) {
                host = None;
            }
        }
        if host.is_none()
            && let Some(key) = want
            && Instant::now() >= not_before
        {
            match session_token(key.0).and_then(|t| launch(t.0, "host", None)) {
                Ok((process, job)) => {
                    host = Some(Host {
                        key,
                        process,
                        _job: job,
                        started: Instant::now(),
                    })
                }
                Err(e) => {
                    backoff = (backoff * 2).clamp(Duration::from_secs(1), MAX_BACKOFF);
                    not_before = Instant::now() + backoff;
                    log_event(&format!("Farsight could not start its host: {e}"));
                }
            }
        }

        let mut timeout = POLL;
        if host.is_none() && want.is_some() {
            timeout = timeout.min(not_before.saturating_duration_since(Instant::now()));
        }
        let mut handles = vec![stop.0, wake.0, cad.0];
        handles.extend(host.as_ref().map(|h| h.process.0));
        // SAFETY: all handles are valid for the duration of the wait.
        let woke = unsafe { WaitForMultipleObjects(&handles, false, timeout.as_millis() as u32) };
        match woke.0 {
            0 => return,
            2 if last_sas.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) => {
                last_sas = Some(Instant::now());
                send_sas(console);
            }
            // WAIT_FAILED should not happen; do not spin if it does.
            u32::MAX => std::thread::sleep(POLL),
            _ => {}
        }
    }
}

/// This service's own SYSTEM token, as a primary token set to `session`.
fn session_token(session: u32) -> Result<Owned, String> {
    // SAFETY: valid out pointers; the handles are closed by `Owned`.
    unsafe {
        let mut own = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_QUERY, &mut own)
            .map_err(|e| format!("OpenProcessToken: {e}"))?;
        let own = Owned(own);
        let mut dup = HANDLE::default();
        DuplicateTokenEx(
            own.0,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut dup,
        )
        .map_err(|e| format!("DuplicateTokenEx: {e}"))?;
        let dup = Owned(dup);
        SetTokenInformation(dup.0, TokenSessionId, (&raw const session).cast(), 4)
            .map_err(|e| format!("TokenSessionId: {e}"))?;
        Ok(dup)
    }
}

/// The event the host sets to ask for Ctrl+Alt+Del. Only SYSTEM may open it. If the name
/// already exists and SYSTEM does not own it, someone else made it first: refuse to run.
fn cad_event() -> Result<Owned, String> {
    let sd = Sddl::new("O:SYD:P(A;;GA;;;SY)")?;
    let sa = sd.attributes();
    // SAFETY: valid attributes and name; the handle is closed by `Owned`.
    let event = unsafe { CreateEventW(Some(&sa), false, false, &HSTRING::from(CAD_EVENT)) }
        .map(Owned)
        .map_err(|e| format!("{CAD_EVENT}: {e}"))?;
    // SAFETY: plain call, straight after CreateEventW.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS && !owned_by_system(&event) {
        return Err(format!(
            "{CAD_EVENT} already exists and does not belong to SYSTEM"
        ));
    }
    Ok(event)
}

fn owned_by_system(object: &Owned) -> bool {
    let mut owner = PSID::default();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: valid out pointers; the descriptor is freed below and `owner` points into it.
    unsafe {
        let r = GetSecurityInfo(
            object.0,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut sd),
        );
        let ok = r.is_ok() && IsWellKnownSid(owner, WinLocalSystemSid).as_bool();
        LocalFree(Some(HLOCAL(sd.0)));
        ok
    }
}

/// Ctrl+Alt+Del for the console session. Needs the SoftwareSASGeneration policy at 1 or 3;
/// otherwise Windows ignores the call.
fn send_sas(console: u32) {
    type SendSas = unsafe extern "system" fn(BOOL);
    // SAFETY: the signature matches the documented one.
    let Some(send_sas) = (unsafe { system_fn::<SendSas>("sas.dll", c"SendSAS") }) else {
        return log_event("Farsight could not load sas.dll for Ctrl+Alt+Del.");
    };
    let token = session_token(console);
    // SAFETY: the signature matches the documented one; impersonation is reverted below.
    unsafe {
        let impersonating = token
            .as_ref()
            .is_ok_and(|t| ImpersonateLoggedOnUser(t.0).is_ok());
        send_sas(false.into());
        if impersonating {
            let _ = RevertToSelf();
        }
    }
    log_event(&format!("Farsight sent Ctrl+Alt+Del to session {console}."));
}

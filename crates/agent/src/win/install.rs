//! `farsight.exe install` and `farsight.exe uninstall`.

use super::service::{SAS_POLICY, SAS_VALUE};
use super::{NAME, Owned, RegValue, Sddl, reg_delete_tree, reg_delete_value, reg_dword, reg_set};
use crate::InstallArgs;
use crate::config::Config;
use base64::{Engine, engine::general_purpose::STANDARD};
use farsight_proto::keys;
use farsight_proto::msg::Scope;
use std::ffi::OsStr;
use std::fs::File;
use std::io::Write;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE as HKLM;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{HSTRING, PCWSTR};
use windows_service::service::*;
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Farsight";
const EVENT_KEY: &str = r"SYSTEM\CurrentControlSet\Services\EventLog\Application\Farsight";
/// Set in the uninstall key when install set the SAS policy, so uninstall removes it.
const SAS_MARK: &str = "FarsightSetSoftwareSASGeneration";
const EXE: &str = "farsight.exe";
const CONFIG: &str = "config.json";
/// Files install may leave in its folder, and so the only ones uninstall deletes.
const FILES: [&str; 5] = [
    CONFIG,
    "config.json.new",
    "farsight.new",
    "farsight.old",
    EXE,
];

/// Reads the configuration beside this exe. Used by the `host` role.
pub fn load_config() -> Result<Config, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    read_config(&exe.with_file_name(CONFIG))?.ok_or_else(|| format!("{CONFIG} is missing"))
}

fn read_config(path: &Path) -> Result<Option<Config>, String> {
    match path.try_exists() {
        Ok(true) => Config::load(path).map(Some),
        Ok(false) => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub fn install(a: &InstallArgs) -> Result<(), String> {
    require_admin("install")?;
    let dir = install_dir()?;
    let old = read_config(&dir.join(CONFIG))?;
    let updating = old.is_some();

    // Enrol before touching anything, so a bad token or server changes nothing.
    let mut new_key = None;
    let mut name = None;
    let config = match (old, &a.token) {
        (old, Some(token)) => {
            let typed = a
                .server
                .as_deref()
                .or(old.as_ref().map(|c| c.server.as_str()));
            let server = crate::net::parse_origin(typed.ok_or("--token needs --server")?)?;
            let machine_name = match &a.name {
                Some(n) => n.clone(),
                None => computer_name()?,
            };
            let identity = keys::new_signing_key();
            let machine = crate::runtime().block_on(crate::net::enroll(
                &server,
                token,
                &identity,
                &machine_name,
            ))?;
            name = Some(machine_name.clone());
            let access_key = match (&a.access_key, old) {
                (Some(k), _) => {
                    new_key = Some(k.clone());
                    k.clone()
                }
                (None, Some(old)) => old.access_key,
                (None, None) => {
                    let k = keys::new_access_key();
                    new_key = Some(k.clone());
                    keys::normalize_access_key(&k).expect("generated keys are valid")
                }
            };
            Config {
                server,
                machine,
                name: machine_name,
                identity: STANDARD.encode(identity.to_bytes()),
                access_key,
                scope: Scope {
                    control: !a.view_only,
                    clipboard: !a.no_clipboard,
                    files: !a.no_files,
                },
            }
        }
        (Some(mut c), None) => {
            if a.server.is_some() || a.name.is_some() {
                return Err(
                    "--server and --name take effect only with --token, which enrols again".into(),
                );
            }
            if let Some(k) = &a.access_key {
                c.access_key = k.clone();
                new_key = Some(k.clone());
            }
            c.scope.control &= !a.view_only;
            c.scope.clipboard &= !a.no_clipboard;
            c.scope.files &= !a.no_files;
            c
        }
        (None, None) => {
            return Err("Farsight is not installed here yet: give --server and --token.".into());
        }
    };

    stop_service()?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let exe = dir.join(EXE);
    copy_self(&exe)?;
    write_config(&dir, &config)?;
    register(&exe, &dir, a.no_cad)?;
    install_service(&exe)?;

    crate::say(if updating {
        "Farsight is updated and running."
    } else {
        "Farsight is installed and running."
    });
    if let Some(name) = name {
        crate::say(&format!("Machine name: {name}"));
    }
    crate::say(&format!("Machine id:   {}", config.machine));
    match new_key {
        Some(k) => crate::say(&format!(
            "Access key:   {k}\n\nStore this access key now, for example in a password manager. \
             Operators need it to connect, and Farsight does not show it again."
        )),
        None => crate::say("The access key is unchanged."),
    }
    Ok(())
}

pub fn uninstall() -> Result<(), String> {
    if !is_elevated() && super::no_console() {
        // Started from Settings, which does not elevate: ask for it.
        return relaunch_elevated("uninstall");
    }
    require_admin("uninstall")?;
    let dir = install_dir()?;
    let had_service = stop_service()?;
    let found = had_service || dir.exists();
    if had_service {
        let mgr = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .map_err(|e| format!("service manager: {e}"))?;
        mgr.open_service(NAME, ServiceAccess::DELETE)
            .and_then(|s| s.delete())
            .map_err(|e| format!("deleting the service: {e}"))?;
    }
    if reg_dword(HKLM, UNINSTALL_KEY, SAS_MARK) == Some(1)
        && reg_dword(HKLM, SAS_POLICY, SAS_VALUE) == Some(1)
    {
        reg_delete_value(HKLM, SAS_POLICY, SAS_VALUE);
    }
    reg_delete_tree(HKLM, EVENT_KEY);
    reg_delete_tree(HKLM, UNINSTALL_KEY);
    let mut later = false;
    for f in FILES {
        later |= remove_or_schedule(&dir.join(f));
    }
    if std::fs::remove_dir(&dir).is_err() && later {
        schedule_delete(&dir);
    }
    if !found {
        crate::say("Farsight is not installed.");
    } else if later {
        crate::say("Farsight is removed. Its program file goes at the next restart.");
    } else {
        crate::say("Farsight is removed.");
    }
    Ok(())
}

pub fn is_elevated() -> bool {
    // SAFETY: valid out pointers; the token handle is closed by `Owned`.
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let token = Owned(token);
        let mut e = TOKEN_ELEVATION::default();
        let mut len = 0;
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some((&raw mut e).cast()),
            size_of_val(&e) as u32,
            &mut len,
        )
        .is_ok()
            && e.TokenIsElevated != 0
    }
}

fn require_admin(what: &str) -> Result<(), String> {
    if is_elevated() {
        return Ok(());
    }
    Err(format!(
        "{what} needs administrator rights. Open Command Prompt or PowerShell with \
         \"Run as administrator\" and run it again."
    ))
}

fn relaunch_elevated(args: &str) -> Result<(), String> {
    use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows::Win32::UI::Shell::*;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let (verb, file, params) = (
        HSTRING::from("runas"),
        HSTRING::from(exe.as_os_str()),
        HSTRING::from(args),
    );
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: the strings outlive the call; the process handle is closed by `Owned`.
    unsafe {
        ShellExecuteExW(&mut info)
            .map_err(|_| "Uninstall needs administrator rights and was cancelled.")?;
        let process = Owned(info.hProcess);
        WaitForSingleObject(process.0, INFINITE);
        let mut code = 1;
        let _ = GetExitCodeProcess(process.0, &mut code);
        // The elevated copy has already shown its own message.
        std::process::exit(code as i32);
    }
}

/// `%ProgramFiles%\Farsight`, from the known folder rather than the environment.
fn install_dir() -> Result<PathBuf, String> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    // SAFETY: the returned string is freed below.
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)
            .map_err(|e| format!("Program Files folder: {e}"))?;
        let dir = p.to_string();
        CoTaskMemFree(Some(p.0 as _));
        Ok(PathBuf::from(dir.map_err(|e| e.to_string())?).join(NAME))
    }
}

fn computer_name() -> Result<String, String> {
    use windows::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    // SAFETY: `len` is the buffer's length in characters.
    unsafe {
        GetComputerNameExW(
            ComputerNameDnsHostname,
            Some(windows::core::PWSTR(buf.as_mut_ptr())),
            &mut len,
        )
    }
    .map_err(|e| format!("computer name: {e}"))?;
    Ok(String::from_utf16_lossy(&buf[..len as usize]))
}

/// Copies the running exe to `target`. A running copy of the old one cannot be
/// overwritten but can be renamed, so that is the fallback.
fn copy_self(target: &Path) -> Result<(), String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let same = |a: &Path, b: &Path| match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
        _ => false,
    };
    if same(&me, target) {
        return Ok(());
    }
    let (new, old) = (target.with_extension("new"), target.with_extension("old"));
    let err = |e: std::io::Error| format!("{}: {e}", target.display());
    remove_or_schedule(&old);
    std::fs::copy(&me, &new).map_err(err)?;
    // The copy carries the download's mark of the web; the installed program should not.
    let mut zone = new.clone().into_os_string();
    zone.push(":Zone.Identifier");
    let _ = std::fs::remove_file(zone);
    if std::fs::rename(&new, target).is_err() {
        std::fs::rename(target, &old).map_err(err)?;
        std::fs::rename(&new, target).map_err(err)?;
        remove_or_schedule(&old);
    }
    Ok(())
}

/// Writes `config.json` with a protected DACL for SYSTEM and Administrators that is set
/// when the file is created, then moves it over the old one in one step.
fn write_config(dir: &Path, config: &Config) -> Result<(), String> {
    let tmp = dir.join("config.json.new");
    let err = |e: &dyn std::fmt::Display| format!("{}: {e}", tmp.display());
    let _ = std::fs::remove_file(&tmp);
    let sd = Sddl::new("D:P(A;;FA;;;SY)(A;;FA;;;BA)")?;
    let sa = sd.attributes();
    // SAFETY: valid name and attributes; the handle is owned by the File.
    let mut file = unsafe {
        let h = CreateFileW(
            &HSTRING::from(tmp.as_os_str()),
            GENERIC_WRITE.0,
            FILE_SHARE_MODE(0),
            Some(&sa),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .map_err(|e| err(&e))?;
        File::from_raw_handle(h.0)
    };
    let json = serde_json::to_vec_pretty(config).expect("Config serialises");
    file.write_all(&json)
        .and_then(|_| file.sync_all())
        .map_err(|e| err(&e))?;
    drop(file);
    std::fs::rename(&tmp, dir.join(CONFIG)).map_err(|e| err(&e))
}

/// The uninstall entry, the event source and the Ctrl+Alt+Del policy.
fn register(exe: &Path, dir: &Path, no_cad: bool) -> Result<(), String> {
    let exe_s = exe.display().to_string();
    let quoted = crate::quote_arg(&exe_s);
    let uninstall = format!("{quoted} uninstall");
    for (name, value) in [
        ("DisplayName", RegValue::Str(NAME)),
        ("DisplayVersion", RegValue::Str(env!("CARGO_PKG_VERSION"))),
        ("Publisher", RegValue::Str(NAME)),
        ("DisplayIcon", RegValue::Str(&quoted)),
        ("InstallLocation", RegValue::Str(&dir.display().to_string())),
        ("UninstallString", RegValue::Str(&uninstall)),
        ("QuietUninstallString", RegValue::Str(&uninstall)),
        ("NoModify", RegValue::Dword(1)),
        ("NoRepair", RegValue::Dword(1)),
    ] {
        reg_set(HKLM, UNINSTALL_KEY, name, value)?;
    }
    // Message 1 in this exe is "%1", so events show their text without a warning.
    reg_set(
        HKLM,
        EVENT_KEY,
        "EventMessageFile",
        RegValue::ExpandStr(&exe_s),
    )?;
    reg_set(HKLM, EVENT_KEY, "TypesSupported", RegValue::Dword(7))?;

    let ours = reg_dword(HKLM, UNINSTALL_KEY, SAS_MARK) == Some(1);
    match (no_cad, reg_dword(HKLM, SAS_POLICY, SAS_VALUE)) {
        (false, None) => {
            reg_set(HKLM, SAS_POLICY, SAS_VALUE, RegValue::Dword(1))?;
            reg_set(HKLM, UNINSTALL_KEY, SAS_MARK, RegValue::Dword(1))?;
            crate::say(
                "Set the machine policy SoftwareSASGeneration to 1, so Farsight can send \
                 Ctrl+Alt+Del. Uninstall removes it again. Use --no-cad to leave it alone.",
            );
        }
        (false, Some(1 | 3)) => {}
        (false, Some(v)) => crate::say(&format!(
            "SoftwareSASGeneration is {v}, set by policy, so Ctrl+Alt+Del from the viewer \
             will not work. Set it to 1 or 3 to allow it."
        )),
        (true, Some(1)) if ours => {
            reg_delete_value(HKLM, SAS_POLICY, SAS_VALUE);
            reg_delete_value(HKLM, UNINSTALL_KEY, SAS_MARK);
        }
        (true, _) => {}
    }
    Ok(())
}

fn install_service(exe: &Path) -> Result<(), String> {
    let e = |what: &'static str| move |err: windows_service::Error| format!("{what}: {err}");
    let mgr = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .map_err(e("service manager"))?;
    // windows-service quotes the path, which has a space in it.
    let info = ServiceInfo {
        name: NAME.into(),
        display_name: NAME.into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.to_path_buf(),
        launch_arguments: vec!["service".into()],
        dependencies: vec![],
        account_name: None,
        account_password: None,
    };
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::START | ServiceAccess::CHANGE_CONFIG;
    let service = match mgr.open_service(NAME, access) {
        Ok(s) => {
            s.change_config(&info).map_err(e("updating the service"))?;
            s
        }
        Err(_) => mgr
            .create_service(&info, access)
            .map_err(e("creating the service"))?,
    };
    service
        .set_description(
            "Lets operators you trust see and control this computer through your Farsight \
             server. A banner shows while a session is active.",
        )
        .map_err(e("service description"))?;
    let restart = |s| ServiceAction {
        action_type: ServiceActionType::Restart,
        delay: Duration::from_secs(s),
    };
    service
        .update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 3600)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![restart(5), restart(30), restart(60)]),
        })
        .map_err(e("service recovery"))?;
    service
        .set_failure_actions_on_non_crash_failures(true)
        .map_err(e("service recovery"))?;
    service
        .start::<&OsStr>(&[])
        .map_err(e("starting the service"))
}

/// Stops the service and waits for it. False if it does not exist.
fn stop_service() -> Result<bool, String> {
    let mgr = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| format!("service manager: {e}"))?;
    let Ok(service) = mgr.open_service(NAME, ServiceAccess::QUERY_STATUS | ServiceAccess::STOP)
    else {
        return Ok(false);
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let _ = service.stop();
    while service
        .query_status()
        .is_ok_and(|s| s.current_state != ServiceState::Stopped)
    {
        if Instant::now() > deadline {
            return Err("the Farsight service did not stop within 30 seconds".into());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(true)
}

/// Deletes `path`, waiting briefly for a process that is still exiting. If it is in use,
/// as the running exe is, deletes it at the next restart and returns true.
fn remove_or_schedule(path: &Path) -> bool {
    for _ in 0..10 {
        match std::fs::remove_file(path) {
            Ok(()) => return false,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
    schedule_delete(path);
    true
}

fn schedule_delete(path: &Path) {
    // SAFETY: valid string; a null target means delete.
    let _ = unsafe {
        MoveFileExW(
            &HSTRING::from(path.as_os_str()),
            PCWSTR::null(),
            MOVEFILE_DELAY_UNTIL_REBOOT,
        )
    };
}

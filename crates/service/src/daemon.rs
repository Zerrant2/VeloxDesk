//! System service / daemon helpers (Windows SCM + Linux systemd) and active-desktop
//! detection (interactive desktop vs UAC / Winlogon secure desktop).

use std::fmt;
use std::path::Path;

use tokio::sync::watch;
#[cfg(not(windows))]
use veloxdesk_core_traits::CoreError;
use veloxdesk_core_traits::Result;

/// Service name registered with Windows SCM / Linux systemd.
pub const SERVICE_NAME: &str = "VeloxDesk";

/// Current installation/runtime status of the host system service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceStatus {
    NotInstalled,
    Stopped,
    Running,
    Unknown(String),
}

impl fmt::Display for ServiceStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInstalled => write!(f, "not installed"),
            Self::Stopped => write!(f, "stopped"),
            Self::Running => write!(f, "running"),
            Self::Unknown(s) => write!(f, "unknown ({s})"),
        }
    }
}

/// Active input desktop classification (used to detect UAC / lock screen / secure desktop).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopKind {
    /// Normal interactive user desktop (e.g. `"Default"` on Windows, X11/Wayland on Linux).
    Interactive(String),
    /// Elevated/secure desktop (Windows `"Winlogon"` UAC prompt or lock screen).
    SecureDesktop(String),
    /// Could not determine the active desktop.
    Unknown,
}

impl fmt::Display for DesktopKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Interactive(name) => write!(f, "Interactive({name})"),
            Self::SecureDesktop(name) => write!(f, "SecureDesktop({name})"),
            Self::Unknown => write!(f, "Unknown"),
        }
    }
}

/// Detect whether the current input desktop is an interactive desktop or a secure (UAC/Winlogon) desktop.
pub fn detect_desktop() -> DesktopKind {
    #[cfg(windows)]
    {
        detect_desktop_windows()
    }
    #[cfg(not(windows))]
    {
        if let Ok(d) = std::env::var("WAYLAND_DISPLAY")
            && !d.is_empty()
        {
            return DesktopKind::Interactive(format!("wayland:{d}"));
        }
        if let Ok(d) = std::env::var("DISPLAY")
            && !d.is_empty()
        {
            return DesktopKind::Interactive(format!("x11:{d}"));
        }
        DesktopKind::Unknown
    }
}

#[cfg(windows)]
fn detect_desktop_windows() -> DesktopKind {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, GetLastError};
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_READOBJECTS, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
    };

    // SAFETY: OpenInputDesktop/GetUserObjectInformationW/CloseDesktop on stack UTF-16 buffer.
    unsafe {
        let hdesk = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if hdesk.is_null() {
            if GetLastError() == ERROR_ACCESS_DENIED {
                return DesktopKind::SecureDesktop("Winlogon".into());
            }
            return DesktopKind::Unknown;
        }
        let mut buf = [0u16; 128];
        let mut needed = 0u32;
        let ok = GetUserObjectInformationW(
            hdesk,
            UOI_NAME,
            buf.as_mut_ptr().cast::<c_void>(),
            (buf.len() * 2) as u32,
            &raw mut needed,
        );
        let _ = CloseDesktop(hdesk);
        if ok == 0 {
            return DesktopKind::Unknown;
        }
        let words = ((needed as usize) / 2).min(buf.len());
        let len = buf[..words].iter().position(|&c| c == 0).unwrap_or(words);
        let name = String::from_utf16_lossy(&buf[..len]);
        if name.eq_ignore_ascii_case("winlogon") || name.eq_ignore_ascii_case("screensaver") {
            DesktopKind::SecureDesktop(name)
        } else {
            DesktopKind::Interactive(name)
        }
    }
}

/// Generate a Linux `systemd` service unit file for running VeloxDesk as a background host daemon.
pub fn systemd_unit(bin_path: &Path, extra_args: &[String]) -> String {
    let mut exec = format!("\"{}\" --host", bin_path.display());
    for a in extra_args {
        exec.push(' ');
        exec.push_str(a);
    }
    format!(
        "[Unit]\n\
         Description=VeloxDesk Remote Desktop Host Service\n\
         After=network-online.target graphical.target\n\
         Wants=network-online.target\n\n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec}\n\
         Restart=on-failure\n\
         RestartSec=3\n\n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    )
}

pub(crate) fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| matches!(c, ' ' | '\t' | '"')) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Build the Windows SCM `binPath` command line for `veloxdesk --host --service-run ...`.
pub fn windows_service_command_line(bin_path: &Path, extra_args: &[String]) -> String {
    let mut cmd = format!("\"{}\" --host --service-run", bin_path.display());
    for a in extra_args {
        cmd.push(' ');
        cmd.push_str(&quote_windows_arg(a));
    }
    cmd
}

/// Install or update VeloxDesk as an OS system service and start it.
pub fn install_service(bin_path: &Path, extra_args: &[String]) -> Result<String> {
    #[cfg(windows)]
    {
        win_scm::install_service(bin_path, extra_args)
    }
    #[cfg(target_os = "linux")]
    {
        let unit = systemd_unit(bin_path, extra_args);
        let path = Path::new("/etc/systemd/system/veloxdesk.service");
        std::fs::write(path, unit).map_err(|e| {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                CoreError::AccessDenied("writing /etc/systemd/system/veloxdesk.service requires root".into())
            } else {
                CoreError::Io(e)
            }
        })?;
        Ok(format!("installed {}", path.display()))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (bin_path, extra_args);
        Err(CoreError::unsupported("service installation is not implemented on this OS"))
    }
}

/// Start the installed VeloxDesk system service.
pub fn start_service() -> Result<String> {
    #[cfg(windows)]
    {
        win_scm::start_service()
    }
    #[cfg(target_os = "linux")]
    {
        let out = std::process::Command::new("systemctl")
            .args(["start", "veloxdesk.service"])
            .output()
            .map_err(CoreError::Io)?;
        if out.status.success() {
            Ok("started veloxdesk.service".into())
        } else {
            let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(CoreError::platform(format!("systemctl start failed: {detail}")))
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Err(CoreError::unsupported("service start is not implemented on this OS"))
    }
}

/// Stop the installed VeloxDesk system service.
pub fn stop_service() -> Result<String> {
    #[cfg(windows)]
    {
        win_scm::stop_service()
    }
    #[cfg(target_os = "linux")]
    {
        let out = std::process::Command::new("systemctl")
            .args(["stop", "veloxdesk.service"])
            .output()
            .map_err(CoreError::Io)?;
        if out.status.success() {
            Ok("stopped veloxdesk.service".into())
        } else {
            let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(CoreError::platform(format!("systemctl stop failed: {detail}")))
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Err(CoreError::unsupported("service stop is not implemented on this OS"))
    }
}

/// Uninstall the VeloxDesk system service.
pub fn uninstall_service() -> Result<String> {
    #[cfg(windows)]
    {
        win_scm::uninstall_service()
    }
    #[cfg(target_os = "linux")]
    {
        let path = Path::new("/etc/systemd/system/veloxdesk.service");
        match std::fs::remove_file(path) {
            Ok(()) => Ok(format!("removed {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok("service not installed".into()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                Err(CoreError::AccessDenied("removing systemd unit requires root".into()))
            }
            Err(e) => Err(CoreError::Io(e)),
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Err(CoreError::unsupported("service uninstallation is not implemented on this OS"))
    }
}

/// Query the OS service manager for VeloxDesk's current status.
pub fn service_status() -> Result<ServiceStatus> {
    #[cfg(windows)]
    {
        win_scm::query_service_status()
    }
    #[cfg(target_os = "linux")]
    {
        if !Path::new("/etc/systemd/system/veloxdesk.service").exists() {
            return Ok(ServiceStatus::NotInstalled);
        }
        let out = std::process::Command::new("systemctl")
            .args(["is-active", "veloxdesk.service"])
            .output();
        match out {
            Ok(o) => {
                let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                match s.as_str() {
                    "active" => Ok(ServiceStatus::Running),
                    "inactive" | "failed" => Ok(ServiceStatus::Stopped),
                    other => Ok(ServiceStatus::Unknown(other.to_string())),
                }
            }
            Err(_) => Ok(ServiceStatus::Unknown("systemctl unavailable".into())),
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Ok(ServiceStatus::NotInstalled)
    }
}

/// Await until a shutdown signal transitions to `true` (or its sender is dropped).
pub async fn wait_for_shutdown(mut rx: watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

/// Run a host entry point under the OS service manager (Windows SCM) when launched by
/// `services.msc` / `sc start`, or transparently in the foreground console (stopping cleanly
/// on Ctrl+C) when launched interactively from a terminal.
///
/// `run_fn` receives a [`watch::Receiver<bool>`] shutdown signal that becomes `true` when
/// Windows SCM delivers `SERVICE_CONTROL_STOP` / `SERVICE_CONTROL_SHUTDOWN` or when the user
/// presses Ctrl+C in foreground console mode.
pub fn run_service_or_console<F>(run_fn: F) -> Result<()>
where
    F: FnOnce(watch::Receiver<bool>) -> Result<()> + Send + 'static,
{
    #[cfg(windows)]
    {
        win_scm::run_service_or_console(run_fn)
    }
    #[cfg(not(windows))]
    {
        let (_stop_tx, stop_rx) = watch::channel(false);
        run_fn(stop_rx)
    }
}

/// Return the Windows Terminal Services session ID of the current process (`Some(0)` in SCM Session 0),
/// or `None` on non-Windows platforms.
pub fn current_process_session_id() -> Option<u32> {
    #[cfg(windows)]
    {
        win_scm::current_process_session_id()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Supervise an interactive user-session worker (`winsta0\default`) from a Windows Session-0
/// `LocalSystem` service, respawning on crash or active console session switch until `stop_rx` signals `true`.
pub fn supervise_session0_worker(exe_path: &Path, child_args: &[String], stop_rx: watch::Receiver<bool>) -> Result<()> {
    #[cfg(windows)]
    {
        win_scm::supervise_session0_worker(exe_path, child_args, stop_rx)
    }
    #[cfg(not(windows))]
    {
        let _ = (exe_path, child_args, stop_rx);
        Err(CoreError::unsupported("Session-0 worker supervision is only supported on Windows"))
    }
}

#[cfg(windows)]
mod win_scm {
    use std::ffi::c_void;
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::ptr;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use tokio::sync::watch;
    use veloxdesk_core_traits::{CoreError, Result};
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_CALL_NOT_IMPLEMENTED, ERROR_FAILED_SERVICE_CONTROLLER_CONNECT,
        ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_NOT_ACTIVE, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, LUID, NO_ERROR, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, DuplicateTokenEx, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        SecurityImpersonation, SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_PRIVILEGES,
        TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_PRIVILEGES, TOKEN_QUERY, TokenPrimary,
        TokenSessionId, TokenUIAccess,
    };
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_SHUTDOWN_EVENT, SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId};
    use windows_sys::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, RegisterServiceCtrlHandlerExW,
        SC_HANDLE, SC_MANAGER_CONNECT, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
        SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_PAUSED, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
        SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING, SERVICE_STOPPED,
        SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, GetCurrentProcess, GetCurrentProcessId,
        OpenProcess, OpenProcessToken, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
        TerminateProcess, WaitForSingleObject,
    };

    use super::{SERVICE_NAME, ServiceStatus, quote_windows_arg, windows_service_command_line};

    type ServiceTask = Box<dyn FnOnce(watch::Receiver<bool>) -> Result<()> + Send + 'static>;

    struct ScmSlot {
        run_fn: Option<ServiceTask>,
        stop_tx: Option<watch::Sender<bool>>,
        stop_rx: Option<watch::Receiver<bool>>,
        status_handle: usize,
        result: Option<Result<()>>,
    }

    static SCM_STATE: Mutex<Option<ScmSlot>> = Mutex::new(None);
    static CONSOLE_STOP: Mutex<Option<watch::Sender<bool>>> = Mutex::new(None);

    fn wide_service_name() -> Vec<u16> {
        SERVICE_NAME.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn report_status(handle: SERVICE_STATUS_HANDLE, state: u32, win32_exit_code: u32, wait_hint: u32) {
        if handle.is_null() {
            return;
        }
        let controls_accepted = if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: controls_accepted,
            dwWin32ExitCode: win32_exit_code,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: u32::from(matches!(state, SERVICE_START_PENDING | SERVICE_STOP_PENDING)),
            dwWaitHint: wait_hint,
        };
        // SAFETY: `handle` is a valid SERVICE_STATUS_HANDLE returned by RegisterServiceCtrlHandlerExW.
        unsafe {
            let _ = SetServiceStatus(handle, &raw const status);
        }
    }

    unsafe extern "system" fn service_ctrl_handler(
        control: u32,
        _event_type: u32,
        _event_data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                let (handle, stop_tx) = {
                    let g = SCM_STATE.lock().unwrap_or_else(|e| e.into_inner());
                    match g.as_ref() {
                        Some(slot) => (slot.status_handle as SERVICE_STATUS_HANDLE, slot.stop_tx.clone()),
                        None => (ptr::null_mut(), None),
                    }
                };
                report_status(handle, SERVICE_STOP_PENDING, NO_ERROR, 5_000);
                if let Some(tx) = stop_tx {
                    let _ = tx.send(true);
                }
                NO_ERROR
            }
            SERVICE_CONTROL_INTERROGATE => NO_ERROR,
            _ => ERROR_CALL_NOT_IMPLEMENTED,
        }
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
        let name = wide_service_name();
        // SAFETY: `name` is NUL-terminated UTF-16; `service_ctrl_handler` matches LPHANDLER_FUNCTION_EX.
        let handle = unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(service_ctrl_handler), ptr::null()) };
        if handle.is_null() {
            let err = unsafe { GetLastError() };
            let mut g = SCM_STATE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = g.as_mut() {
                slot.result = Some(Err(CoreError::platform(format!(
                    "RegisterServiceCtrlHandlerExW failed (Win32 error {err})"
                ))));
            }
            return;
        }

        let (run_fn, stop_rx) = {
            let mut g = SCM_STATE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = g.as_mut() {
                slot.status_handle = handle as usize;
                (slot.run_fn.take(), slot.stop_rx.take())
            } else {
                (None, None)
            }
        };

        report_status(handle, SERVICE_START_PENDING, NO_ERROR, 5_000);
        report_status(handle, SERVICE_RUNNING, NO_ERROR, 0);

        let res = match (run_fn, stop_rx) {
            (Some(f), Some(rx)) => f(rx),
            _ => Err(CoreError::platform("Windows SCM service_main invoked without a task")),
        };
        let exit_code = if res.is_ok() { NO_ERROR } else { 1 };

        {
            let mut g = SCM_STATE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = g.as_mut() {
                slot.result = Some(res);
                slot.status_handle = 0;
            }
        }
        report_status(handle, SERVICE_STOPPED, exit_code, 0);
    }

    unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> i32 {
        match ctrl_type {
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_SHUTDOWN_EVENT => {
                let tx = CONSOLE_STOP.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if let Some(tx) = tx {
                    let _ = tx.send(true);
                    return 1;
                }
                0
            }
            _ => 0,
        }
    }

    struct ConsoleHandlerGuard;

    impl ConsoleHandlerGuard {
        fn install(stop_tx: watch::Sender<bool>) -> Self {
            *CONSOLE_STOP.lock().unwrap_or_else(|e| e.into_inner()) = Some(stop_tx);
            // SAFETY: `console_ctrl_handler` matches PHANDLER_ROUTINE; removed on Drop.
            unsafe {
                let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
            }
            Self
        }
    }

    impl Drop for ConsoleHandlerGuard {
        fn drop(&mut self) {
            // SAFETY: unregisters the previously registered handler.
            unsafe {
                let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), 0);
            }
            *CONSOLE_STOP.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    pub(super) fn run_service_or_console<F>(run_fn: F) -> Result<()>
    where
        F: FnOnce(watch::Receiver<bool>) -> Result<()> + Send + 'static,
    {
        let (stop_tx, stop_rx) = watch::channel(false);
        {
            let mut g = SCM_STATE.lock().unwrap_or_else(|e| e.into_inner());
            if g.is_some() {
                return Err(CoreError::invalid("run_service_or_console is already active in this process"));
            }
            *g = Some(ScmSlot {
                run_fn: Some(Box::new(run_fn)),
                stop_tx: Some(stop_tx),
                stop_rx: Some(stop_rx),
                status_handle: 0,
                result: None,
            });
        }

        let mut name = wide_service_name();
        let table = [
            SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(service_main) },
            SERVICE_TABLE_ENTRYW { lpServiceName: ptr::null_mut(), lpServiceProc: None },
        ];

        // SAFETY: `table` is properly null-terminated and `name` outlives the blocking call.
        let started = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
        if started != 0 {
            let slot = SCM_STATE.lock().unwrap_or_else(|e| e.into_inner()).take();
            return slot.and_then(|s| s.result).unwrap_or(Ok(()));
        }

        let err = unsafe { GetLastError() };
        let slot = SCM_STATE.lock().unwrap_or_else(|e| e.into_inner()).take();
        if err == ERROR_FAILED_SERVICE_CONTROLLER_CONNECT {
            let Some(mut slot) = slot else {
                return Err(CoreError::platform("SCM fallback missing task slot"));
            };
            let (Some(f), Some(tx), Some(rx)) = (slot.run_fn.take(), slot.stop_tx.take(), slot.stop_rx.take()) else {
                return Err(CoreError::platform("SCM fallback task already consumed"));
            };
            tracing::debug!("not launched by Windows SCM; running in foreground console mode");
            let _guard = ConsoleHandlerGuard::install(tx);
            return f(rx);
        }

        Err(CoreError::platform(format!("StartServiceCtrlDispatcherW failed (Win32 error {err})")))
    }

    struct ScHandleGuard(SC_HANDLE);

    impl Drop for ScHandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was returned by OpenSCManagerW or OpenServiceW.
                unsafe {
                    let _ = CloseServiceHandle(self.0);
                }
            }
        }
    }

    pub(super) fn query_service_status() -> Result<ServiceStatus> {
        // SAFETY: Win32 SCM read-only status query with RAII handle cleanup.
        unsafe {
            let scm = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
            if scm.is_null() {
                let err = GetLastError();
                if err == ERROR_ACCESS_DENIED {
                    return Err(CoreError::AccessDenied("OpenSCManagerW access denied".into()));
                }
                return Err(CoreError::platform(format!("OpenSCManagerW failed (Win32 error {err})")));
            }
            let _scm_guard = ScHandleGuard(scm);

            let name = wide_service_name();
            let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_QUERY_STATUS);
            if svc.is_null() {
                let err = GetLastError();
                if err == ERROR_SERVICE_DOES_NOT_EXIST {
                    return Ok(ServiceStatus::NotInstalled);
                }
                return Ok(ServiceStatus::Unknown(format!("OpenServiceW error {err}")));
            }
            let _svc_guard = ScHandleGuard(svc);

            let mut status: SERVICE_STATUS = std::mem::zeroed();
            if QueryServiceStatus(svc, &raw mut status) == 0 {
                let err = GetLastError();
                return Ok(ServiceStatus::Unknown(format!("QueryServiceStatus error {err}")));
            }
            Ok(match status.dwCurrentState {
                SERVICE_RUNNING => ServiceStatus::Running,
                SERVICE_STOPPED => ServiceStatus::Stopped,
                SERVICE_START_PENDING => ServiceStatus::Unknown("start_pending".into()),
                SERVICE_STOP_PENDING => ServiceStatus::Unknown("stop_pending".into()),
                SERVICE_PAUSED => ServiceStatus::Unknown("paused".into()),
                other => ServiceStatus::Unknown(format!("state {other}")),
            })
        }
    }

    fn run_sc(args: &[&str]) -> Result<std::process::Output> {
        std::process::Command::new("sc.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .args(args)
            .output()
            .map_err(CoreError::Io)
    }

    fn sc_output_text(out: &std::process::Output) -> String {
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if !stdout.is_empty() && !stderr.is_empty() {
            format!("{stdout} | {stderr}")
        } else if !stdout.is_empty() {
            stdout
        } else {
            stderr
        }
    }

    fn is_access_denied(out: &std::process::Output, text: &str) -> bool {
        out.status.code() == Some(ERROR_ACCESS_DENIED as i32) || text.contains("Access is denied")
    }

    fn wait_for_service_state(target_running: bool, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            match query_service_status() {
                Ok(ServiceStatus::Running) if target_running => break,
                Ok(ServiceStatus::Stopped | ServiceStatus::NotInstalled) if !target_running => break,
                _ => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    }

    pub(super) fn start_service() -> Result<String> {
        let out = run_sc(&["start", SERVICE_NAME])?;
        let msg = sc_output_text(&out);
        if out.status.success() || out.status.code() == Some(ERROR_SERVICE_ALREADY_RUNNING as i32) {
            wait_for_service_state(true, Duration::from_millis(1500));
            Ok(msg)
        } else if is_access_denied(&out, &msg) {
            Err(CoreError::AccessDenied("starting Windows service requires Administrator privileges".into()))
        } else {
            Err(CoreError::platform(format!("sc start failed (code {:?}): {msg}", out.status.code())))
        }
    }

    pub(super) fn stop_service() -> Result<String> {
        let out = run_sc(&["stop", SERVICE_NAME])?;
        let msg = sc_output_text(&out);
        if out.status.success()
            || out.status.code() == Some(ERROR_SERVICE_NOT_ACTIVE as i32)
            || out.status.code() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32)
        {
            Ok(msg)
        } else if is_access_denied(&out, &msg) {
            Err(CoreError::AccessDenied("stopping Windows service requires Administrator privileges".into()))
        } else {
            Err(CoreError::platform(format!("sc stop failed (code {:?}): {msg}", out.status.code())))
        }
    }

    pub(super) fn install_service(bin_path: &Path, extra_args: &[String]) -> Result<String> {
        let bin_cmd = windows_service_command_line(bin_path, extra_args);
        let exists = !matches!(query_service_status()?, ServiceStatus::NotInstalled);
        let out = if exists {
            let _ = stop_service();
            wait_for_service_state(false, Duration::from_secs(2));
            run_sc(&[
                "config",
                SERVICE_NAME,
                "binPath=",
                &bin_cmd,
                "start=",
                "auto",
                "DisplayName=",
                "VeloxDesk Host Service",
            ])?
        } else {
            run_sc(&[
                "create",
                SERVICE_NAME,
                "binPath=",
                &bin_cmd,
                "start=",
                "auto",
                "DisplayName=",
                "VeloxDesk Host Service",
            ])?
        };
        let msg = sc_output_text(&out);
        if !out.status.success() {
            if is_access_denied(&out, &msg) {
                return Err(CoreError::AccessDenied(
                    "installing Windows service requires Administrator privileges".into(),
                ));
            }
            let verb = if exists { "config" } else { "create" };
            return Err(CoreError::platform(format!("sc {verb} failed (code {:?}): {msg}", out.status.code())));
        }

        let fail_out = run_sc(&[
            "failure",
            SERVICE_NAME,
            "reset=",
            "60",
            "actions=",
            "restart/3000/restart/3000/restart/5000",
        ])?;
        if !fail_out.status.success() {
            let fail_msg = sc_output_text(&fail_out);
            if is_access_denied(&fail_out, &fail_msg) {
                return Err(CoreError::AccessDenied(
                    "configuring Windows service recovery requires Administrator privileges".into(),
                ));
            }
            tracing::warn!("sc failure configuration returned {:?}: {fail_msg}", fail_out.status.code());
        }

        let start_msg = start_service()?;
        Ok(if msg.is_empty() { start_msg } else { msg })
    }

    pub(super) fn uninstall_service() -> Result<String> {
        let _ = stop_service();
        wait_for_service_state(false, Duration::from_secs(2));
        let out = run_sc(&["delete", SERVICE_NAME])?;
        let msg = sc_output_text(&out);
        if out.status.success() {
            Ok(msg)
        } else if out.status.code() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) {
            Ok("service already uninstalled".into())
        } else if is_access_denied(&out, &msg) {
            Err(CoreError::AccessDenied("uninstalling Windows service requires Administrator privileges".into()))
        } else {
            Err(CoreError::platform(format!("sc delete failed (code {:?}): {msg}", out.status.code())))
        }
    }

    pub(super) fn current_process_session_id() -> Option<u32> {
        let mut session_id = 0u32;
        // SAFETY: `GetCurrentProcessId` + `ProcessIdToSessionId` write to stack `session_id`.
        let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &raw mut session_id) };
        if ok != 0 { Some(session_id) } else { None }
    }

    pub(super) struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: `self.0` is an owned Win32 kernel handle.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    pub(super) fn open_winlogon_token_in_session(session_id: u32, access: u32) -> Option<HandleGuard> {
        const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
        // SAFETY: Snapshot enumeration and process/token handles are closed via HandleGuard.
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap.is_null() || snap == INVALID_HANDLE_VALUE {
                return None;
            }
            let _snap_guard = HandleGuard(snap);

            let mut pe: PROCESSENTRY32W = std::mem::zeroed();
            pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snap, &raw mut pe) == 0 {
                return None;
            }
            loop {
                let mut pid_session = 0u32;
                if ProcessIdToSessionId(pe.th32ProcessID, &raw mut pid_session) != 0 && pid_session == session_id {
                    let exe_len = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
                    let exe_name = String::from_utf16_lossy(&pe.szExeFile[..exe_len]);
                    if exe_name.eq_ignore_ascii_case("winlogon.exe") {
                        let mut proc_h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pe.th32ProcessID);
                        if proc_h.is_null() {
                            proc_h = OpenProcess(MAXIMUM_ALLOWED, 0, pe.th32ProcessID);
                        }
                        if !proc_h.is_null() {
                            let _proc_guard = HandleGuard(proc_h);
                            let mut tok: HANDLE = ptr::null_mut();
                            if OpenProcessToken(proc_h, access, &raw mut tok) != 0 && !tok.is_null() {
                                return Some(HandleGuard(tok));
                            }
                        }
                    }
                }
                if Process32NextW(snap, &raw mut pe) == 0 {
                    break;
                }
            }
            None
        }
    }

    fn enable_token_privileges(token: HANDLE) {
        const PRIVS: &[&str] = &[
            "SeTcbPrivilege",
            "SeAssignPrimaryTokenPrivilege",
            "SeIncreaseQuotaPrivilege",
            "SeDebugPrivilege",
        ];
        for name in PRIVS {
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            // SAFETY: Best-effort privilege lookup + token adjustment on valid `token`.
            unsafe {
                let mut luid = LUID { LowPart: 0, HighPart: 0 };
                if LookupPrivilegeValueW(ptr::null(), wide.as_ptr(), &raw mut luid) != 0 {
                    let tp = TOKEN_PRIVILEGES {
                        PrivilegeCount: 1,
                        Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
                    };
                    let _ = AdjustTokenPrivileges(token, 0, &raw const tp, 0, ptr::null_mut(), ptr::null_mut());
                }
            }
        }
    }

    fn sleep_interruptible(stop_rx: &watch::Receiver<bool>, total: Duration) -> bool {
        let deadline = Instant::now() + total;
        while Instant::now() < deadline {
            if *stop_rx.borrow() {
                return true;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(rem.min(Duration::from_millis(50)));
        }
        *stop_rx.borrow()
    }

    fn build_worker_command_line(exe_path: &Path, child_args: &[String]) -> Vec<u16> {
        let mut cmd = format!("\"{}\"", exe_path.display());
        for arg in child_args {
            cmd.push(' ');
            cmd.push_str(&quote_windows_arg(arg));
        }
        cmd.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn spawn_worker_in_session(exe_path: &Path, child_args: &[String], active_session_id: u32) -> Result<HandleGuard> {
        const TOKEN_ACCESS: u32 = TOKEN_DUPLICATE
            | TOKEN_ASSIGN_PRIMARY
            | TOKEN_QUERY
            | TOKEN_ADJUST_DEFAULT
            | TOKEN_ADJUST_SESSIONID
            | TOKEN_ADJUST_PRIVILEGES;

        // SAFETY: Duplicates winlogon.exe (or current LocalSystem) token into a primary token with
        // `TokenSessionId` + `TokenUIAccess` and spawns `exe_path` with RAII handle cleanup on all paths.
        unsafe {
            let src_tok_guard = match open_winlogon_token_in_session(active_session_id, TOKEN_ACCESS) {
                Some(tok) => tok,
                None => {
                    let mut proc_tok: HANDLE = ptr::null_mut();
                    if OpenProcessToken(GetCurrentProcess(), TOKEN_ACCESS, &raw mut proc_tok) == 0 {
                        let err = GetLastError();
                        return Err(CoreError::platform(format!("OpenProcessToken failed (Win32 error {err})")));
                    }
                    HandleGuard(proc_tok)
                }
            };

            let mut primary_tok: HANDLE = ptr::null_mut();
            if DuplicateTokenEx(
                src_tok_guard.0,
                TOKEN_ACCESS,
                ptr::null(),
                SecurityImpersonation,
                TokenPrimary,
                &raw mut primary_tok,
            ) == 0
            {
                let err = GetLastError();
                return Err(CoreError::platform(format!("DuplicateTokenEx failed (Win32 error {err})")));
            }
            let _primary_tok_guard = HandleGuard(primary_tok);

            if SetTokenInformation(
                primary_tok,
                TokenSessionId,
                (&raw const active_session_id).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            ) == 0
            {
                let err = GetLastError();
                return Err(CoreError::platform(format!("SetTokenInformation(TokenSessionId) failed (Win32 error {err})")));
            }

            let ui_access: u32 = 1;
            let _ = SetTokenInformation(
                primary_tok,
                TokenUIAccess,
                (&raw const ui_access).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
            enable_token_privileges(primary_tok);

            let exe_wide: Vec<u16> = exe_path.as_os_str().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
            for desktop in ["winsta0\\default", "winsta0\\winlogon"] {
                let mut cmd_wide = build_worker_command_line(exe_path, child_args);
                let mut desktop_wide: Vec<u16> = desktop.encode_utf16().chain(std::iter::once(0)).collect();
                let mut si: STARTUPINFOW = std::mem::zeroed();
                si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
                si.lpDesktop = desktop_wide.as_mut_ptr();
                let mut pi: PROCESS_INFORMATION = std::mem::zeroed();

                let created = CreateProcessAsUserW(
                    primary_tok,
                    exe_wide.as_ptr(),
                    cmd_wide.as_mut_ptr(),
                    ptr::null(),
                    ptr::null(),
                    0,
                    CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                    ptr::null(),
                    ptr::null(),
                    &raw const si,
                    &raw mut pi,
                );
                if created != 0 {
                    let _thread_guard = HandleGuard(pi.hThread);
                    return Ok(HandleGuard(pi.hProcess));
                }
            }
            let err = GetLastError();
            Err(CoreError::platform(format!("CreateProcessAsUserW failed (Win32 error {err})")))
        }
    }

    pub(super) fn supervise_session0_worker(
        exe_path: &Path,
        child_args: &[String],
        stop_rx: watch::Receiver<bool>,
    ) -> Result<()> {
        while !*stop_rx.borrow() {
            // SAFETY: WTSGetActiveConsoleSessionId takes no arguments.
            let active_session = unsafe { WTSGetActiveConsoleSessionId() };
            if active_session == 0 || active_session == 0xFFFF_FFFF {
                if sleep_interruptible(&stop_rx, Duration::from_secs(1)) {
                    break;
                }
                continue;
            }

            let child_proc = match spawn_worker_in_session(exe_path, child_args, active_session) {
                Ok(proc_guard) => proc_guard,
                Err(err) => {
                    tracing::warn!("Session-0 worker spawn in session {active_session} failed: {err}");
                    if sleep_interruptible(&stop_rx, Duration::from_secs(2)) {
                        break;
                    }
                    continue;
                }
            };

            loop {
                // SAFETY: `child_proc.0` is a valid process handle owned by `HandleGuard`.
                let wait_rc = unsafe { WaitForSingleObject(child_proc.0, 400) };
                if *stop_rx.borrow() {
                    if wait_rc != WAIT_OBJECT_0 {
                        // SAFETY: Terminates and waits up to 2s for supervised child before RAII CloseHandle.
                        unsafe {
                            let _ = TerminateProcess(child_proc.0, 0);
                            let _ = WaitForSingleObject(child_proc.0, 2_000);
                        }
                    }
                    drop(child_proc);
                    return Ok(());
                }

                if wait_rc == WAIT_OBJECT_0 {
                    drop(child_proc);
                    tracing::info!("Session-0 supervised worker exited; respawning after 2s");
                    if sleep_interruptible(&stop_rx, Duration::from_secs(2)) {
                        return Ok(());
                    }
                    break;
                }

                // SAFETY: WTSGetActiveConsoleSessionId takes no arguments.
                let now_session = unsafe { WTSGetActiveConsoleSessionId() };
                if now_session != active_session && now_session != 0 && now_session != 0xFFFF_FFFF {
                    tracing::info!(
                        "Active console session changed ({active_session} -> {now_session}); restarting worker"
                    );
                    // SAFETY: Terminates stale-session worker and waits up to 2s before RAII CloseHandle.
                    unsafe {
                        let _ = TerminateProcess(child_proc.0, 0);
                        let _ = WaitForSingleObject(child_proc.0, 2_000);
                    }
                    drop(child_proc);
                    break;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_and_unit_generation() {
        let d = detect_desktop();
        assert!(!d.to_string().is_empty());

        let unit = systemd_unit(Path::new("/usr/local/bin/veloxdesk"), &["--portable".into()]);
        assert!(unit.contains("ExecStart=\"/usr/local/bin/veloxdesk\" --host --portable"));
        assert!(unit.contains("Restart=on-failure"));

        let win_cmd = windows_service_command_line(Path::new(r"C:\Program Files\VeloxDesk\veloxdesk.exe"), &[]);
        assert_eq!(win_cmd, r#""C:\Program Files\VeloxDesk\veloxdesk.exe" --host --service-run"#);
    }

    #[test]
    fn windows_service_command_line_quotes_data_dir_with_spaces() {
        let extra = vec![
            "--data-dir".to_string(),
            r"C:\Users\Foo Bar\AppData\Roaming\VeloxDesk".to_string(),
        ];
        let cmd = windows_service_command_line(Path::new(r"C:\Program Files\VeloxDesk\veloxdesk.exe"), &extra);
        assert_eq!(
            cmd,
            r#""C:\Program Files\VeloxDesk\veloxdesk.exe" --host --service-run --data-dir "C:\Users\Foo Bar\AppData\Roaming\VeloxDesk""#
        );

        let trailing_slash = vec!["--data-dir".to_string(), r"C:\Users\Foo Bar\".to_string()];
        let cmd_slash =
            windows_service_command_line(Path::new(r"C:\VeloxDesk\veloxdesk.exe"), &trailing_slash);
        assert_eq!(
            cmd_slash,
            r#""C:\VeloxDesk\veloxdesk.exe" --host --service-run --data-dir "C:\Users\Foo Bar\\""#
        );
    }

    #[test]
    fn service_status_and_session_id_query_cleanly() {
        let st = service_status().expect("service_status via Win32 SCM should succeed");
        assert!(
            matches!(
                st,
                ServiceStatus::NotInstalled
                    | ServiceStatus::Stopped
                    | ServiceStatus::Running
                    | ServiceStatus::Unknown(_)
            ),
            "unexpected status: {st:?}"
        );
        assert!(!st.to_string().is_empty());

        let sid = current_process_session_id();
        #[cfg(windows)]
        assert!(sid.is_some(), "current_process_session_id must return Some(id) on Windows");
        #[cfg(not(windows))]
        assert!(sid.is_none(), "current_process_session_id must return None on non-Windows");

        let (_tx, rx) = watch::channel(true);
        #[cfg(windows)]
        supervise_session0_worker(Path::new(r"C:\VeloxDesk\veloxdesk.exe"), &[], rx)
            .expect("pre-stopped supervise_session0_worker should exit immediately");
        #[cfg(not(windows))]
        assert!(supervise_session0_worker(Path::new("/usr/bin/veloxdesk"), &[], rx).is_err());
    }

    #[test]
    fn run_service_or_console_falls_back_in_console() {
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran_c = ran.clone();
        run_service_or_console(move |shutdown_rx| {
            assert!(!*shutdown_rx.borrow(), "shutdown signal should start false");
            ran_c.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })
        .expect("console fallback should succeed");
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[cfg(windows)]
    #[test]
    fn winlogon_token_probe_cleans_up_snapshot_handles() {
        // Non-existent session must walk the full ToolHelp process list and return None cleanly.
        assert!(win_scm::open_winlogon_token_in_session(0xFFFF_FFFE, 0x0008).is_none());
        // Current session probe may return Some(token) when elevated or None when unprivileged, never panicking.
        if let Some(sid) = current_process_session_id() {
            let _ = win_scm::open_winlogon_token_in_session(sid, 0x0008);
        }
    }
}

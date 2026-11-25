//! Silent background helpers (v0.7.0):
//! - Single-instance Win32 mutex + auto-reset wakeup event (`Local\VeloxDeskGuiMutex`)
//! - User-login tray autostart (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`)
//! - 1-click UAC Windows Service management (`ShellExecuteExW` `"runas"`, `SW_HIDE`)

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use veloxdesk_render::winit::event_loop::EventLoopProxy;
use veloxdesk_ui::HostServiceUiStatus;

use crate::app::UserEvent;

static SERVICE_OP_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// High-level Windows Service management operation triggered from Settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceManageOp {
    Install {
        data_dir: PathBuf,
        portable: bool,
        rendezvous: Option<String>,
    },
    Start,
    Restart {
        data_dir: PathBuf,
        portable: bool,
        rendezvous: Option<String>,
    },
    Uninstall,
}

/// Asynchronous service status / UAC management events delivered to `App`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceManageEvent {
    Refreshed {
        status: HostServiceUiStatus,
        active_otp: Option<String>,
        active_sessions: usize,
    },
    WaitingForUac,
    Completed {
        op_was_uninstall: bool,
        status: HostServiceUiStatus,
        active_otp: Option<String>,
        active_sessions: usize,
    },
    Cancelled,
    Failed(String),
}

/// Quote a single command-line argument according to Windows `CommandLineToArgvW` rules.
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '"')) {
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
/// Compute per-user or per-portable-directory Win32 kernel object names (`Local\...`).
pub fn instance_object_names(portable_dir: Option<&Path>) -> (String, String) {
    match portable_dir {
        None => (
            r"Local\VeloxDeskGuiMutex".to_string(),
            r"Local\VeloxDeskGuiWakeEvent".to_string(),
        ),
        Some(dir) => {
            use sha2::{Digest, Sha256};
            let norm = dir.to_string_lossy().to_ascii_lowercase();
            let digest = Sha256::digest(norm.as_bytes());
            let mut hex = String::with_capacity(16);
            for b in &digest[..8] {
                use std::fmt::Write as _;
                let _ = write!(&mut hex, "{b:02x}");
            }
            (
                format!(r"Local\VeloxDeskGuiMutex-{hex}"),
                format!(r"Local\VeloxDeskGuiWakeEvent-{hex}"),
            )
        }
    }
}

/// Outcome of single-instance detection on GUI startup.
pub enum InstanceCheck {
    Primary(SingleInstanceGuard),
    #[cfg_attr(not(windows), allow(dead_code))]
    AlreadyRunning,
}

#[cfg(not(windows))]
pub struct SingleInstanceGuard;

#[cfg(not(windows))]
impl SingleInstanceGuard {
    pub fn start_wakeup_listener(&mut self, _proxy: EventLoopProxy<UserEvent>) {}
}

#[cfg(not(windows))]
pub fn acquire_single_instance(_portable_dir: Option<&Path>, _signal_wakeup: bool) -> InstanceCheck {
    InstanceCheck::Primary(SingleInstanceGuard)
}

#[cfg(windows)]
pub struct SingleInstanceGuard {
    mutex: isize,
    wake_event: isize,
    stop_event: isize,
    listener: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl SingleInstanceGuard {
    pub fn start_wakeup_listener(&mut self, proxy: EventLoopProxy<UserEvent>) {
        if self.listener.is_some() || self.wake_event == 0 || self.stop_event == 0 {
            return;
        }
        let wake_h = self.wake_event;
        let stop_h = self.stop_event;
        self.listener = std::thread::Builder::new()
            .name("veloxdesk-instance-wake".into())
            .spawn(move || {
                use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
                use windows_sys::Win32::System::Threading::{INFINITE, WaitForMultipleObjects};

                let handles: [HANDLE; 2] = [wake_h as HANDLE, stop_h as HANDLE];
                loop {
                    // SAFETY: both event handles are owned by `SingleInstanceGuard` and remain valid
                    // until `Drop` signals `stop_h` and joins this thread before closing them.
                    let rc = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                    if rc == WAIT_OBJECT_0 {
                        let _ = proxy.send_event(UserEvent::Tray(crate::tray::TrayAction::ShowWindow));
                    } else {
                        break;
                    }
                }
            })
            .ok();
    }
}
#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::Threading::{ReleaseMutex, SetEvent};

        // SAFETY: signal stop event first, join wakeup thread, then close all kernel handles cleanly.
        unsafe {
            if self.stop_event != 0 {
                let _ = SetEvent(self.stop_event as HANDLE);
            }
        }
        if let Some(t) = self.listener.take() {
            let _ = t.join();
        }
        unsafe {
            if self.stop_event != 0 {
                let _ = CloseHandle(self.stop_event as HANDLE);
            }
            if self.wake_event != 0 {
                let _ = CloseHandle(self.wake_event as HANDLE);
            }
            if self.mutex != 0 {
                let _ = ReleaseMutex(self.mutex as HANDLE);
                let _ = CloseHandle(self.mutex as HANDLE);
            }
        }
    }
}

#[cfg(windows)]
pub fn acquire_single_instance(portable_dir: Option<&Path>, signal_wakeup: bool) -> InstanceCheck {
    use std::ptr::null;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::Threading::{CreateEventW, CreateMutexW, SetEvent};

    let (mutex_name, wake_name) = instance_object_names(portable_dir);
    let mutex_w: Vec<u16> = mutex_name.encode_utf16().chain(std::iter::once(0)).collect();
    let wake_w: Vec<u16> = wake_name.encode_utf16().chain(std::iter::once(0)).collect();

    // SAFETY: NUL-terminated UTF-16 names; `CreateEventW` (auto-reset) + `CreateMutexW` detect existing instance.
    unsafe {
        let wake_event = CreateEventW(null(), 0, 0, wake_w.as_ptr());
        let mutex = CreateMutexW(null(), 0, mutex_w.as_ptr());
        let err = GetLastError();
        if !mutex.is_null() && err == ERROR_ALREADY_EXISTS {
            if signal_wakeup && !wake_event.is_null() {
                let _ = SetEvent(wake_event);
            }
            if !wake_event.is_null() {
                let _ = CloseHandle(wake_event);
            }
            let _ = CloseHandle(mutex);
            return InstanceCheck::AlreadyRunning;
        }
        let stop_event = CreateEventW(null(), 1, 0, null());
        InstanceCheck::Primary(SingleInstanceGuard {
            mutex: mutex as isize,
            wake_event: wake_event as isize,
            stop_event: stop_event as isize,
            listener: None,
        })
    }
}
// ───────────────────────────── Login Tray Autostart (HKCU Run) ─────────────────────────────

#[cfg_attr(not(windows), allow(dead_code))]
const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg_attr(not(windows), allow(dead_code))]
const RUN_VALUE_NAME: &str = "VeloxDesk";

/// Format the `HKCU\...\Run` command line (`"\"<exe>\" --minimized"` + `" --portable"` if portable).
pub fn build_autostart_command(exe: &Path, portable: bool) -> String {
    if portable {
        format!("\"{}\" --minimized --portable", exe.display())
    } else {
        format!("\"{}\" --minimized", exe.display())
    }
}

#[cfg(not(windows))]
pub fn is_login_autostart_enabled() -> bool {
    false
}

#[cfg(not(windows))]
pub fn set_login_autostart(_enabled: bool, _portable: bool) -> Result<(), String> {
    Err("login tray autostart is only supported on Windows".into())
}

#[cfg(windows)]
struct RegKeyGuard(windows_sys::Win32::System::Registry::HKEY);

#[cfg(windows)]
impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an open registry key handle from `RegOpenKeyExW` / `RegCreateKeyExW`.
            unsafe {
                let _ = windows_sys::Win32::System::Registry::RegCloseKey(self.0);
            }
        }
    }
}

#[cfg(windows)]
pub fn is_login_autostart_enabled() -> bool {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_EXPAND_SZ, REG_SZ, RegOpenKeyExW, RegQueryValueExW,
    };

    let subkey_w: Vec<u16> = RUN_SUBKEY.encode_utf16().chain(std::iter::once(0)).collect();
    let name_w: Vec<u16> = RUN_VALUE_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    let mut hkey: HKEY = null_mut();

    // SAFETY: standard Win32 registry read on `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return false;
        }
        let _guard = RegKeyGuard(hkey);
        let mut reg_type: u32 = 0;
        let mut cb_data: u32 = 0;
        let rc = RegQueryValueExW(hkey, name_w.as_ptr(), null(), &mut reg_type, null_mut(), &mut cb_data);
        rc == 0 && (reg_type == REG_SZ || reg_type == REG_EXPAND_SZ) && cb_data > 2
    }
}

#[cfg(windows)]
pub fn set_login_autostart(enabled: bool, portable: bool) -> Result<(), String> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ, RegCreateKeyExW, RegDeleteValueW, RegSetValueExW,
    };

    let exe = std::env::current_exe().map_err(|e| format!("cannot resolve executable path: {e}"))?;
    let subkey_w: Vec<u16> = RUN_SUBKEY.encode_utf16().chain(std::iter::once(0)).collect();
    let name_w: Vec<u16> = RUN_VALUE_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    let mut hkey: HKEY = null_mut();

    // SAFETY: `RegCreateKeyExW` opens/creates `HKCU\...\Run`; `_guard` closes `hkey` on all paths.
    unsafe {
        let rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            null(),
            0,
            KEY_READ | KEY_SET_VALUE,
            null(),
            &mut hkey,
            null_mut(),
        );
        if rc != 0 {
            return Err(format!("RegCreateKeyExW failed with Win32 error {rc}"));
        }
        let _guard = RegKeyGuard(hkey);
        if enabled {
            let cmd = build_autostart_command(&exe, portable);
            let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            let set_rc = RegSetValueExW(
                hkey,
                name_w.as_ptr(),
                0,
                REG_SZ,
                wide.as_ptr().cast::<u8>(),
                (wide.len() * 2) as u32,
            );
            if set_rc != 0 {
                return Err(format!("RegSetValueExW failed with Win32 error {set_rc}"));
            }
        } else {
            let del_rc = RegDeleteValueW(hkey, name_w.as_ptr());
            if del_rc != 0 && del_rc != ERROR_FILE_NOT_FOUND {
                return Err(format!("RegDeleteValueW failed with Win32 error {del_rc}"));
            }
        }
    }
    Ok(())
}
// ───────────────────────── Windows Service Query & UAC Management ─────────────────────────

struct ServiceOpResetGuard;

impl Drop for ServiceOpResetGuard {
    fn drop(&mut self) {
        SERVICE_OP_IN_PROGRESS.store(false, Ordering::SeqCst);
    }
}

/// Build the CLI argument string passed to elevated `veloxdesk.exe` for `op`.
pub fn build_service_cli_params(op: &ServiceManageOp) -> String {
    match op {
        ServiceManageOp::Install { data_dir, portable, rendezvous }
        | ServiceManageOp::Restart { data_dir, portable, rendezvous } => {
            let mut parts = vec![
                "--service-install".to_string(),
                "--data-dir".to_string(),
                quote_windows_arg(&data_dir.to_string_lossy()),
            ];
            if *portable {
                parts.push("--portable".to_string());
            }
            if let Some(rdv) = rendezvous.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                parts.push("--rendezvous".to_string());
                parts.push(quote_windows_arg(rdv));
            }
            parts.join(" ")
        }
        ServiceManageOp::Start => "--service-start".to_string(),
        ServiceManageOp::Uninstall => "--service-uninstall".to_string(),
    }
}

/// Query OS service installation/running status (`NotInstalled` / `Stopped` / `Running`).
pub fn query_host_service_ui_status() -> HostServiceUiStatus {
    #[cfg(feature = "net")]
    {
        match veloxdesk_service::service_status() {
            Ok(veloxdesk_service::ServiceStatus::Running) => HostServiceUiStatus::Running,
            Ok(veloxdesk_service::ServiceStatus::Stopped) => HostServiceUiStatus::Stopped,
            _ => HostServiceUiStatus::NotInstalled,
        }
    }
    #[cfg(not(feature = "net"))]
    {
        HostServiceUiStatus::NotInstalled
    }
}

/// Query local daemon IPC (`127.0.0.1:21119`) for active OTP and session count.
pub fn query_service_ipc_snapshot() -> Option<(Option<String>, usize)> {
    #[cfg(feature = "net")]
    {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
        let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, veloxdesk_service::DEFAULT_IPC_PORT));
        match rt.block_on(veloxdesk_service::IpcClient::request(addr, &veloxdesk_service::IpcRequest::Status)) {
            Ok(veloxdesk_service::IpcResponse::Status { active_otp, active_sessions, .. }) => {
                Some((active_otp, active_sessions))
            }
            _ => None,
        }
    }
    #[cfg(not(feature = "net"))]
    {
        None
    }
}

/// Ask local daemon IPC (`127.0.0.1:21119`) to rotate its OTP on a background thread.
pub fn spawn_rotate_service_otp(proxy: EventLoopProxy<UserEvent>) {
    #[cfg(feature = "net")]
    let _ = std::thread::Builder::new().name("vdk-svc-otp".into()).spawn(move || {
        if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
            let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, veloxdesk_service::DEFAULT_IPC_PORT));
            let _ = rt.block_on(veloxdesk_service::IpcClient::request(
                addr,
                &veloxdesk_service::IpcRequest::RotateOtp,
            ));
        }
        let status = query_host_service_ui_status();
        let (active_otp, active_sessions) = if status == HostServiceUiStatus::Running {
            query_service_ipc_snapshot().unwrap_or((None, 0))
        } else {
            (None, 0)
        };
        let _ = proxy.send_event(UserEvent::ServiceManage(ServiceManageEvent::Refreshed {
            status,
            active_otp,
            active_sessions,
        }));
    });
    #[cfg(not(feature = "net"))]
    let _ = proxy;
}
/// Query OS service status + IPC snapshot on a background thread and post [`ServiceManageEvent::Refreshed`].
pub fn spawn_refresh_service_status(proxy: EventLoopProxy<UserEvent>) {
    let _ = std::thread::Builder::new().name("vdk-svc-status".into()).spawn(move || {
        let status = query_host_service_ui_status();
        let (active_otp, active_sessions) = if status == HostServiceUiStatus::Running {
            query_service_ipc_snapshot().unwrap_or((None, 0))
        } else {
            (None, 0)
        };
        let _ = proxy.send_event(UserEvent::ServiceManage(ServiceManageEvent::Refreshed {
            status,
            active_otp,
            active_sessions,
        }));
    });
}

/// Spawn a 1-click UAC Windows Service operation (`ShellExecuteExW` `"runas"`, `SW_HIDE`).
pub fn spawn_service_manage_op(op: ServiceManageOp, proxy: EventLoopProxy<UserEvent>) -> bool {
    if SERVICE_OP_IN_PROGRESS
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return false;
    }
    let thread_proxy = proxy.clone();
    let res = std::thread::Builder::new().name("vdk-svc-uac".into()).spawn(move || {
        let _reset = ServiceOpResetGuard;
        run_service_op_worker(op, &thread_proxy);
    });
    if let Err(e) = res {
        SERVICE_OP_IN_PROGRESS.store(false, Ordering::SeqCst);
        let _ = proxy.send_event(UserEvent::ServiceManage(ServiceManageEvent::Failed(format!(
            "failed to spawn service helper thread: {e}"
        ))));
        return false;
    }
    true
}

#[cfg(not(windows))]
fn run_service_op_worker(_op: ServiceManageOp, proxy: &EventLoopProxy<UserEvent>) {
    let _ = proxy.send_event(UserEvent::ServiceManage(ServiceManageEvent::Failed(
        "1-click Windows Service UAC management is only supported on Windows".into(),
    )));
}

#[cfg(windows)]
struct ProcHandleGuard(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for ProcHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a valid process handle from `ShellExecuteExW` with `SEE_MASK_NOCLOSEPROCESS`.
            unsafe {
                let _ = windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}
#[cfg(windows)]
fn run_service_op_worker(op: ServiceManageOp, proxy: &EventLoopProxy<UserEvent>) {
    use std::os::windows::ffi::OsStrExt;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{ERROR_CANCELLED, GetLastError, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            let _ = proxy.send_event(UserEvent::ServiceManage(ServiceManageEvent::Failed(format!(
                "cannot resolve current executable: {e}"
            ))));
            return;
        }
    };
    let op_was_uninstall = matches!(op, ServiceManageOp::Uninstall);
    let params = build_service_cli_params(&op);
    let _ = proxy.send_event(UserEvent::ServiceManage(ServiceManageEvent::WaitingForUac));

    let verb_w: Vec<u16> = "runas\0".encode_utf16().collect();
    let file_w: Vec<u16> = exe.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let params_w: Vec<u16> = params.encode_utf16().chain(std::iter::once(0)).collect();
    let work_dir = exe.parent().unwrap_or_else(|| Path::new("."));
    let dir_w: Vec<u16> = work_dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();

    // SAFETY: `SHELLEXECUTEINFOW` is POD and all UTF-16 buffers outlive synchronous `ShellExecuteExW`.
    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOCLOSEPROCESS;
    sei.lpVerb = verb_w.as_ptr();
    sei.lpFile = file_w.as_ptr();
    sei.lpParameters = params_w.as_ptr();
    sei.lpDirectory = dir_w.as_ptr();
    sei.nShow = SW_HIDE;

    let ok = unsafe { ShellExecuteExW(&mut sei) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err == ERROR_CANCELLED {
            let _ = proxy.send_event(UserEvent::ServiceManage(ServiceManageEvent::Cancelled));
        } else {
            let _ = proxy.send_event(UserEvent::ServiceManage(ServiceManageEvent::Failed(format!(
                "ShellExecuteExW failed with Win32 error {err}"
            ))));
        }
        return;
    }

    let guard = ProcHandleGuard(sei.hProcess);
    let mut exit_code: u32 = 0;
    if !guard.0.is_null() {
        let wait_rc = unsafe { WaitForSingleObject(guard.0, 60_000) };
        if wait_rc == WAIT_TIMEOUT {
            let _ = proxy.send_event(UserEvent::ServiceManage(ServiceManageEvent::Failed(
                "elevated service command timed out after 60 seconds".into(),
            )));
            return;
        }
        if wait_rc != WAIT_OBJECT_0 {
            let _ = proxy.send_event(UserEvent::ServiceManage(ServiceManageEvent::Failed(format!(
                "WaitForSingleObject failed (status {wait_rc})"
            ))));
            return;
        }
        unsafe {
            let _ = GetExitCodeProcess(guard.0, &mut exit_code);
        }
    }

    if exit_code != 0 {
        let _ = proxy.send_event(UserEvent::ServiceManage(ServiceManageEvent::Failed(format!(
            "service command exited with code {exit_code}"
        ))));
        return;
    }

    let mut status = query_host_service_ui_status();
    let mut ipc_snap = None;
    if !op_was_uninstall {
        for _ in 0..5 {
            status = query_host_service_ui_status();
            if status == HostServiceUiStatus::Running {
                ipc_snap = query_service_ipc_snapshot();
                if ipc_snap.is_some() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(350));
        }
    }
    let (active_otp, active_sessions) = ipc_snap.unwrap_or((None, 0));
    let _ = proxy.send_event(UserEvent::ServiceManage(ServiceManageEvent::Completed {
        op_was_uninstall,
        status,
        active_otp,
        active_sessions,
    }));
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_windows_arg_handles_spaces_quotes_and_trailing_backslashes() {
        assert_eq!(quote_windows_arg("--service-install"), "--service-install");
        assert_eq!(
            quote_windows_arg(r"C:\Users\Foo Bar\AppData\Roaming\veloxdesk"),
            r#""C:\Users\Foo Bar\AppData\Roaming\veloxdesk""#
        );
        assert_eq!(
            quote_windows_arg(r"C:\Users\Foo Bar\AppData\Roaming\veloxdesk\"),
            r#""C:\Users\Foo Bar\AppData\Roaming\veloxdesk\\""#
        );
        assert_eq!(quote_windows_arg(""), "\"\"");
    }

    #[test]
    fn build_autostart_command_formats_standard_and_portable() {
        let exe = Path::new(r"C:\Program Files\VeloxDesk\veloxdesk.exe");
        assert_eq!(
            build_autostart_command(exe, false),
            r#""C:\Program Files\VeloxDesk\veloxdesk.exe" --minimized"#
        );
        assert_eq!(
            build_autostart_command(exe, true),
            r#""C:\Program Files\VeloxDesk\veloxdesk.exe" --minimized --portable"#
        );
    }

    #[test]
    fn instance_object_names_differentiate_portable_dirs_and_normalize_case() {
        let (m0, e0) = instance_object_names(None);
        assert_eq!(m0, r"Local\VeloxDeskGuiMutex");
        assert_eq!(e0, r"Local\VeloxDeskGuiWakeEvent");

        let (m1, e1) = instance_object_names(Some(Path::new(r"D:\Portable\VeloxDesk")));
        let (m2, e2) = instance_object_names(Some(Path::new(r"d:\portable\veloxdesk")));
        let (m3, _e3) = instance_object_names(Some(Path::new(r"E:\Other\VeloxDesk")));
        assert_eq!(m1, m2);
        assert_eq!(e1, e2);
        assert_ne!(m1, m0);
        assert_ne!(m1, m3);
    }

    #[test]
    fn build_service_cli_params_quotes_data_dir_and_flags() {
        let install = ServiceManageOp::Install {
            data_dir: PathBuf::from(r"C:\Users\Jane Doe\AppData\Roaming\veloxdesk"),
            portable: true,
            rendezvous: Some("rdv.example.com:21116".into()),
        };
        assert_eq!(
            build_service_cli_params(&install),
            r#"--service-install --data-dir "C:\Users\Jane Doe\AppData\Roaming\veloxdesk" --portable --rendezvous rdv.example.com:21116"#
        );
        assert_eq!(build_service_cli_params(&ServiceManageOp::Start), "--service-start");
        assert_eq!(build_service_cli_params(&ServiceManageOp::Uninstall), "--service-uninstall");
    }
}

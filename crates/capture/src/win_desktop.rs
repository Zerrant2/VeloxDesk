//! Windows desktop station/input-desktop helpers and automatic DXGI → GDI fallback
//! (`WinAutoCapture`) for seamless capture across `WinSta0\Default`, `WinSta0\Winlogon`
//! (login / lock screen), and UAC secure desktops.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;

use veloxdesk_core_traits::video::{
    CaptureCaps, CaptureConfig, CapturedFrame, Display, FrameCapture, PixelFormat,
};
use veloxdesk_core_traits::{CoreError, Result};

use crate::dxgi::DxgiCapture;
use crate::gdi::GdiCapture;

const GENERIC_ALL_ACCESS: u32 = 0x1000_0000;
const STANDARD_DESKTOP_ALL: u32 = 0x01FF;
const DESKTOP_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// RAII wrapper around an owned `HDESK` returned by `OpenInputDesktop`.
///
/// Never wrap the handle returned by `GetThreadDesktop` in `DesktopGuard`!
struct DesktopGuard(HDESK);

impl Drop for DesktopGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` was opened via `OpenInputDesktop` and is owned by us.
            unsafe {
                let _ = CloseDesktop(self.0);
            }
        }
    }
}

fn desktop_names_eq(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        a.to_lowercase() == b.to_lowercase()
    }
}

fn desktop_object_name(hdesk: HDESK) -> Option<String> {
    if hdesk.is_invalid() {
        return None;
    }
    let mut stack_buf = [0u16; 256];
    let mut needed = 0u32;
    // SAFETY: valid desktop handle and stack UTF-16 buffer.
    let ok = unsafe {
        GetUserObjectInformationW(
            HANDLE(hdesk.0),
            UOI_NAME,
            Some(stack_buf.as_mut_ptr().cast()),
            (stack_buf.len() * std::mem::size_of::<u16>()) as u32,
            Some(&mut needed),
        )
    };
    if ok.is_ok() {
        let end = stack_buf.iter().position(|&c| c == 0).unwrap_or(stack_buf.len());
        return Some(String::from_utf16_lossy(&stack_buf[..end]));
    }
    let u16_len = (needed as usize).div_ceil(2).max(256);
    let mut heap_buf = vec![0u16; u16_len];
    // SAFETY: resized heap buffer sized from `needed`.
    unsafe {
        GetUserObjectInformationW(
            HANDLE(hdesk.0),
            UOI_NAME,
            Some(heap_buf.as_mut_ptr().cast()),
            (heap_buf.len() * std::mem::size_of::<u16>()) as u32,
            Some(&mut needed),
        )
    }
    .ok()?;
    let end = heap_buf.iter().position(|&c| c == 0).unwrap_or(heap_buf.len());
    Some(String::from_utf16_lossy(&heap_buf[..end]))
}

/// Query the name of the currently active input desktop (e.g. `"Default"` or `"Winlogon"`).
///
/// Returns `None` if the caller lacks permission to open the active input desktop (such as an
/// unprivileged user process while UAC secure desktop is active).
pub fn active_input_desktop_name() -> Option<String> {
    // SAFETY: `OpenInputDesktop` with read-objects access; handle closed by `DesktopGuard`.
    let hdesk =
        unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0)) }
            .ok()?;
    let guard = DesktopGuard(hdesk);
    desktop_object_name(guard.0)
}

/// Query the name of the desktop currently assigned to the calling OS thread.
pub fn current_thread_desktop_name() -> Option<String> {
    // SAFETY: `GetThreadDesktop` returns a pseudo/system-owned desktop handle for the thread;
    // per MSDN, `CloseDesktop` MUST NEVER be called on this handle!
    let hdesk = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok()?;
    desktop_object_name(hdesk)
}

/// Bind the calling OS thread to the currently active input desktop (`Default`, `Winlogon`, etc.).
///
/// * Returns `Ok(None)` gracefully if `OpenInputDesktop` fails (e.g. non-service process during UAC).
/// * Returns `Ok(Some(name))` if the thread is already on `name` or `SetThreadDesktop` succeeded.
/// * Returns `Err(CoreError::Reinit(_))` if `SetThreadDesktop` fails (e.g. `ERROR_BUSY` when the
///   thread already owns windows/hooks/D3D/GDI desktop objects), signalling the caller to spawn a
///   fresh virgin OS thread.
pub fn sync_thread_to_input_desktop() -> Result<Option<String>> {
    // SAFETY: try GENERIC_ALL first, falling back to standard desktop access flags (0x01FF).
    let open_res = unsafe {
        OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(GENERIC_ALL_ACCESS)).or_else(|_| {
            OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(STANDARD_DESKTOP_ALL))
        })
    };
    let Ok(hdesk) = open_res else {
        return Ok(None);
    };
    let guard = DesktopGuard(hdesk);
    let Some(input_name) = desktop_object_name(guard.0) else {
        return Ok(None);
    };
    if let Some(cur_name) = current_thread_desktop_name()
        && desktop_names_eq(&cur_name, &input_name)
    {
        return Ok(Some(input_name));
    }
    // SAFETY: `guard.0` is a valid desktop handle opened from `OpenInputDesktop`; `guard`
    // closes our handle after `SetThreadDesktop` retains its own kernel reference.
    if unsafe { SetThreadDesktop(guard.0) }.is_err() {
        return Err(CoreError::reinit("SetThreadDesktop failed (thread owns desktop objects)"));
    }
    Ok(Some(input_name))
}

fn should_reinit_for_desktop_change(bound: Option<&str>, active: Option<&str>) -> bool {
    match (bound, active) {
        (Some(b), Some(a)) => !desktop_names_eq(b, a),
        _ => false,
    }
}

fn should_fallback_to_gdi(err: &CoreError) -> bool {
    matches!(
        err,
        CoreError::AccessDenied(_) | CoreError::Unsupported(_) | CoreError::Platform(_) | CoreError::Reinit(_)
    )
}

enum ActiveBackend {
    Dxgi(Box<DxgiCapture>),
    Gdi(GdiCapture),
}

/// Windows automatic screen capture wrapper: binds the capture thread to the active input
/// desktop, prefers zero-copy DXGI Desktop Duplication (`"dxgi-dd"`), and falls back to Win32
/// GDI `BitBlt` (`"gdi-bitblt"`) when DXGI is denied on `WinSta0\Winlogon` or UAC secure desktops.
pub struct WinAutoCapture {
    prefer_gpu: bool,
    active: Option<ActiveBackend>,
    bound_desktop: Option<String>,
    last_desktop_poll: Instant,
}

impl WinAutoCapture {
    pub fn new(prefer_gpu: bool) -> Result<Self> {
        let displays = crate::list_displays()?;
        if displays.is_empty() {
            return Err(CoreError::unsupported("no displays attached to the desktop"));
        }
        Ok(Self { prefer_gpu, active: None, bound_desktop: None, last_desktop_poll: Instant::now() })
    }
}

impl FrameCapture for WinAutoCapture {
    fn caps(&self) -> CaptureCaps {
        match &self.active {
            Some(ActiveBackend::Dxgi(c)) => c.caps(),
            Some(ActiveBackend::Gdi(c)) => c.caps(),
            None => CaptureCaps {
                backend: "dxgi-dd",
                gpu_frames: true,
                dirty_rects: true,
                separate_cursor: true,
                hdr: true,
                formats: vec![PixelFormat::Bgra8, PixelFormat::Rgb10a2],
            },
        }
    }

    fn displays(&self) -> Result<Vec<Display>> {
        crate::list_displays()
    }

    fn start(&mut self, cfg: &CaptureConfig) -> Result<()> {
        self.stop();
        let synced = sync_thread_to_input_desktop()?;
        self.bound_desktop = active_input_desktop_name().or(synced);
        self.last_desktop_poll = Instant::now();

        match DxgiCapture::new(self.prefer_gpu).and_then(|mut c| {
            c.start(cfg)?;
            Ok(c)
        }) {
            Ok(dxgi) => {
                self.active = Some(ActiveBackend::Dxgi(Box::new(dxgi)));
                Ok(())
            }
            Err(err) if should_fallback_to_gdi(&err) => {
                tracing::info!(
                    desktop = ?self.bound_desktop,
                    error = %err,
                    "DXGI capture unavailable on current desktop; falling back to GDI BitBlt"
                );
                let mut gdi = GdiCapture::new()?;
                gdi.start(cfg)?;
                self.active = Some(ActiveBackend::Gdi(gdi));
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        if self.last_desktop_poll.elapsed() >= DESKTOP_POLL_INTERVAL {
            self.last_desktop_poll = Instant::now();
            let cur = active_input_desktop_name();
            if should_reinit_for_desktop_change(self.bound_desktop.as_deref(), cur.as_deref()) {
                self.stop();
                return Err(CoreError::reinit("active input desktop switched"));
            }
        }
        match &mut self.active {
            Some(ActiveBackend::Dxgi(dxgi)) => match dxgi.next_frame(timeout) {
                Err(CoreError::AccessDenied(_)) => {
                    self.stop();
                    Err(CoreError::reinit("DXGI access denied (desktop switched to Winlogon)"))
                }
                other => other,
            },
            Some(ActiveBackend::Gdi(gdi)) => gdi.next_frame(timeout),
            None => Err(CoreError::reinit("capture not started")),
        }
    }

    fn stop(&mut self) {
        if let Some(active) = &mut self.active {
            match active {
                ActiveBackend::Dxgi(c) => c.stop(),
                ActiveBackend::Gdi(c) => c.stop(),
            }
        }
        self.active = None;
        self.bound_desktop = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use veloxdesk_core_traits::video::DisplayId;

    #[test]
    fn desktop_name_comparison_and_switch_detection() {
        assert!(desktop_names_eq("Default", "default"));
        assert!(desktop_names_eq("Winlogon", "WINLOGON"));
        assert!(!desktop_names_eq("Default", "Winlogon"));

        assert!(!should_reinit_for_desktop_change(Some("Default"), Some("default")));
        assert!(should_reinit_for_desktop_change(Some("Default"), Some("Winlogon")));
        assert!(should_reinit_for_desktop_change(Some("Winlogon"), Some("Default")));
        // When UAC blocks OpenInputDesktop in an unprivileged user process, `None` must not loop-reinit.
        assert!(!should_reinit_for_desktop_change(Some("Default"), None));
        assert!(!should_reinit_for_desktop_change(None, Some("Winlogon")));
        assert!(!should_reinit_for_desktop_change(None, None));
    }

    #[test]
    fn gdi_fallback_classification() {
        assert!(should_fallback_to_gdi(&CoreError::AccessDenied("0x80070005".into())));
        assert!(should_fallback_to_gdi(&CoreError::unsupported("no DXGI outputs")));
        assert!(should_fallback_to_gdi(&CoreError::platform("CreateDXGIFactory1")));
        assert!(should_fallback_to_gdi(&CoreError::reinit("mode change")));
        assert!(!should_fallback_to_gdi(&CoreError::invalid("bad display id")));
    }

    #[test]
    fn query_and_sync_desktop_on_virgin_thread() {
        let cur = current_thread_desktop_name();
        assert!(cur.as_deref().is_some_and(|s| !s.is_empty()));

        // Run `sync_thread_to_input_desktop` on a brand-new OS thread with zero UI/D3D objects.
        let res = std::thread::spawn(|| {
            let before = current_thread_desktop_name();
            let synced = sync_thread_to_input_desktop()?;
            let after = current_thread_desktop_name();
            Ok::<_, CoreError>((before, synced, after))
        })
        .join()
        .expect("virgin thread join")
        .expect("sync_thread_to_input_desktop should not error on virgin thread");

        assert!(res.2.as_deref().is_some_and(|s| !s.is_empty()));
        if let Some(synced_name) = res.1 {
            assert!(desktop_names_eq(&synced_name, res.2.as_deref().unwrap_or_default()));
        }
    }

    #[test]
    fn win_auto_capture_smoke() {
        let Ok(displays) = crate::list_displays() else { return };
        if displays.is_empty() {
            return;
        }
        let mut cap = WinAutoCapture::new(false).expect("WinAutoCapture::new");
        assert!(matches!(cap.next_frame(Duration::from_millis(5)), Err(CoreError::Reinit(_))));
        let cfg = CaptureConfig {
            display: DisplayId(String::new()),
            max_fps: 30,
            preferred_format: PixelFormat::Bgra8,
            prefer_gpu: false,
            draw_cursor: false,
            hdr: false,
        };
        if cap.start(&cfg).is_ok() {
            let backend = cap.caps().backend;
            assert!(backend == "dxgi-dd" || backend == "gdi-bitblt", "unexpected backend {backend}");
            let _ = cap.next_frame(Duration::from_millis(30));
            cap.stop();
        }
    }
}

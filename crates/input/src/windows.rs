//! Windows backend: `SendInput` with scan codes (`KEYEVENTF_SCANCODE`), Unicode text
//! (`KEYEVENTF_UNICODE`) and absolute mouse over the whole virtual desktop
//! (`MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`).
//!
//! Notes:
//! * `SendInput` is blocked by UIPI for elevated windows / the secure desktop unless the
//!   host runs elevated or as a service on the input desktop (M4 service mode); failures
//!   surface as `CoreError::AccessDenied`.
//! * Relative motion goes through `MOUSEEVENTF_MOVE`, which raw-input games see unscaled.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::JoinHandle;

use veloxdesk_core_traits::input::{
    DisplayGeometry, InputCaps, InputEvent, InputFeedback, InputInjector, MouseButton,
};
use veloxdesk_core_traits::{CoreError, Result};
use windows_sys::Win32::Foundation::FreeLibrary;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetThreadDesktop, GetUserObjectInformationW, HDESK,
    OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    XBUTTON1, XBUTTON2,
};

use crate::core::{Action, InjectorCore, VirtualBounds};
use crate::gamepad::{GamepadDriver, GamepadRouter};
use crate::keymap::hid_to_win_scancode;

/// Tag placed in `dwExtraInfo` so local hooks can recognise injected events.
pub const INJECTED_TAG: usize = 0x5644_4B31; // "VDK1"

type SendSasFn = unsafe extern "system" fn(i32);

fn invoke_send_sas() {
    static SEND_SAS: OnceLock<Option<SendSasFn>> = OnceLock::new();
    let func = SEND_SAS.get_or_init(|| {
        let dll: Vec<u16> = "sas.dll".encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: Loads sas.dll exclusively from System32; frees library if symbol is absent.
        unsafe {
            let hmod = LoadLibraryExW(dll.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
            if hmod.is_null() {
                return None;
            }
            let proc = GetProcAddress(hmod, c"SendSAS".as_ptr().cast::<u8>());
            match proc {
                Some(p) => Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, SendSasFn>(p)),
                None => {
                    let _ = FreeLibrary(hmod);
                    None
                }
            }
        }
    });
    if let Some(send_sas) = func {
        // SAFETY: SendSAS(FALSE) signals SAS as software (requires service / UIAccess privileges; no-op otherwise).
        unsafe { send_sas(0) };
    }
}

struct OwnedDesktop(HDESK);

// SAFETY: HDESK is a process-wide kernel object handle; CloseDesktop is thread-safe once detached.
unsafe impl Send for OwnedDesktop {}

impl Drop for OwnedDesktop {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Only constructed for handles returned by OpenInputDesktop (never GetThreadDesktop).
            unsafe {
                let _ = CloseDesktop(self.0);
            }
        }
    }
}

fn desktop_object_name(hdesk: HDESK) -> Option<String> {
    if hdesk.is_null() {
        return None;
    }
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    // SAFETY: Queries UOI_NAME into stack UTF-16 buffer without closing `hdesk`.
    let ok = unsafe {
        GetUserObjectInformationW(
            hdesk,
            UOI_NAME,
            buf.as_mut_ptr().cast::<c_void>(),
            (buf.len() * 2) as u32,
            &raw mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    let words = ((needed as usize) / 2).min(buf.len());
    let len = buf[..words].iter().position(|&c| c == 0).unwrap_or(words);
    Some(String::from_utf16_lossy(&buf[..len]))
}

fn query_input_desktop_name() -> Option<String> {
    // SAFETY: OpenInputDesktop handle is immediately closed via OwnedDesktop RAII guard.
    let hdesk = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if hdesk.is_null() {
        return None;
    }
    let guard = OwnedDesktop(hdesk);
    desktop_object_name(guard.0)
}

fn open_input_desktop_full() -> Option<OwnedDesktop> {
    const GENERIC_ALL_ACCESS: u32 = 0x1000_0000;
    const DESKTOP_ALL_ACCESS: u32 = 0x01FF;
    // SAFETY: Caller owns returned OwnedDesktop (closed via CloseDesktop when detached).
    unsafe {
        let mut hdesk = OpenInputDesktop(0, 0, GENERIC_ALL_ACCESS);
        if hdesk.is_null() {
            hdesk = OpenInputDesktop(0, 0, DESKTOP_ALL_ACCESS);
        }
        if hdesk.is_null() { None } else { Some(OwnedDesktop(hdesk)) }
    }
}

struct InputBatch(Vec<INPUT>);

// SAFETY: INPUT contains only plain integer/union values with no thread-affine pointers.
unsafe impl Send for InputBatch {}

enum WorkerReply {
    Sent(u32),
    NeedFreshThread(InputBatch),
}

struct DesktopSendInputWorker {
    req_tx: Option<SyncSender<InputBatch>>,
    reply_rx: Receiver<WorkerReply>,
    thread: Option<JoinHandle<Option<OwnedDesktop>>>,
}

impl DesktopSendInputWorker {
    fn spawn(bind_virgin_first: bool, initial_batch: Option<InputBatch>) -> Result<Self> {
        let (req_tx, req_rx) = mpsc::sync_channel::<InputBatch>(1);
        let (reply_tx, reply_rx) = mpsc::sync_channel::<WorkerReply>(1);
        let thread = std::thread::Builder::new()
            .name("vdk-sendinput".into())
            .spawn(move || {
                let mut active_desk: Option<OwnedDesktop> = None;
                if bind_virgin_first
                    && let Some(hdesk) = open_input_desktop_full()
                {
                    // SAFETY: VERY FIRST Win32 desktop call on virgin OS thread with zero UI/hooks.
                    if unsafe { SetThreadDesktop(hdesk.0) } != 0 {
                        active_desk = Some(hdesk);
                    }
                }
                if let Some(InputBatch(events)) = initial_batch {
                    let sent = send_input_slice(&events);
                    let _ = reply_tx.send(WorkerReply::Sent(sent));
                }
                while let Ok(InputBatch(events)) = req_rx.recv() {
                    if let Some(input_name) = query_input_desktop_name() {
                        // SAFETY: GetThreadDesktop handle belongs to the system and MUST NEVER be closed.
                        let cur_hdesk = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
                        let same = desktop_object_name(cur_hdesk)
                            .is_some_and(|t_name| t_name.eq_ignore_ascii_case(&input_name));
                        if !same
                            && let Some(new_desk) = open_input_desktop_full()
                        {
                            // SAFETY: Attempt in-place desktop switch; respawn virgin thread on ERROR_BUSY (0).
                            if unsafe { SetThreadDesktop(new_desk.0) } != 0 {
                                active_desk = Some(new_desk);
                            } else {
                                drop(new_desk);
                                let _ = reply_tx.send(WorkerReply::NeedFreshThread(InputBatch(events)));
                                break;
                            }
                        }
                    }
                    let sent = send_input_slice(&events);
                    if reply_tx.send(WorkerReply::Sent(sent)).is_err() {
                        break;
                    }
                }
                active_desk
            })
            .map_err(CoreError::Io)?;
        Ok(Self { req_tx: Some(req_tx), reply_rx, thread: Some(thread) })
    }
}

impl Drop for DesktopSendInputWorker {
    fn drop(&mut self) {
        self.req_tx.take();
        if let Some(handle) = self.thread.take()
            && let Ok(desk) = handle.join()
        {
            drop(desk);
        }
    }
}

fn send_input_slice(events: &[INPUT]) -> u32 {
    if events.is_empty() {
        return 0;
    }
    // SAFETY: `events` holds initialized INPUT structs; cbSize matches size_of::<INPUT>().
    unsafe { SendInput(events.len() as u32, events.as_ptr(), size_of::<INPUT>() as i32) }
}

pub struct SendInputInjector {
    core: InjectorCore,
    buf: Vec<INPUT>,
    gamepad_router: GamepadRouter,
    gamepad: Box<dyn GamepadDriver>,
    worker: Option<DesktopSendInputWorker>,
    ctrl_mask: u8,
    alt_mask: u8,
    sas_pending: bool,
}

// SAFETY: INPUT is plain data; worker channels and owned state are Send.
unsafe impl Send for SendInputInjector {}

impl SendInputInjector {
    pub fn new() -> Self {
        Self::with_gamepad_driver(crate::gamepad_win::open_driver())
    }

    pub fn with_gamepad_driver(gamepad: Box<dyn GamepadDriver>) -> Self {
        Self {
            core: InjectorCore::new(),
            buf: Vec::with_capacity(16),
            gamepad_router: GamepadRouter::new(),
            gamepad,
            worker: None,
            ctrl_mask: 0,
            alt_mask: 0,
            sas_pending: false,
        }
    }

    fn update_sas_modifiers(&mut self, usage: u32, down: bool) -> bool {
        let set_bit = |mask: &mut u8, bit: u8| {
            if down {
                *mask |= bit;
            } else {
                *mask &= !bit;
            }
        };
        match usage {
            0xE0 => set_bit(&mut self.ctrl_mask, 0b01),
            0xE4 => set_bit(&mut self.ctrl_mask, 0b10),
            0xE2 => set_bit(&mut self.alt_mask, 0b01),
            0xE6 => set_bit(&mut self.alt_mask, 0b10),
            0x4C if down && self.ctrl_mask != 0 && self.alt_mask != 0 => return true,
            _ => {}
        }
        false
    }

    fn bounds(&self) -> VirtualBounds {
        if let Some(b) = self.core.bounds() {
            return b;
        }
        // SAFETY: plain Win32 call without pointers.
        let (x, y, w, h) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        VirtualBounds { x, y, width: w.max(1) as u32, height: h.max(1) as u32 }
    }

    fn push_mouse(&mut self, dx: i32, dy: i32, data: i32, flags: u32) {
        self.buf.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data as _,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: INJECTED_TAG,
                },
            },
        });
    }

    fn push_key(&mut self, vk: u16, scan: u16, flags: u32) {
        self.buf.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: INJECTED_TAG },
            },
        });
    }

    fn encode(&mut self, action: &Action) {
        match action {
            Action::MoveAbs { x, y } => {
                let (nx, ny) = self.bounds().normalize(*x, *y);
                self.push_mouse(nx, ny, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK);
            }
            Action::MoveRel { dx, dy } => self.push_mouse(*dx, *dy, 0, MOUSEEVENTF_MOVE),
            Action::Button { button, down } => {
                let (flags, data) = button_flags(*button, *down);
                self.push_mouse(0, 0, data, flags);
            }
            Action::Wheel { dx, dy } => {
                if *dy != 0 {
                    self.push_mouse(0, 0, *dy, MOUSEEVENTF_WHEEL);
                }
                if *dx != 0 {
                    self.push_mouse(0, 0, *dx, MOUSEEVENTF_HWHEEL);
                }
            }
            Action::Key { usage, down } => {
                if self.update_sas_modifiers(*usage, *down) {
                    self.sas_pending = true;
                }
                match hid_to_win_scancode(*usage) {
                    Some(sc) => {
                        let (scan, flags) = scan_flags(sc, *down);
                        self.push_key(0, scan, flags);
                    }
                    None => tracing::debug!(usage, "unmapped HID usage"),
                }
            }
            Action::Text(text) => {
                for unit in text.encode_utf16() {
                    self.push_key(0, unit, KEYEVENTF_UNICODE);
                    self.push_key(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP);
                }
            }
            Action::Gamepad(_) => {}
        }
    }

    fn dispatch_batch(&mut self, batch: Vec<INPUT>) -> Result<u32> {
        if self.worker.is_none() {
            let worker = DesktopSendInputWorker::spawn(true, Some(InputBatch(batch)))?;
            let reply = worker
                .reply_rx
                .recv()
                .map_err(|_| CoreError::platform("SendInput worker exited during initial batch"))?;
            self.worker = Some(worker);
            return match reply {
                WorkerReply::Sent(sent) => Ok(sent),
                WorkerReply::NeedFreshThread(InputBatch(rem)) => Ok(send_input_slice(&rem)),
            };
        }

        let send_res = self
            .worker
            .as_ref()
            .and_then(|w| w.req_tx.as_ref())
            .ok_or_else(|| CoreError::platform("SendInput worker channel closed"))?
            .send(InputBatch(batch));

        let retry_batch = match send_res {
            Ok(()) => match self.worker.as_ref().unwrap().reply_rx.recv() {
                Ok(WorkerReply::Sent(sent)) => return Ok(sent),
                Ok(WorkerReply::NeedFreshThread(b)) => b,
                Err(_) => return Err(CoreError::platform("SendInput worker disconnected unexpectedly")),
            },
            Err(mpsc::SendError(b)) => b,
        };

        // Drop busy/dead worker (joins OS thread + closes previous HDESK) and spawn a virgin thread
        // whose VERY FIRST Win32 call is OpenInputDesktop + SetThreadDesktop before SendInput.
        self.worker = None;
        let fresh = DesktopSendInputWorker::spawn(true, Some(retry_batch))?;
        let reply = fresh
            .reply_rx
            .recv()
            .map_err(|_| CoreError::platform("fresh SendInput worker exited unexpectedly"))?;
        self.worker = Some(fresh);
        match reply {
            WorkerReply::Sent(sent) => Ok(sent),
            WorkerReply::NeedFreshThread(InputBatch(rem)) => Ok(send_input_slice(&rem)),
        }
    }

    fn flush(&mut self) -> Result<()> {
        if self.sas_pending {
            self.sas_pending = false;
            invoke_send_sas();
        }
        if self.buf.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.buf);
        let n = batch.len() as u32;
        let sent = self.dispatch_batch(batch)?;
        if sent == n {
            Ok(())
        } else {
            Err(CoreError::AccessDenied(
                format!("SendInput injected {sent}/{n} events (UIPI / secure desktop?)").into(),
            ))
        }
    }

    fn run(&mut self, actions: &[Action]) -> Result<()> {
        for a in actions {
            if let Action::Gamepad(state) = a {
                let g_actions = self.gamepad_router.apply(state);
                self.gamepad.apply_actions(&g_actions)?;
            } else {
                self.encode(a);
            }
        }
        self.flush()
    }
}

impl Default for SendInputInjector {
    fn default() -> Self {
        Self::new()
    }
}

/// `(wScan, dwFlags)` for a set-1 scan code (`0xE0xx` = extended).
pub(crate) fn scan_flags(sc: u16, down: bool) -> (u16, u32) {
    let mut flags = KEYEVENTF_SCANCODE;
    if sc & 0xFF00 == 0xE000 {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    (sc & 0xFF, flags)
}

/// `(dwFlags, mouseData)` for a mouse button transition.
pub(crate) fn button_flags(button: MouseButton, down: bool) -> (u32, i32) {
    match (button, down) {
        (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, XBUTTON1 as i32),
        (MouseButton::Back, false) => (MOUSEEVENTF_XUP, XBUTTON1 as i32),
        (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, XBUTTON2 as i32),
        (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, XBUTTON2 as i32),
    }
}

impl InputInjector for SendInputInjector {
    fn caps(&self) -> InputCaps {
        let gp_backend = self.gamepad.backend_name();
        InputCaps {
            backend: "SendInput",
            keyboard: true,
            mouse_absolute: true,
            mouse_relative: true,
            gamepads: gp_backend.is_some(),
            gamepad_backend: gp_backend,
            max_gamepads: self.gamepad.max_gamepads(),
            touch: false,
        }
    }

    fn set_displays(&mut self, displays: &[DisplayGeometry]) {
        self.core.set_displays(displays);
    }

    fn inject(&mut self, event: &InputEvent) -> Result<()> {
        let actions = self.core.translate(event);
        self.run(&actions)
    }

    fn release_all(&mut self) -> Result<()> {
        let gp_disc = self.gamepad_router.disconnect_all();
        let gp_res = self.gamepad.apply_actions(&gp_disc);
        let actions = self.core.release_actions();
        let kb_res = self.run(&actions);
        self.ctrl_mask = 0;
        self.alt_mask = 0;
        self.sas_pending = false;
        kb_res.and(gp_res)
    }

    fn poll_feedback(&mut self) -> Vec<InputFeedback> {
        self.gamepad.poll_feedback()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scancode_flags() {
        let (s, f) = scan_flags(0x1E, true);
        assert_eq!(s, 0x1E);
        assert_eq!(f, KEYEVENTF_SCANCODE);
        let (s, f) = scan_flags(0xE04D, false);
        assert_eq!(s, 0x4D);
        assert_eq!(f, KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP);
    }

    #[test]
    fn xbuttons() {
        assert_eq!(button_flags(MouseButton::Back, true), (MOUSEEVENTF_XDOWN, 1));
        assert_eq!(button_flags(MouseButton::Forward, false), (MOUSEEVENTF_XUP, 2));
    }

    #[test]
    fn encodes_batch_without_sending() {
        let mut inj = SendInputInjector::new();
        inj.set_displays(&[DisplayGeometry { index: 0, x: 0, y: 0, width: 1920, height: 1080 }]);
        inj.encode(&Action::MoveAbs { x: 1919, y: 0 });
        inj.encode(&Action::Wheel { dx: 120, dy: -240 });
        inj.encode(&Action::Text("a😀".into())); // 1 + 2 UTF-16 units → 6 key events
        assert_eq!(inj.buf.len(), 1 + 2 + 6);
        // SAFETY: we wrote these variants above.
        unsafe {
            assert_eq!(inj.buf[0].Anonymous.mi.dx, 65535);
            assert_eq!(inj.buf[1].Anonymous.mi.mouseData as i32, -240);
            assert_eq!(inj.buf[2].Anonymous.mi.dwFlags, MOUSEEVENTF_HWHEEL);
            assert_eq!(inj.buf[5].Anonymous.ki.wScan, 0xD83D);
        }
        inj.buf.clear();
    }

    #[test]
    fn injector_routes_gamepads_rumble_and_release() {
        use veloxdesk_core_traits::input::{GamepadState, InputEventKind, Rumble};
        use crate::gamepad::{GamepadDriver, XInputReport, xinput_btn};

        struct FakePad {
            plugged: [bool; 4],
            updates: usize,
            rumbles: Vec<Rumble>,
        }
        impl GamepadDriver for FakePad {
            fn backend_name(&self) -> Option<&'static str> {
                Some("fake-vigem")
            }
            fn max_gamepads(&self) -> u32 {
                4
            }
            fn connect(&mut self, pad_id: u32) -> Result<()> {
                self.plugged[pad_id as usize] = true;
                Ok(())
            }
            fn update(&mut self, _pad_id: u32, _report: XInputReport) -> Result<()> {
                self.updates += 1;
                Ok(())
            }
            fn disconnect(&mut self, pad_id: u32) -> Result<()> {
                self.plugged[pad_id as usize] = false;
                Ok(())
            }
            fn poll_rumble(&mut self) -> Vec<Rumble> {
                std::mem::take(&mut self.rumbles)
            }
        }

        let drv = FakePad {
            plugged: [false; 4],
            updates: 0,
            rumbles: vec![Rumble { pad_id: 0, low_freq: 40000, high_freq: 20000 }],
        };
        let mut inj = SendInputInjector::with_gamepad_driver(Box::new(drv));
        let caps = inj.caps();
        assert!(caps.gamepads);
        assert_eq!(caps.gamepad_backend, Some("fake-vigem"));
        assert_eq!(caps.max_gamepads, 4);

        let ev = InputEvent {
            ts_us: 1,
            event: Some(InputEventKind::Gamepad(GamepadState {
                pad_id: 0,
                connected: true,
                buttons: xinput_btn::A as u32,
                seq: 1,
                ..Default::default()
            })),
        };
        inj.inject(&ev).unwrap();
        assert_eq!(inj.gamepad_router.connected_count(), 1);
        assert_eq!(inj.poll_feedback(), vec![InputFeedback::Rumble(Rumble { pad_id: 0, low_freq: 40000, high_freq: 20000 })]);
        inj.release_all().unwrap();
        assert_eq!(inj.gamepad_router.connected_count(), 0);
    }

    #[test]
    fn ctrl_alt_del_modifier_tracking_triggers_sas() {
        let mut inj = SendInputInjector::new();
        // Delete without modifiers does not trigger SAS
        inj.encode(&Action::Key { usage: 0x4C, down: true });
        assert!(!inj.sas_pending);
        inj.encode(&Action::Key { usage: 0x4C, down: false });

        // Left Ctrl + Right Alt + Delete down triggers SAS
        inj.encode(&Action::Key { usage: 0xE0, down: true });
        inj.encode(&Action::Key { usage: 0xE6, down: true });
        assert_eq!(inj.ctrl_mask, 0b01);
        assert_eq!(inj.alt_mask, 0b10);
        inj.encode(&Action::Key { usage: 0x4C, down: true });
        assert!(inj.sas_pending);
        inj.sas_pending = false;

        // Delete keyup does not re-trigger SAS
        inj.encode(&Action::Key { usage: 0x4C, down: false });
        assert!(!inj.sas_pending);

        // Releasing Left Ctrl while Right Ctrl is pressed keeps ctrl_mask active
        inj.encode(&Action::Key { usage: 0xE4, down: true });
        inj.encode(&Action::Key { usage: 0xE0, down: false });
        assert_eq!(inj.ctrl_mask, 0b10);
        inj.encode(&Action::Key { usage: 0x4C, down: true });
        assert!(inj.sas_pending);
        inj.sas_pending = false;

        // Releasing Alt clears alt_mask so Delete no longer triggers SAS
        inj.encode(&Action::Key { usage: 0xE6, down: false });
        assert_eq!(inj.alt_mask, 0);
        inj.encode(&Action::Key { usage: 0x4C, down: true });
        assert!(!inj.sas_pending);
        inj.buf.clear();
    }

    #[test]
    fn worker_lifecycle_spawns_and_joins_cleanly() {
        let worker = DesktopSendInputWorker::spawn(true, Some(InputBatch(Vec::new())))
            .expect("virgin SendInput worker should spawn");
        let reply = worker.reply_rx.recv().expect("initial empty batch reply");
        assert!(matches!(reply, WorkerReply::Sent(0)));
        drop(worker);
    }
}

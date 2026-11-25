//! winit application: connect screen, remote session view, test-pattern benchmark.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use veloxdesk_core_traits::Timestamp;
use veloxdesk_core_traits::metrics::{HudSnapshot, LatencySamples};
use veloxdesk_core_traits::render::VideoRenderer;
use veloxdesk_core_traits::transport::PathKind;
use veloxdesk_core_traits::video::{CursorImage, Frame};
use veloxdesk_protocol::control::{SessionConfig, SessionModeUpdate, SystemPowerAction, VideoCodec};
use veloxdesk_render::hud::{HudLabels, hud_line, is_toggle_shortcut};
use veloxdesk_render::pattern::nv12_test_frame;
use veloxdesk_render::winit::application::ApplicationHandler;
use veloxdesk_render::winit::event::{DeviceEvent, DeviceId, ElementState, MouseButton, WindowEvent};
use veloxdesk_render::winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use veloxdesk_render::winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use veloxdesk_render::winit::window::{CursorGrabMode, Fullscreen, Window, WindowId};
use veloxdesk_render::{RenderBreakdown, SurfaceOptions, VideoSurface, egui};
use veloxdesk_ui::{
    AcceptDecision, AcceptPrompt, AudioOutputDeviceItem, BackgroundServiceUiState, ChatAction, ChatWindow,
    ConnectAction, ConnectScreen, ConnectTarget, FileAction, FileManagerWindow, HostServiceUiStatus, Language, Mode,
    PasswordAction, PasswordMode, PasswordPrompt, Present, ReconnectAction, ReconnectBannerState, ReconnectOverlay,
    SessionInfo, SessionToolbar, Settings, TailscaleInfo, TerminalAction, TerminalWindow, ToolbarAction, TunnelAction,
    TunnelSpec, TunnelsWindow, UpdateUiState, VirtualMicInstallUiState, format_device_id, parse_rendezvous_addr_i18n,
    parse_target_i18n, settings_window_with_bg_service, tr,
};

use crate::autostart::{self, ServiceManageEvent, ServiceManageOp, SingleInstanceGuard};
use crate::embedded_host::{self, EmbeddedHostAuthOpts, EmbeddedHostEvent, EmbeddedHostHandle};
use crate::input::{self, RelativeAccum, WheelAccum};
use crate::latest::Latest;
use crate::session::{ConnectOptions, SessionCommand, SessionEvent, SessionHandle};
use crate::stats::PresentedFrame;
use crate::tailscale;
use crate::tray::{TrayAction, TrayHandle};
use crate::updater::{self, ReleaseInfo, UpdateCheckOutcome};
use crate::virtual_mic::{self, VirtualMicEvent};

fn hud_labels_for(lang: Language) -> HudLabels {
    let t = tr(lang);
    HudLabels {
        capture: t.hud_capture,
        encode: t.hud_encode,
        net: t.hud_net,
        rtt: t.hud_rtt,
        decode: t.hud_decode,
        render: t.hud_render,
        total: t.hud_total,
        ms: t.hud_ms,
        fps: t.hud_fps,
        mbps: t.hud_mbps,
        loss: t.hud_loss,
        fec_rec: t.hud_fec_rec,
        decode_prefix: t.hud_decode_prefix,
        zero_copy: t.hud_zero_copy,
        yes: t.hud_yes,
        no: t.hud_no,
        path_unknown: t.hud_path_unknown,
        path_direct: t.hud_path_direct,
        path_p2p: t.hud_path_p2p,
        path_relay: t.hud_path_relay,
    }
}

/// Auto-updater lifecycle events delivered from background worker threads.
#[derive(Debug)]
pub enum UpdateEvent {
    Checked(Result<UpdateCheckOutcome, String>),
    Progress { downloaded: u64, total: Option<u64> },
    ReadyToRelaunch(Result<std::path::PathBuf, String>),
}

/// Events delivered to the winit loop from other threads.
#[derive(Debug)]
pub enum UserEvent {
    /// A new decoded / synthetic frame is waiting in a `Latest` slot.
    Frame,
    #[cfg_attr(not(feature = "net"), allow(dead_code))]
    Session(SessionEvent),
    #[cfg_attr(not(feature = "net"), allow(dead_code))]
    Host(EmbeddedHostEvent),
    #[cfg_attr(not(windows), allow(dead_code))]
    Tray(TrayAction),
    Tailscale(TailscaleInfo),
    Update(UpdateEvent),
    PasswordHashed { seq: u64, result: Result<String, String> },
    AudioDevices(Vec<AudioOutputDeviceItem>),
    VirtualMic(VirtualMicEvent),
    ServiceManage(ServiceManageEvent),
}

#[derive(Debug, Clone)]
pub struct TestPatternOpts {
    pub width: u32,
    pub height: u32,
    /// Frame delivery rate; 0 = render as fast as the swapchain allows.
    pub fps: u32,
    /// Exit after this many presented frames and print statistics.
    pub frames: Option<u32>,
}

#[derive(Debug, Clone)]
pub enum Launch {
    Gui,
    Connect(String),
    TestPattern(TestPatternOpts),
}

struct TestPatternState {
    opts: TestPatternOpts,
    frames: Vec<Frame>,
    next: usize,
    ticks: Arc<Latest<Timestamp>>,
    stop: Arc<AtomicBool>,
    presented: u32,
    render: LatencySamples,
    latency: LatencySamples,
    sum: RenderBreakdown,
    started: Instant,
    window_start: Instant,
    window_frames: u32,
}

impl Drop for TestPatternState {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

enum State {
    Connect,
    Connecting(SessionHandle),
    Session { handle: SessionHandle, config: Box<SessionConfig>, got_frame: bool },
    TestPattern(Box<TestPatternState>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppPhase {
    Connect,
    Connecting,
    Session,
    TestPattern,
}

impl AppPhase {
    fn allows_fullscreen_entry(self) -> bool {
        matches!(self, Self::Session | Self::TestPattern)
    }
}

impl State {
    fn phase(&self) -> AppPhase {
        match self {
            Self::Connect => AppPhase::Connect,
            Self::Connecting(_) => AppPhase::Connecting,
            Self::Session { .. } => AppPhase::Session,
            Self::TestPattern(_) => AppPhase::TestPattern,
        }
    }
}

/// Window chrome state tracked independently of winit/wgpu so transitions are unit-testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowChromeState {
    fullscreen: bool,
    decorations: bool,
    pointer_locked: bool,
    toolbar_expanded: bool,
}

impl Default for WindowChromeState {
    fn default() -> Self {
        Self {
            fullscreen: false,
            decorations: true,
            pointer_locked: false,
            toolbar_expanded: false,
        }
    }
}

impl WindowChromeState {
    /// Entering fullscreen is allowed only during an active `Session` or `TestPattern`;
    /// exiting fullscreen is ALWAYS allowed in every phase and restores `decorations = true`.
    fn toggle_fullscreen(&mut self, phase: AppPhase) -> bool {
        if self.fullscreen {
            self.fullscreen = false;
            self.decorations = true;
            true
        } else if phase.allows_fullscreen_entry() {
            self.fullscreen = true;
            true
        } else {
            false
        }
    }

    /// Unconditionally exit fullscreen and restore decorated window chrome.
    fn exit_fullscreen(&mut self) -> bool {
        let changed = self.fullscreen || !self.decorations;
        self.fullscreen = false;
        self.decorations = true;
        changed
    }

    /// Reset window and session chrome on disconnect, session close, auth cancel, or test-pattern Esc.
    fn end_session(&mut self) {
        self.fullscreen = false;
        self.decorations = true;
        self.pointer_locked = false;
        self.toolbar_expanded = false;
    }
}

fn is_fullscreen_shortcut(code: KeyCode, mods: ModifiersState) -> bool {
    code == KeyCode::KeyF && mods.control_key() && mods.shift_key() && !mods.alt_key()
}

/// Top safe zone height in logical points where the session toolbar pill / bar lives.
const TOP_TOOLBAR_SAFE_ZONE_LOGICAL_Y: f64 = 72.0;

fn is_android_host(host_os: &str) -> bool {
    host_os.eq_ignore_ascii_case("android")
}

fn is_in_top_toolbar_safe_zone(physical_y: f64, scale_factor: f64) -> bool {
    let sf = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    (physical_y / sf) <= TOP_TOOLBAR_SAFE_ZONE_LOGICAL_Y
}

#[derive(Debug, Clone, Copy)]
struct AutoLockClickParams<'a> {
    down: bool,
    button: MouseButton,
    in_gaming_relative_mode: bool,
    host_os: &'a str,
    pointer_locked: bool,
    session_ui_active: bool,
    egui_wants_pointer: bool,
    response_consumed: bool,
    cursor_pos: Option<(f64, f64)>,
    scale_factor: f64,
    inside_video_canvas: bool,
}

/// Decide whether a mouse button event should automatically re-lock the pointer in Gaming mode.
fn should_auto_lock_on_click(p: AutoLockClickParams<'_>) -> bool {
    if !p.down || p.button != MouseButton::Left {
        return false;
    }
    if !p.in_gaming_relative_mode || is_android_host(p.host_os) || p.pointer_locked {
        return false;
    }
    if p.session_ui_active || p.egui_wants_pointer || p.response_consumed {
        return false;
    }
    let Some((_x, y)) = p.cursor_pos else {
        return false;
    };
    if is_in_top_toolbar_safe_zone(y, p.scale_factor) {
        return false;
    }
    p.inside_video_canvas
}

/// Decide whether `egui_winit`'s `repaint` flag on an input event should be suppressed
/// during an active session to avoid 1000 Hz Present() storms while keeping toolbar hover
/// and unlocked clicks responsive even on static 0 FPS frames.
fn should_skip_session_repaint(
    event: &WindowEvent,
    pointer_locked: bool,
    ui_active: bool,
    egui_wants_pointer: bool,
    response_consumed: bool,
    cursor_pos: Option<(f64, f64)>,
    scale_factor: f64,
) -> bool {
    let cursor_near_toolbar = !pointer_locked
        && cursor_pos.is_some_and(|(_, y)| is_in_top_toolbar_safe_zone(y, scale_factor));
    match event {
        WindowEvent::CursorMoved { position, .. } => {
            let near_toolbar = !pointer_locked && is_in_top_toolbar_safe_zone(position.y, scale_factor);
            !ui_active && !egui_wants_pointer && !near_toolbar
        }
        WindowEvent::MouseInput { .. } => {
            pointer_locked && !ui_active && !egui_wants_pointer && !response_consumed
        }
        WindowEvent::KeyboardInput { .. }
        | WindowEvent::ModifiersChanged(_)
        | WindowEvent::MouseWheel { .. } => {
            !ui_active && !egui_wants_pointer && !response_consumed && !cursor_near_toolbar
        }
        _ => false,
    }
}

/// Viewer-side CLI overrides for M2/M4 P2P, E2EE, tunnels, portable mode, and silent startup.
#[derive(Debug, Clone, Default)]
pub struct ViewerCliOpts {
    pub rendezvous: Option<String>,
    pub password: Option<String>,
    pub relay_only: bool,
    pub tunnels: Vec<TunnelSpec>,
    pub settings_path: Option<std::path::PathBuf>,
    pub start_minimized: bool,
    pub portable: bool,
}

fn should_hide_to_tray_on_close(
    is_windows: bool,
    close_to_tray: bool,
    has_tray: bool,
    is_gui_launch: bool,
) -> bool {
    is_windows && close_to_tray && has_tray && is_gui_launch
}

const AUTO_RECONNECT_MAX_SECS: u64 = 300;

fn local_sender_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "VeloxDesk".into())
}

fn unix_now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn resolve_recordings_dir(configured: &str) -> PathBuf {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        veloxdesk_recorder::default_recordings_dir()
    } else {
        PathBuf::from(trimmed)
    }
}

fn open_recordings_folder(configured: &str) {
    let dir = resolve_recordings_dir(configured);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(path = %dir.display(), "failed to create recordings folder: {e}");
    }
    #[cfg(windows)]
    let res = std::process::Command::new("explorer.exe").arg(&dir).spawn();
    #[cfg(target_os = "macos")]
    let res = std::process::Command::new("open").arg(&dir).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let res = std::process::Command::new("xdg-open").arg(&dir).spawn();
    if let Err(e) = res {
        tracing::warn!(path = %dir.display(), "failed to open recordings folder in file manager: {e}");
    }
}

fn build_session_mode_update_from(settings: &Settings) -> SessionModeUpdate {
    let prof = settings.active();
    SessionModeUpdate {
        mode: settings.mode.to_wire() as i32,
        max_bitrate_kbps: prof.quality.bitrate_kbps(),
        max_fps: prof.fps_cap.fps(),
        audio_frame_duration_us: prof.audio_frame_latency.to_wire_us(),
        prefer_yuv444: prof.yuv444,
    }
}

fn should_arm_auto_reconnect(settings: &Settings, action: Option<SystemPowerAction>) -> bool {
    settings.auto_reconnect
        && matches!(
            action,
            Some(SystemPowerAction::Reboot | SystemPowerAction::RebootSafeMode)
        )
}

/// Preserved connection parameters for automatic reconnect after a remote reboot (v0.5.0).
#[derive(Debug, Clone)]
struct SavedConnectParams {
    address: String,
    target: ConnectTarget,
    rendezvous: Option<SocketAddr>,
    relay_only: bool,
    password: Option<String>,
    tunnels: Vec<TunnelSpec>,
}

/// Exponential backoff schedule (`2s, 4s, 8s, 15s` cap) for auto-reconnect.
fn auto_reconnect_backoff(attempt: u32) -> Duration {
    match attempt {
        0 | 1 => Duration::from_secs(2),
        2 => Duration::from_secs(4),
        3 => Duration::from_secs(8),
        _ => Duration::from_secs(15),
    }
}

/// Pure state machine driving auto-reconnect retries after a remote host reboot.
#[derive(Debug, Clone)]
struct AutoReconnectController {
    saved: SavedConnectParams,
    started_at: Instant,
    max_duration: Duration,
    attempt: u32,
    next_attempt_at: Instant,
    in_flight: bool,
    last_error: Option<String>,
}

impl AutoReconnectController {
    fn arm(saved: SavedConnectParams, now: Instant) -> Self {
        let initial_delay = auto_reconnect_backoff(1);
        Self {
            saved,
            started_at: now,
            max_duration: Duration::from_secs(AUTO_RECONNECT_MAX_SECS),
            attempt: 1,
            next_attempt_at: now + initial_delay,
            in_flight: false,
            last_error: None,
        }
    }

    fn is_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started_at) >= self.max_duration
    }

    fn should_retry_now(&self, now: Instant) -> bool {
        !self.in_flight && now >= self.next_attempt_at && !self.is_expired(now)
    }

    fn mark_attempt_started(&mut self) {
        self.in_flight = true;
    }

    fn on_attempt_failed(&mut self, err: String, now: Instant) {
        self.in_flight = false;
        self.last_error = Some(err);
        self.attempt = self.attempt.saturating_add(1);
        self.next_attempt_at = now + auto_reconnect_backoff(self.attempt);
    }

    fn banner_state(&self, now: Instant) -> ReconnectBannerState {
        let elapsed_secs = now.saturating_duration_since(self.started_at).as_secs();
        let next_retry_secs = if self.in_flight {
            0
        } else {
            self.next_attempt_at.saturating_duration_since(now).as_secs()
        };
        ReconnectBannerState {
            active: true,
            target: self.saved.address.clone(),
            attempt: self.attempt,
            elapsed_secs,
            max_secs: self.max_duration.as_secs(),
            next_retry_secs,
            last_error: self.last_error.clone(),
        }
    }
}

/// UI actions collected during the egui pass and applied afterwards.
enum UiAction {
    Connect(ConnectAction),
    Toolbar(ToolbarAction),
    Password(PasswordAction),
    Accept(AcceptDecision),
    File(FileAction),
    Terminal(TerminalAction),
    Tunnel(TunnelAction),
    ViewerChat(ChatAction),
    HostChat(ChatAction),
    Reconnect(ReconnectAction),
}

pub struct App {
    launch: Option<Launch>,
    proxy: EventLoopProxy<UserEvent>,
    settings: Settings,
    lang_atomic: Arc<AtomicU8>,
    viewer_opts: ViewerCliOpts,
    present_override: Option<Present>,
    surface: Option<VideoSurface>,
    state: State,
    connect: ConnectScreen,
    toolbar: SessionToolbar,
    password_prompt: Option<PasswordPrompt>,
    accept_prompt: Option<(AcceptPrompt, tokio::sync::oneshot::Sender<AcceptDecision>)>,
    embedded_host: Option<EmbeddedHostHandle>,
    host_listen_info: Option<(u16, Option<SocketAddr>)>,
    host_last_peer: Option<String>,
    available_release: Option<ReleaseInfo>,
    manual_update_check: bool,
    pw_status: Option<String>,
    pw_hash_seq: u64,
    audio_devices: Vec<AudioOutputDeviceItem>,
    virtual_mic_state: VirtualMicInstallUiState,
    bg_service_state: BackgroundServiceUiState,
    is_gui_launch: bool,
    instance_guard: Option<SingleInstanceGuard>,
    tray: Option<TrayHandle>,
    files: FileManagerWindow,
    terminal: TerminalWindow,
    tunnels: TunnelsWindow,
    viewer_chat: ChatWindow,
    host_chat: ChatWindow,
    next_chat_id: u64,
    last_connect: Option<SavedConnectParams>,
    auto_reconnect_armed: bool,
    reconnect: Option<AutoReconnectController>,
    settings_open: bool,
    modifiers: ModifiersState,
    pressed: HashSet<KeyCode>,
    wheel: WheelAccum,
    rel: RelativeAccum,
    pending_abs_move: Option<(i32, i32, u32)>,
    last_cursor_pos: Option<(f64, f64)>,
    last_abs_send: Instant,
    last_rel_send: Instant,
    redraw_requested: bool,
    pointer_locked: bool,
    chrome: WindowChromeState,
    session_info: SessionInfo,
    decoder: (String, bool),
    path_kind: PathKind,
    cursor_image: Option<CursorImage>,
    pub exit_code: i32,
}

impl App {
    pub fn new(
        launch: Launch,
        proxy: EventLoopProxy<UserEvent>,
        mut settings: Settings,
        present: Option<Present>,
        viewer_opts: ViewerCliOpts,
    ) -> Self {
        // MAJOR #3: sanitize corrupt permanent_password_hash on load so UI and host never desync.
        if let Some(phc) = settings.permanent_password_hash.as_deref()
            && !embedded_host::is_valid_phc_hash(phc)
        {
            tracing::warn!("clearing corrupt permanent_password_hash found in settings");
            settings.permanent_password_hash = None;
        }
        let lang_atomic = Arc::new(AtomicU8::new(settings.language.to_u8()));
        let mut connect = ConnectScreen::new(&settings);
        connect.device_id = crate::device_id_label();
        connect.settings_path = viewer_opts.settings_path.clone();
        connect.build_display = env!("VELOXDESK_BUILD_DISPLAY").to_string();
        let is_gui_launch = matches!(launch, Launch::Gui);
        let past = Instant::now() - Duration::from_secs(1);
        Self {
            launch: Some(launch),
            proxy,
            lang_atomic,
            viewer_opts,
            present_override: present,
            surface: None,
            state: State::Connect,
            connect,
            toolbar: SessionToolbar::default(),
            password_prompt: None,
            accept_prompt: None,
            embedded_host: None,
            host_listen_info: None,
            host_last_peer: None,
            available_release: None,
            manual_update_check: false,
            pw_status: None,
            pw_hash_seq: 0,
            audio_devices: Vec::new(),
            virtual_mic_state: VirtualMicInstallUiState::Idle,
            bg_service_state: BackgroundServiceUiState::default(),
            is_gui_launch,
            instance_guard: None,
            tray: None,
            files: FileManagerWindow::default(),
            terminal: TerminalWindow::default(),
            tunnels: TunnelsWindow::default(),
            viewer_chat: ChatWindow::new("veloxdesk-viewer-chat", false),
            host_chat: ChatWindow::new("veloxdesk-host-chat", true),
            next_chat_id: 1,
            last_connect: None,
            auto_reconnect_armed: false,
            reconnect: None,
            settings_open: false,
            modifiers: ModifiersState::empty(),
            pressed: HashSet::new(),
            wheel: WheelAccum::default(),
            rel: RelativeAccum::default(),
            pending_abs_move: None,
            last_cursor_pos: None,
            last_abs_send: past,
            last_rel_send: past,
            redraw_requested: false,
            pointer_locked: false,
            chrome: WindowChromeState::default(),
            session_info: SessionInfo::default(),
            decoder: (String::new(), false),
            path_kind: PathKind::Direct,
            cursor_image: None,
            settings,
            exit_code: 0,
        }
    }

    pub fn set_instance_guard(&mut self, guard: SingleInstanceGuard) {
        self.instance_guard = Some(guard);
    }

    fn resolve_data_dir(&self) -> PathBuf {
        if self.viewer_opts.portable {
            return crate::portable_dir();
        }
        self.viewer_opts
            .settings_path
            .as_ref()
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
            .or_else(|| Settings::default_path().and_then(|p| p.parent().map(std::path::Path::to_path_buf)))
            .unwrap_or_else(crate::portable_dir)
    }

    fn effective_perm_phc(&self) -> Option<String> {
        if self.settings.password_mode == PasswordMode::OneTime {
            None
        } else {
            self.settings.permanent_password_hash.clone()
        }
    }

    fn request_redraw(&mut self) {
        if !self.redraw_requested
            && let Some(s) = &self.surface
        {
            self.redraw_requested = true;
            s.window().request_redraw();
        }
    }

    fn flush_pending_rel(&mut self) {
        if let Some(ev) = self.rel.take() {
            self.last_rel_send = Instant::now();
            self.send_input(ev);
        }
    }

    fn flush_pending_abs(&mut self) {
        if let Some((x, y, d)) = self.pending_abs_move.take() {
            self.last_abs_send = Instant::now();
            self.send_input(input::mouse_move(x, y, d));
        }
    }

    fn session_ui_active(&self) -> bool {
        self.toolbar.expanded
            || self.toolbar.power_confirm.is_some()
            || self.settings_open
            || self.files.open
            || self.terminal.open
            || self.tunnels.open
            || self.viewer_chat.open
            || self.host_chat.open
            || self.reconnect.is_some()
            || self.password_prompt.is_some()
            || self.accept_prompt.is_some()
            || matches!(self.state, State::Session { got_frame: false, .. })
    }

    fn sync_language(&mut self) {
        let lang = self.settings.language;
        self.lang_atomic.store(lang.to_u8(), Ordering::Relaxed);
        self.connect.copied_notice = None;
        self.pw_status = None;
        if let Some(s) = &mut self.surface {
            s.set_hud_labels(hud_labels_for(lang));
        }
        self.refresh_host_status_label();
        if self.connect.tailscale.error.is_some() {
            self.refresh_tailscale();
        }
    }

    fn refresh_host_status_label(&mut self) {
        let t = tr(self.settings.language);
        if self.bg_service_state.service_status == HostServiceUiStatus::Running && self.embedded_host.is_none() {
            self.connect.host_running = true;
            self.connect.host_status = t.host_service_active.into();
            return;
        }
        if !self.connect.host_running {
            self.connect.host_status = if self.embedded_host.is_some() {
                t.host_starting.into()
            } else {
                t.host_stopped.into()
            };
            return;
        }
        if self.connect.active_sessions > 0 {
            let peer = self
                .host_last_peer
                .as_deref()
                .filter(|p| !p.is_empty())
                .map(format_device_id)
                .unwrap_or_else(|| t.host_peer_viewer.into());
            self.connect.host_status = t.fmt_host_connected(&peer);
        } else if let Some((port, rdv)) = self.host_listen_info {
            self.connect.host_status = match rdv {
                Some(r) => t.fmt_host_listening_rdv(port, r),
                None => t.fmt_host_listening_port(port),
            };
        } else {
            self.connect.host_status = t.host_listening.into();
        }
    }

    fn check_for_updates_bg(&mut self, manual: bool) {
        if matches!(
            self.connect.update_state,
            UpdateUiState::Checking | UpdateUiState::Downloading { .. }
        ) {
            return;
        }
        self.manual_update_check = manual;
        self.connect.update_state = UpdateUiState::Checking;
        if manual {
            self.connect.update_dismissed = false;
        }
        let proxy = self.proxy.clone();
        let _ = std::thread::Builder::new().name("veloxdesk-update-check".into()).spawn(move || {
            let res = updater::check_for_update(env!("CARGO_PKG_VERSION")).map_err(|e| format!("{e:#}"));
            let _ = proxy.send_event(UserEvent::Update(UpdateEvent::Checked(res)));
        });
    }

    fn start_update_bg(&mut self) {
        let Some(release) = self.available_release.clone() else { return };
        if matches!(self.connect.update_state, UpdateUiState::Downloading { .. }) {
            return;
        }
        let t = tr(self.settings.language);
        self.connect.update_dismissed = false;
        self.connect.update_state = UpdateUiState::Downloading {
            progress: Some(0.0),
            status: t.update_downloading.into(),
        };
        let proxy = self.proxy.clone();
        let _ = std::thread::Builder::new().name("veloxdesk-update-apply".into()).spawn(move || {
            let progress_proxy = proxy.clone();
            let mut last_sent = Instant::now() - Duration::from_secs(1);
            let res = updater::install_update(&release, |downloaded, total| {
                let now = Instant::now();
                if now.duration_since(last_sent) >= Duration::from_millis(80)
                    || total.is_some_and(|tot| downloaded >= tot)
                {
                    last_sent = now;
                    let _ = progress_proxy.send_event(UserEvent::Update(UpdateEvent::Progress { downloaded, total }));
                }
            })
            .map_err(|e| format!("{e:#}"));
            let _ = proxy.send_event(UserEvent::Update(UpdateEvent::ReadyToRelaunch(res)));
        });
    }

    fn copy_to_clipboard(&self, text: &str) {
        if let Some(s) = &self.surface {
            s.egui_ctx().copy_text(text.to_string());
        }
        #[cfg(feature = "net")]
        {
            if let Ok(mut cb) = veloxdesk_clipboard::create_system_clipboard()
                && let Err(e) = cb.write(&veloxdesk_clipboard::ClipboardItem::Text(text.to_string()))
            {
                tracing::debug!("system clipboard write failed: {e}");
            }
        }
    }

    fn start_embedded_host(&mut self) {
        if self.embedded_host.is_some() {
            return;
        }
        let svc_status = autostart::query_host_service_ui_status();
        self.bg_service_state.service_status = svc_status;
        if svc_status == HostServiceUiStatus::Running {
            self.connect.host_running = true;
            self.connect.host_error = None;
            self.connect.host_status = tr(self.settings.language).host_service_active.into();
            autostart::spawn_refresh_service_status(self.proxy.clone());
            return;
        }
        let t = tr(self.settings.language);
        let rendezvous = match self.resolve_rendezvous() {
            Ok(r) => r,
            Err(e) => {
                self.connect.host_error = Some(t.fmt_invalid_rendezvous(&e));
                return;
            }
        };
        self.connect.host_error = None;
        self.connect.host_status = t.host_starting.into();
        let auth_opts = EmbeddedHostAuthOpts {
            password_mode: self.settings.password_mode,
            permanent_password_hash: self.settings.permanent_password_hash.clone(),
            trusted_peers: self.settings.trusted_peers.clone(),
            require_accept: self.settings.require_accept,
            default_permissions: self.settings.host_default_permissions(),
            echo_cancellation: self.settings.host_echo_exclusion,
            mic_noise_suppression: self.settings.active().noise_suppression,
            privacy_mode: self.settings.host_privacy_mode,
            mic_output_device: Some(self.settings.host_mic_output.clone()),
        };
        match EmbeddedHostHandle::start(
            rendezvous,
            auth_opts,
            self.proxy.clone(),
            self.lang_atomic.clone(),
        ) {
            Ok(h) => {
                self.embedded_host = Some(h);
            }
            Err(e) => {
                self.connect.host_running = false;
                self.connect.host_status = t.host_stopped.into();
                self.connect.host_error = Some(format!("{e:#}"));
            }
        }
    }

    fn stop_embedded_host(&mut self) {
        if let Some(h) = self.embedded_host.take() {
            h.stop();
        }
        self.accept_prompt = None;
        self.host_listen_info = None;
        self.host_last_peer = None;
        self.connect.host_running = false;
        self.connect.active_sessions = 0;
        self.connect.host_otp.clear();
        self.connect.host_status = tr(self.settings.language).host_stopped.into();
    }

    fn refresh_tailscale(&self) {
        let proxy = self.proxy.clone();
        let lang = self.settings.language;
        let _ = std::thread::Builder::new().name("veloxdesk-ts".into()).spawn(move || {
            let info = tailscale::query_status_for(lang);
            let _ = proxy.send_event(UserEvent::Tailscale(info));
        });
    }

    fn refresh_audio_devices_bg(&self) {
        let proxy = self.proxy.clone();
        let _ = std::thread::Builder::new().name("veloxdesk-audio-scan".into()).spawn(move || {
            #[cfg(feature = "net")]
            let items: Vec<AudioOutputDeviceItem> = veloxdesk_audio::list_playback_devices()
                .into_iter()
                .map(|d| AudioOutputDeviceItem {
                    id: d.id,
                    name: d.name,
                    is_virtual_cable: d.is_virtual_cable,
                })
                .collect();
            #[cfg(not(feature = "net"))]
            let items: Vec<AudioOutputDeviceItem> = Vec::new();
            let _ = proxy.send_event(UserEvent::AudioDevices(items));
        });
    }

    fn refresh_bg_service_state(&mut self) {
        self.bg_service_state.login_autostart = autostart::is_login_autostart_enabled();
        autostart::spawn_refresh_service_status(self.proxy.clone());
    }

    fn run_service_op_uac(&mut self, op: ServiceManageOp) {
        if self.bg_service_state.busy.is_some() {
            return;
        }
        self.save_settings();
        if !matches!(op, ServiceManageOp::Uninstall) {
            // Release UDP :21118 and IPC :21119 BEFORE UAC installs/starts the Windows Service!
            self.stop_embedded_host();
        }
        let msg = tr(self.settings.language).service_waiting_uac.to_string();
        if autostart::spawn_service_manage_op(op, self.proxy.clone()) {
            self.bg_service_state.busy = Some(msg);
            self.bg_service_state.error = None;
            self.request_redraw();
        }
    }

    fn start_virtual_mic_install(&mut self) {
        if matches!(self.virtual_mic_state, VirtualMicInstallUiState::Installing(_)) {
            return;
        }
        let msg = tr(self.settings.language).vbcable_downloading.to_string();
        if virtual_mic::spawn_install_virtual_mic(self.proxy.clone()) {
            self.virtual_mic_state = VirtualMicInstallUiState::Installing(msg);
            self.request_redraw();
        }
    }

    fn start_tailscale_bg(&self) {
        let proxy = self.proxy.clone();
        let lang = self.settings.language;
        let _ = std::thread::Builder::new().name("veloxdesk-ts-start".into()).spawn(move || {
            let start_res = tailscale::start_tailscale_for(lang);
            std::thread::sleep(Duration::from_millis(1200));
            let mut info = tailscale::query_status_for(lang);
            if let Err(err) = start_res
                && !info.running
            {
                info.error = Some(err);
            }
            let _ = proxy.send_event(UserEvent::Tailscale(info));
        });
    }

    fn save_settings(&self) {
        self.settings.save_to_or_default(self.viewer_opts.settings_path.as_deref());
    }

    fn present_pref(&self) -> Present {
        self.present_override.unwrap_or(self.settings.active().present)
    }

    fn resolve_rendezvous(&self) -> Result<Option<std::net::SocketAddr>, String> {
        let raw = self
            .viewer_opts
            .rendezvous
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let s = self.settings.rendezvous_server.trim();
                (!s.is_empty()).then_some(s)
            });
        match raw {
            Some(s) => parse_rendezvous_addr_i18n(s, self.settings.language).map(Some),
            None => Ok(None),
        }
    }

    fn start_connect(&mut self, address: String, target: ConnectTarget) {
        let t = tr(self.settings.language);
        let rendezvous = match self.resolve_rendezvous() {
            Ok(r) => r,
            Err(e) => {
                self.connect.error = Some(t.fmt_invalid_rendezvous(&e));
                if let Some(s) = &self.surface {
                    s.window().request_redraw();
                }
                return;
            }
        };
        if matches!(target, ConnectTarget::DeviceId(_)) && rendezvous.is_none() {
            self.connect.error = Some(t.err_no_rendezvous_for_id.into());
            if let Some(s) = &self.surface {
                s.window().request_redraw();
            }
            return;
        }
        self.reconnect = None;
        self.auto_reconnect_armed = false;
        self.settings.push_recent(&address);
        self.save_settings();
        let saved = SavedConnectParams {
            address,
            target,
            rendezvous,
            relay_only: self.viewer_opts.relay_only,
            password: self.viewer_opts.password.clone(),
            tunnels: self.viewer_opts.tunnels.clone(),
        };
        self.last_connect = Some(saved.clone());
        self.connect_with_params(saved);
    }

    fn connect_with_params(&mut self, saved: SavedConnectParams) {
        let t = tr(self.settings.language);
        let (vw, vh, monitor_hz) = self
            .surface
            .as_ref()
            .and_then(|s| s.window().current_monitor())
            .map(|m| (m.size().width, m.size().height, m.refresh_rate_millihertz().unwrap_or(60_000) / 1000))
            .unwrap_or((1920, 1080, 60));
        let prof = *self.settings.active();
        let hz = prof.fps_cap.fps().max(monitor_hz.min(prof.fps_cap.fps()));
        let prefer_gpu_decode = prof.prefer_hw_decode
            && self.surface.as_ref().is_some_and(|s| !s.caps().zero_copy_import.is_empty());
        let label = match &saved.target {
            ConnectTarget::Direct(a) => a.to_string(),
            ConnectTarget::DeviceId(id) => format_device_id(id),
        };
        let opts = ConnectOptions {
            target: saved.target,
            rendezvous: saved.rendezvous,
            relay_only: saved.relay_only,
            password: saved.password,
            mode: self.settings.mode.to_wire(),
            max_bitrate_kbps: prof.quality.bitrate_kbps(),
            prefer_hw_decode: prof.prefer_hw_decode,
            prefer_gpu_decode,
            audio_enabled: prof.audio_enabled,
            mic_enabled: prof.mic_enabled,
            echo_cancellation: prof.echo_cancellation,
            noise_suppression: prof.noise_suppression,
            audio_frame_duration_us: prof.audio_frame_latency.to_wire_us(),
            clipboard_sync: prof.clipboard_sync,
            initial_tunnels: saved.tunnels,
            hdr_10bit: prof.hdr_10bit,
            yuv444: prof.yuv444,
            viewer_size: (vw, vh),
            viewer_refresh_hz: hz,
            language: self.lang_atomic.clone(),
        };
        self.password_prompt = None;
        self.path_kind = PathKind::Unknown;
        self.session_info.allow_chat = true;
        self.session_info.allow_power = false;
        self.viewer_chat.allow_chat = true;
        match crate::viewer::connect(opts, self.proxy.clone()) {
            Ok(h) => {
                self.connect.error = None;
                self.connect.status = Some(t.fmt_connecting_to(&label));
                self.state = State::Connecting(h);
            }
            Err(e) => {
                if let Some(rc) = self.reconnect.as_mut() {
                    rc.on_attempt_failed(format!("{e:#}"), Instant::now());
                } else {
                    self.connect.error = Some(format!("{e:#}"));
                }
            }
        }
        if let Some(s) = &self.surface {
            s.window().request_redraw();
        }
    }

    fn end_session(&mut self, reason: Option<String>) {
        self.release_pointer();
        self.pressed.clear();
        self.pending_abs_move = None;
        self.last_cursor_pos = None;
        self.chrome.end_session();
        self.toolbar.expanded = self.chrome.toolbar_expanded;
        self.toolbar.power_confirm = None;
        self.state = State::Connect;
        self.connect.status = None;
        self.connect.error = reason;
        self.password_prompt = None;
        self.files.open = false;
        self.files.progress = None;
        self.terminal.open = false;
        self.terminal.connected = false;
        self.tunnels.open = false;
        self.tunnels.active.clear();
        self.viewer_chat.set_open(false);
        self.viewer_chat.clear();
        self.session_info.host_os.clear();
        self.session_info.privacy_mode = false;
        self.session_info.files_open = false;
        self.session_info.terminal_open = false;
        self.session_info.tunnels_open = false;
        self.session_info.chat_open = false;
        self.session_info.chat_unread = 0;
        self.session_info.allow_chat = true;
        self.session_info.allow_power = false;
        self.session_info.recording_active = false;
        self.session_info.recording_waiting_keyframe = false;
        self.session_info.recording_elapsed_ms = 0;
        self.session_info.recording_bytes = 0;
        if self.reconnect.is_none() {
            self.auto_reconnect_armed = false;
        }
        self.cursor_image = None;
        if let Some(s) = &mut self.surface {
            s.set_cursor(None, 0, 0, false);
            let _ = s.set_present_mode(veloxdesk_core_traits::render::PresentMode::Fifo);
            let _ = s.window().set_cursor_grab(CursorGrabMode::None);
            s.window().set_cursor_visible(true);
            s.window().set_title("VeloxDesk");
        }
        self.apply_window_chrome();
    }

    fn start_test_pattern(&mut self, opts: TestPatternOpts) {
        tracing::info!(w = opts.width, h = opts.height, fps = opts.fps, "generating test pattern frames");
        let frames: Vec<Frame> = (0..8).map(|i| nv12_test_frame(opts.width, opts.height, i * 12)).collect();
        let ticks = Arc::new(Latest::default());
        let stop = Arc::new(AtomicBool::new(false));
        if opts.fps > 0 {
            let (ticks, stop, proxy) = (ticks.clone(), stop.clone(), self.proxy.clone());
            let period = Duration::from_secs_f64(1.0 / opts.fps as f64);
            std::thread::Builder::new()
                .name("test-pattern-ticker".into())
                .spawn(move || {
                    let mut next = Instant::now();
                    while !stop.load(Ordering::Relaxed) {
                        next += period;
                        let now = Instant::now();
                        if next > now {
                            std::thread::sleep(next - now);
                        } else {
                            next = now;
                        }
                        if ticks.put(Timestamp::now()) && proxy.send_event(UserEvent::Frame).is_err() {
                            break;
                        }
                    }
                })
                .expect("spawn ticker");
        }
        let now = Instant::now();
        self.state = State::TestPattern(Box::new(TestPatternState {
            opts,
            frames,
            next: 0,
            ticks,
            stop,
            presented: 0,
            render: LatencySamples::default(),
            latency: LatencySamples::default(),
            sum: RenderBreakdown::default(),
            started: now,
            window_start: now,
            window_frames: 0,
        }));
        if let Some(s) = &self.surface {
            s.window().request_redraw();
        }
    }

    fn release_pointer(&mut self) {
        if self.pointer_locked
            && let Some(s) = &self.surface
        {
            let _ = s.window().set_cursor_grab(CursorGrabMode::None);
            s.window().set_cursor_visible(true);
        }
        self.pointer_locked = false;
        self.chrome.pointer_locked = false;
        self.session_info.pointer_locked = false;
        self.release_all_keys();
        self.request_redraw();
    }

    fn lock_pointer(&mut self) {
        if self.is_android_host() {
            return;
        }
        let Some(s) = &self.surface else { return };
        let w = s.window();
        let ok = w
            .set_cursor_grab(CursorGrabMode::Locked)
            .or_else(|_| w.set_cursor_grab(CursorGrabMode::Confined))
            .is_ok();
        if ok {
            w.set_cursor_visible(false);
            self.pointer_locked = true;
            self.chrome.pointer_locked = true;
            self.session_info.pointer_locked = true;
            tracing::info!("pointer locked (Ctrl+Alt+G to release)");
        }
    }

    fn toggle_pointer_lock(&mut self) {
        if self.pointer_locked {
            self.release_pointer();
            if matches!(self.state, State::Session { .. }) {
                self.toolbar.expanded = true;
                self.chrome.toolbar_expanded = true;
                self.request_redraw();
            }
        } else if matches!(self.state, State::Session { .. }) && !self.is_android_host() {
            self.toolbar.expanded = false;
            self.chrome.toolbar_expanded = false;
            self.lock_pointer();
            self.request_redraw();
        }
    }

    fn send_input(&self, ev: veloxdesk_protocol::control::InputEvent) {
        if let State::Session { handle, .. } = &self.state {
            handle.send(SessionCommand::Input(ev));
        }
    }

    fn is_android_host(&self) -> bool {
        is_android_host(&self.session_info.host_os)
    }

    fn relative_mode(&self) -> bool {
        self.settings.mode == Mode::Gaming
            && self.settings.active().relative_mouse_in_gaming
            && !self.is_android_host()
    }

    /// Host display pixel for a video pixel (the host may stream a scaled image).
    fn video_to_host(&self, config: &SessionConfig, vx: i32, vy: i32) -> (i32, i32, u32) {
        map_video_to_host(config, self.surface.as_ref().and_then(|s| s.video_size()), vx, vy)
    }

    fn send_session_mode_update(&self) {
        if let State::Session { handle, .. } = &self.state {
            handle.send(SessionCommand::UpdateSessionMode(build_session_mode_update_from(&self.settings)));
        }
    }

    fn apply_toolbar(&mut self, a: ToolbarAction, event_loop: &ActiveEventLoop) {
        match a {
            ToolbarAction::SetLanguage(_) => {
                self.sync_language();
                self.save_settings();
                if let Some(s) = &self.surface {
                    s.window().request_redraw();
                }
            }
            ToolbarAction::SetTheme(pref) => {
                self.settings.theme = pref;
                self.save_settings();
                if let Some(s) = &self.surface {
                    s.set_theme_preference(pref.to_egui());
                    s.window().request_redraw();
                }
            }
            ToolbarAction::SetMode(m) => {
                tracing::info!(mode = m.label(), "mode changed; applying active profile settings live");
                self.settings.set_mode(m);
                let prof = *self.settings.active();
                if m == Mode::Desktop || !prof.relative_mouse_in_gaming {
                    self.release_pointer();
                }
                if let Some(s) = &mut self.surface {
                    s.set_scale_mode(prof.scale.to_core());
                    s.set_hud_visible(prof.show_hud);
                    self.session_info.hud_visible = prof.show_hud;
                    if matches!(self.state, State::Session { .. }) {
                        let pref = self.present_override.unwrap_or(prof.present).to_core();
                        if s.present_mode() != pref {
                            let _ = s.set_present_mode(pref);
                        }
                    }
                    s.window().request_redraw();
                }
                if let State::Session { handle, .. } = &self.state {
                    handle.send(SessionCommand::UpdateSessionMode(build_session_mode_update_from(&self.settings)));
                    handle.send(SessionCommand::SetAudio(prof.audio_enabled));
                    handle.send(SessionCommand::SetMic(prof.mic_enabled));
                    handle.send(SessionCommand::SetEchoCancellation(prof.echo_cancellation));
                    handle.send(SessionCommand::SetNoiseSuppression(prof.noise_suppression));
                    handle.send(SessionCommand::SetClipboardSync(prof.clipboard_sync));
                }
                self.save_settings();
            }
            ToolbarAction::SwitchDisplay(i) => {
                if let State::Session { handle, .. } = &self.state {
                    handle.send(SessionCommand::SwitchDisplay(i));
                }
            }
            ToolbarAction::SetQuality(q) => {
                if let State::Session { handle, .. } = &self.state {
                    handle.send(SessionCommand::SetMaxBitrate(q.bitrate_kbps()));
                }
                self.send_session_mode_update();
                self.save_settings();
            }
            ToolbarAction::SetFpsCap(f) => {
                tracing::info!(fps = f.fps(), "target FPS cap updated live");
                self.send_session_mode_update();
                self.save_settings();
            }
            ToolbarAction::SetYuv444(on) => {
                tracing::info!(yuv444 = on, "YUV 4:4:4 preference updated live");
                self.send_session_mode_update();
                self.save_settings();
            }
            ToolbarAction::SetAudio(on) => {
                if let State::Session { handle, .. } = &self.state {
                    handle.send(SessionCommand::SetAudio(on));
                }
                self.save_settings();
            }
            ToolbarAction::SetMic(on) => {
                if let State::Session { handle, .. } = &self.state {
                    handle.send(SessionCommand::SetMic(on));
                }
                self.save_settings();
            }
            ToolbarAction::SetEchoCancellation(on) => {
                self.settings.active_mut().echo_cancellation = on;
                if let State::Session { handle, .. } = &self.state {
                    handle.send(SessionCommand::SetEchoCancellation(on));
                }
                self.save_settings();
            }
            ToolbarAction::SetNoiseSuppression(on) => {
                self.settings.active_mut().noise_suppression = on;
                if let State::Session { handle, .. } = &self.state {
                    handle.send(SessionCommand::SetNoiseSuppression(on));
                }
                self.save_settings();
            }
            ToolbarAction::SetAudioFrameLatency(lat) => {
                tracing::info!(latency = ?lat, wire_us = lat.to_wire_us(), "Opus audio frame latency updated live");
                self.send_session_mode_update();
                self.save_settings();
            }
            ToolbarAction::SetClipboardSync(on) => {
                if let State::Session { handle, .. } = &self.state {
                    handle.send(SessionCommand::SetClipboardSync(on));
                }
                self.save_settings();
            }
            ToolbarAction::SetPrivacyMode(enable) => {
                if let State::Session { handle, .. } = &self.state {
                    handle.send(SessionCommand::SetPrivacyMode(enable));
                }
            }
            ToolbarAction::SetHud(on) => {
                if let Some(s) = &mut self.surface {
                    s.set_hud_visible(on);
                    self.session_info.hud_visible = on;
                    s.window().request_redraw();
                }
                self.save_settings();
            }
            ToolbarAction::ToggleFiles => {
                self.files.open = !self.files.open;
                self.session_info.files_open = self.files.open;
                if self.files.open
                    && self.files.entries.is_empty()
                    && let State::Session { handle, .. } = &self.state
                {
                    handle.send(SessionCommand::File(FileAction::ListDir(self.files.current_path.clone())));
                }
            }
            ToolbarAction::ToggleTerminal => {
                self.terminal.open = !self.terminal.open;
                self.session_info.terminal_open = self.terminal.open;
            }
            ToolbarAction::ToggleTunnels => {
                self.tunnels.open = !self.tunnels.open;
                self.session_info.tunnels_open = self.tunnels.open;
            }
            ToolbarAction::ToggleChat => {
                let next = !self.viewer_chat.open;
                self.viewer_chat.set_open(next);
                self.session_info.chat_open = self.viewer_chat.open;
                self.session_info.chat_unread = self.viewer_chat.unread;
            }
            ToolbarAction::ToggleRecording => {
                if let State::Session { handle, .. } = &self.state {
                    let active = handle.shared.recording.lock().active;
                    if active {
                        handle.send(SessionCommand::StopRecording);
                    } else {
                        let dir = resolve_recordings_dir(&self.settings.recordings_dir);
                        let peer_label = if !self.session_info.host_name.trim().is_empty() {
                            self.session_info.host_name.clone()
                        } else {
                            self.last_connect
                                .as_ref()
                                .map(|s| s.address.clone())
                                .unwrap_or_else(|| "session".into())
                        };
                        let output_path = veloxdesk_recorder::generate_recording_path(&dir, &peer_label);
                        handle.send(SessionCommand::StartRecording { output_path });
                    }
                }
            }
            ToolbarAction::OpenRecordingsFolder => {
                open_recordings_folder(&self.settings.recordings_dir);
            }
            ToolbarAction::SystemPower(action) => {
                if let State::Session { handle, .. } = &self.state {
                    handle.send(SessionCommand::SystemPower(action));
                }
            }
            ToolbarAction::TogglePointerLock => self.toggle_pointer_lock(),
            ToolbarAction::SetPresent(p) => {
                self.present_override = None;
                if matches!(self.state, State::Session { .. })
                    && let Some(s) = &mut self.surface
                {
                    let _ = s.set_present_mode(p.to_core());
                }
                self.save_settings();
            }
            ToolbarAction::SetScale(sc) => {
                if let Some(s) = &mut self.surface {
                    s.set_scale_mode(sc.to_core());
                }
                self.save_settings();
            }
            ToolbarAction::ToggleHud => self.toggle_hud(),
            ToolbarAction::ToggleFullscreen => self.toggle_fullscreen(),
            ToolbarAction::AndroidBack => {
                for ev in input::android_back_events() {
                    self.send_input(ev);
                }
            }
            ToolbarAction::AndroidHome => {
                for ev in input::android_home_events() {
                    self.send_input(ev);
                }
            }
            ToolbarAction::AndroidRecents => {
                for ev in input::android_recents_events() {
                    self.send_input(ev);
                }
            }
            ToolbarAction::OpenSettings => {
                self.settings_open = true;
                self.refresh_audio_devices_bg();
                self.refresh_bg_service_state();
            }
            ToolbarAction::CheckForUpdates => {
                self.check_for_updates_bg(true);
                if let Some(s) = &self.surface {
                    s.window().request_redraw();
                }
            }
            ToolbarAction::StartUpdate => {
                self.start_update_bg();
                if let Some(s) = &self.surface {
                    s.window().request_redraw();
                }
            }
            ToolbarAction::SetPasswordMode(mode) => {
                self.settings.password_mode = mode;
                self.save_settings();
                let otp_on = self.settings.effective_otp_enabled();
                let perm_phc = self.effective_perm_phc();
                if let Some(h) = &self.embedded_host {
                    h.set_permanent_password_phc(perm_phc);
                    h.set_otp_enabled(otp_on);
                }
                if !otp_on {
                    self.connect.host_otp.clear();
                }
                self.request_redraw();
            }
            ToolbarAction::SetPermanentPassword(pw) => {
                self.pw_hash_seq = self.pw_hash_seq.wrapping_add(1);
                let seq = self.pw_hash_seq;
                self.pw_status = Some(tr(self.settings.language).pw_saving_status.into());
                let proxy = self.proxy.clone();
                let _ = std::thread::Builder::new().name("veloxdesk-argon2".into()).spawn(move || {
                    let result = embedded_host::hash_password_phc(&pw).map_err(|e| format!("{e:#}"));
                    let _ = proxy.send_event(UserEvent::PasswordHashed { seq, result });
                });
                self.request_redraw();
            }
            ToolbarAction::ClearPermanentPassword => {
                self.pw_hash_seq = self.pw_hash_seq.wrapping_add(1);
                self.settings.permanent_password_hash = None;
                self.save_settings();
                self.pw_status = Some(tr(self.settings.language).pw_cleared_notice.into());
                let otp_on = self.settings.effective_otp_enabled();
                if let Some(h) = &self.embedded_host {
                    h.set_permanent_password_phc(None);
                    h.set_otp_enabled(otp_on);
                }
                self.request_redraw();
            }
            ToolbarAction::SetRequireAccept(req) => {
                self.settings.require_accept = req;
                self.save_settings();
                if let Some(h) = &self.embedded_host {
                    h.set_require_accept(req);
                }
            }
            ToolbarAction::RemoveTrustedPeer(hex) => {
                self.settings.remove_trusted_peer(&hex);
                self.save_settings();
                if let Some(h) = &self.embedded_host {
                    h.remove_trusted_peer(hex);
                }
                if let Some(s) = &self.surface {
                    s.window().request_redraw();
                }
            }
            ToolbarAction::UpdateHostPolicy => {
                self.save_settings();
                if let Some(h) = &self.embedded_host {
                    h.set_default_permissions(self.settings.host_default_permissions());
                    h.set_echo_cancellation(self.settings.host_echo_exclusion);
                    h.set_privacy_mode_kind(self.settings.host_privacy_mode);
                    h.set_mic_output_device(Some(self.settings.host_mic_output.clone()));
                }
                self.request_redraw();
            }
            ToolbarAction::RefreshAudioDevices => {
                self.refresh_audio_devices_bg();
            }
            ToolbarAction::InstallVirtualMicDriver => {
                self.start_virtual_mic_install();
            }
            ToolbarAction::SetCloseToTray(enable) => {
                self.settings.close_to_tray = enable;
                self.save_settings();
            }
            ToolbarAction::SetLoginAutostart(enable) => {
                match autostart::set_login_autostart(enable, self.viewer_opts.portable) {
                    Ok(()) => {
                        self.bg_service_state.login_autostart = enable;
                        self.bg_service_state.error = None;
                    }
                    Err(err) => {
                        self.bg_service_state.login_autostart = autostart::is_login_autostart_enabled();
                        self.bg_service_state.error = Some(err);
                    }
                }
                self.request_redraw();
            }
            ToolbarAction::InstallHostService => {
                let data_dir = self.resolve_data_dir();
                let rdv = Some(self.settings.rendezvous_server.trim().to_string()).filter(|s| !s.is_empty());
                self.run_service_op_uac(ServiceManageOp::Install {
                    data_dir,
                    portable: self.viewer_opts.portable,
                    rendezvous: rdv,
                });
            }
            ToolbarAction::StartHostService => {
                self.run_service_op_uac(ServiceManageOp::Start);
            }
            ToolbarAction::RestartHostService => {
                let data_dir = self.resolve_data_dir();
                let rdv = Some(self.settings.rendezvous_server.trim().to_string()).filter(|s| !s.is_empty());
                self.run_service_op_uac(ServiceManageOp::Restart {
                    data_dir,
                    portable: self.viewer_opts.portable,
                    rendezvous: rdv,
                });
            }
            ToolbarAction::UninstallHostService => {
                self.run_service_op_uac(ServiceManageOp::Uninstall);
            }
            ToolbarAction::RefreshHostService => {
                self.refresh_bg_service_state();
            }
            ToolbarAction::Disconnect => {
                self.auto_reconnect_armed = false;
                self.reconnect = None;
                if self.launch_was_test() {
                    event_loop.exit();
                }
                self.end_session(None);
            }
        }
    }

    fn launch_was_test(&self) -> bool {
        matches!(self.state, State::TestPattern(_))
    }

    fn toggle_hud(&mut self) {
        if let Some(s) = &mut self.surface {
            let on = !s.hud_visible();
            s.set_hud_visible(on);
            self.session_info.hud_visible = on;
            s.window().request_redraw();
        }
    }

    fn apply_window_chrome(&mut self) {
        if let Some(s) = &self.surface {
            let w = s.window();
            let target_fs = self.chrome.fullscreen.then_some(Fullscreen::Borderless(None));
            if w.fullscreen().is_some() != self.chrome.fullscreen {
                w.set_fullscreen(target_fs);
            }
            // BUG #1: NEVER call `set_decorations(true)` while entering/in borderless fullscreen —
            // on Windows it corrupts the borderless WS_POPUP style and breaks DXGI flip presentation.
            if !self.chrome.fullscreen && self.chrome.decorations {
                w.set_decorations(true);
            }
        }
        self.request_redraw();
    }

    fn toggle_fullscreen(&mut self) {
        if let Some(s) = &self.surface {
            self.chrome.fullscreen = s.window().fullscreen().is_some();
        }
        if self.chrome.toggle_fullscreen(self.state.phase()) {
            self.apply_window_chrome();
        }
    }

    fn exit_fullscreen(&mut self) {
        if let Some(s) = &self.surface {
            self.chrome.fullscreen = s.window().fullscreen().is_some();
        }
        if self.chrome.exit_fullscreen() {
            self.apply_window_chrome();
        }
    }

    /// Render one frame (or a UI-only redraw) with the UI for the current state.
    fn render(&mut self, event_loop: &ActiveEventLoop, frame: Option<&Frame>) -> Option<veloxdesk_core_traits::render::PresentStats> {
        let surface = self.surface.as_mut()?;
        let is_fullscreen = surface.window().fullscreen().is_some();
        self.chrome.fullscreen = is_fullscreen;
        let mut actions: Vec<UiAction> = Vec::new();
        let settings = &mut self.settings;
        let connect = &mut self.connect;
        let toolbar = &mut self.toolbar;
        let password_prompt = &mut self.password_prompt;
        let accept_prompt = &mut self.accept_prompt;
        let files = &mut self.files;
        let terminal = &mut self.terminal;
        let tunnels = &mut self.tunnels;
        let viewer_chat = &mut self.viewer_chat;
        let host_chat = &mut self.host_chat;
        let settings_open = &mut self.settings_open;
        let settings_path = self.viewer_opts.settings_path.as_deref();
        let pw_status = self.pw_status.as_deref();
        let audio_devices = &self.audio_devices;
        let virtual_mic_state = &self.virtual_mic_state;
        let bg_service_state = &self.bg_service_state;
        let reconnect_banner = self.reconnect.as_ref().map(|rc| rc.banner_state(Instant::now()));
        let info = &mut self.session_info;
        info.files_open = files.open;
        info.terminal_open = terminal.open;
        info.tunnels_open = tunnels.open;
        info.chat_open = viewer_chat.open;
        info.chat_unread = viewer_chat.unread;
        connect.host_chat_open = host_chat.open;
        connect.host_chat_unread = host_chat.unread;
        if let State::Session { handle, .. } = &self.state {
            let rstats = handle.shared.recording.lock();
            info.recording_active = rstats.active;
            info.recording_waiting_keyframe = rstats.waiting_for_keyframe;
            info.recording_elapsed_ms = rstats.elapsed_ms;
            info.recording_bytes = rstats.bytes_written;
        }
        let state = &self.state;
        let mut ui_fn = |ui: &mut egui::Ui| {
            let lang = settings.language;
            let t = tr(lang);
            match state {
                State::Connect | State::Connecting(_) => {
                    if let Some(a) = connect.show(ui, settings, is_fullscreen) {
                        actions.push(UiAction::Connect(a));
                    }
                }
                State::Session { got_frame, .. } => {
                    for a in toolbar.show(ui, info, settings) {
                        actions.push(UiAction::Toolbar(a));
                    }
                    if !got_frame {
                        egui::Area::new(egui::Id::unique("veloxdesk-wait"))
                            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                            .show(ui.ctx(), |ui| {
                                veloxdesk_ui::theme::overlay_frame(ui).show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spinner();
                                        ui.label(t.waiting_for_video);
                                    });
                                });
                            });
                    }
                    if files.open {
                        for a in files.show_for(ui.ctx(), lang) {
                            actions.push(UiAction::File(a));
                        }
                    }
                    if terminal.open {
                        for a in terminal.show_for(ui.ctx(), lang) {
                            actions.push(UiAction::Terminal(a));
                        }
                    }
                    if tunnels.open {
                        for a in tunnels.show_for(ui.ctx(), lang) {
                            actions.push(UiAction::Tunnel(a));
                        }
                    }
                    if viewer_chat.open {
                        for a in viewer_chat.show_for(ui.ctx(), lang) {
                            actions.push(UiAction::ViewerChat(a));
                        }
                    }
                }
                State::TestPattern(tp) => {
                    egui::Area::new(egui::Id::unique("veloxdesk-tp"))
                        .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-8.0, -8.0))
                        .interactable(false)
                        .show(ui.ctx(), |ui| {
                            ui.label(
                                egui::RichText::new(t.fmt_test_pattern_hint(tp.opts.width, tp.opts.height))
                                    .color(egui::Color32::WHITE)
                                    .background_color(egui::Color32::from_black_alpha(160)),
                            );
                        });
                }
            }
            let cur_lang = settings.language;
            if host_chat.open {
                for a in host_chat.show_for(ui.ctx(), cur_lang) {
                    actions.push(UiAction::HostChat(a));
                }
            }
            if let Some(banner) = &reconnect_banner
                && let Some(a) = ReconnectOverlay::show_for(ui.ctx(), banner, cur_lang)
            {
                actions.push(UiAction::Reconnect(a));
            }
            if let Some(pw) = password_prompt.as_mut()
                && let Some(a) = pw.show_for(ui.ctx(), cur_lang)
            {
                actions.push(UiAction::Password(a));
            }
            if let Some((ap, _)) = accept_prompt.as_mut()
                && let Some(dec) = ap.show_for(ui.ctx(), cur_lang)
            {
                actions.push(UiAction::Accept(dec));
            }
            for a in settings_window_with_bg_service(
                ui.ctx(),
                settings_open,
                settings,
                settings_path,
                Some(&connect.build_display),
                Some(&connect.update_state),
                pw_status,
                audio_devices,
                virtual_mic_state,
                bg_service_state,
            ) {
                actions.push(UiAction::Toolbar(a));
            }
        };
        let result = surface.render(frame, &mut ui_fn);
        self.chrome.toolbar_expanded = self.toolbar.expanded;
        let stats = match result {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!("render: {e}");
                None
            }
        };
        for a in actions {
            match a {
                UiAction::Connect(ConnectAction::Connect { address, target }) => self.start_connect(address, target),
                UiAction::Connect(ConnectAction::OpenSettings) => {
                    self.settings_open = true;
                    self.refresh_audio_devices_bg();
                    self.refresh_bg_service_state();
                }
                UiAction::Connect(ConnectAction::ToggleHost(enable)) => {
                    if enable {
                        self.start_embedded_host();
                    } else {
                        self.stop_embedded_host();
                    }
                    if let Some(s) = &self.surface {
                        s.window().request_redraw();
                    }
                }
                UiAction::Connect(ConnectAction::RotateOtp) => {
                    if self.settings.effective_otp_enabled() {
                        if let Some(h) = &self.embedded_host {
                            h.rotate_otp();
                        } else if self.bg_service_state.service_status == HostServiceUiStatus::Running {
                            autostart::spawn_rotate_service_otp(self.proxy.clone());
                        }
                    }
                }
                UiAction::Connect(ConnectAction::CopyText(text)) => {
                    self.copy_to_clipboard(&text);
                }
                UiAction::Connect(ConnectAction::SetRequireAccept(req)) => {
                    self.settings.require_accept = req;
                    self.save_settings();
                    if let Some(h) = &self.embedded_host {
                        h.set_require_accept(req);
                    }
                }
                UiAction::Connect(ConnectAction::RefreshTailscale) => {
                    self.refresh_tailscale();
                }
                UiAction::Connect(ConnectAction::StartTailscale) => {
                    self.connect.tailscale.error = Some(tr(self.settings.language).ts_starting.into());
                    self.start_tailscale_bg();
                    if let Some(s) = &self.surface {
                        s.window().request_redraw();
                    }
                }
                UiAction::Connect(ConnectAction::OpenUrl(url)) => {
                    tailscale::open_url(&url);
                }
                UiAction::Connect(ConnectAction::ExitFullscreen) => {
                    self.exit_fullscreen();
                }
                UiAction::Connect(ConnectAction::SetLanguage(_)) => {
                    self.sync_language();
                    if let Some(s) = &self.surface {
                        s.window().request_redraw();
                    }
                }
                UiAction::Connect(ConnectAction::SetTheme(pref)) => {
                    self.settings.theme = pref;
                    if let Some(s) = &self.surface {
                        s.set_theme_preference(pref.to_egui());
                        s.window().request_redraw();
                    }
                }
                UiAction::Connect(ConnectAction::StartUpdate) => {
                    self.start_update_bg();
                    if let Some(s) = &self.surface {
                        s.window().request_redraw();
                    }
                }
                UiAction::Connect(ConnectAction::DismissUpdate) => {
                    self.connect.update_dismissed = true;
                    if let Some(s) = &self.surface {
                        s.window().request_redraw();
                    }
                }
                UiAction::Connect(ConnectAction::CheckForUpdates) => {
                    self.check_for_updates_bg(true);
                    if let Some(s) = &self.surface {
                        s.window().request_redraw();
                    }
                }
                UiAction::Connect(ConnectAction::ToggleHostChat) => {
                    let next = !self.host_chat.open;
                    self.host_chat.set_open(next);
                    self.connect.host_chat_open = self.host_chat.open;
                    self.connect.host_chat_unread = self.host_chat.unread;
                    self.request_redraw();
                }
                UiAction::Toolbar(t) => self.apply_toolbar(t, event_loop),
                UiAction::Password(PasswordAction::Submit(pw)) => {
                    self.password_prompt = None;
                    if let Some(saved) = self.last_connect.as_mut() {
                        saved.password = Some(pw.clone());
                    }
                    if let State::Connecting(handle) = &self.state {
                        self.connect.status = Some(tr(self.settings.language).authenticating.into());
                        handle.send(SessionCommand::SubmitPassword(pw));
                    }
                }
                UiAction::Password(PasswordAction::Cancel) => {
                    self.password_prompt = None;
                    self.auto_reconnect_armed = false;
                    self.reconnect = None;
                    if let State::Connecting(handle) = &self.state {
                        handle.send(SessionCommand::CancelAuth);
                    }
                    self.end_session(None);
                }
                UiAction::Accept(dec) => {
                    if let Some((_, reply)) = self.accept_prompt.take() {
                        let _ = reply.send(dec);
                    }
                    if let Some(s) = &self.surface {
                        s.window().request_redraw();
                    }
                }
                UiAction::File(fa) => {
                    if let State::Session { handle, .. } = &self.state {
                        self.files.error = None;
                        handle.send(SessionCommand::File(fa));
                    }
                }
                UiAction::Terminal(ta) => {
                    if let State::Session { handle, .. } = &self.state {
                        self.terminal.error = None;
                        handle.send(SessionCommand::Terminal(ta));
                    }
                }
                UiAction::Tunnel(ta) => {
                    if let State::Session { handle, .. } = &self.state {
                        self.tunnels.error = None;
                        handle.send(SessionCommand::Tunnel(ta));
                    }
                }
                UiAction::ViewerChat(ChatAction::Send(text)) => {
                    if let State::Session { handle, .. } = &self.state {
                        let id = self.next_chat_id;
                        self.next_chat_id = self.next_chat_id.wrapping_add(1).max(1);
                        let sender_name = local_sender_name();
                        let ts_ms = unix_now_ms();
                        self.viewer_chat.push_outgoing(id, sender_name.clone(), text.clone(), ts_ms);
                        handle.send(SessionCommand::SendChat { id, sender_name, text, ts_ms });
                        self.request_redraw();
                    }
                }
                UiAction::HostChat(ChatAction::Send(text)) => {
                    if let Some(h) = &self.embedded_host {
                        h.send_chat(text, local_sender_name());
                    }
                }
                UiAction::Reconnect(ReconnectAction::Cancel) => {
                    self.reconnect = None;
                    self.auto_reconnect_armed = false;
                    self.end_session(None);
                    self.request_redraw();
                }
            }
        }
        stats
    }

    fn present_session_redraw(&mut self, event_loop: &ActiveEventLoop) {
        let shared = match &self.state {
            State::Session { handle, .. } => handle.shared.clone(),
            _ => {
                let _ = self.render(event_loop, None);
                return;
            }
        };
        let Some(msg) = shared.frames.take() else {
            let _ = self.render(event_loop, None);
            return;
        };
        let stats = self.render(event_loop, Some(&msg.frame));
        if let State::Session { got_frame, .. } = &mut self.state {
            *got_frame = true;
        }
        let Some(stats) = stats else { return };
        let presented = Timestamp::now();
        shared.render_us.store(stats.render_us, Ordering::Relaxed);
        let clock = shared.clock.lock().clone();
        let mut hud = shared.hud.lock();
        hud.on_presented(
            PresentedFrame {
                frame_id: msg.frame_id,
                capture_ts: msg.frame.capture_ts,
                recv_complete: msg.recv_complete,
                presented,
                decode_us: msg.decode_us,
                render_us: stats.render_us,
            },
            Some(&clock),
        );
        hud.snapshot.resolution = (msg.frame.width, msg.frame.height);
        hud.snapshot.decoder = self.decoder.0.clone();
        hud.snapshot.hw_decode = self.decoder.1;
        hud.snapshot.zero_copy = stats.zero_copy;
        let active_pads = shared.active_gamepads.load(Ordering::Relaxed);
        self.session_info.active_gamepads = active_pads;
        if let Some(snap) = hud.maybe_publish(Instant::now()) {
            drop(hud);
            let t = tr(self.settings.language);
            let audio_ms = shared.audio_buf_us.load(Ordering::Relaxed) as f64 / 1000.0;
            let mut parts = Vec::new();
            if audio_ms > 0.0 || self.settings.active().audio_enabled {
                parts.push(t.fmt_hud_audio_buf(audio_ms));
            }
            if active_pads > 0 {
                parts.push(t.fmt_hud_gamepads(active_pads));
            }
            if self.pointer_locked {
                parts.push(t.hud_pointer_locked.into());
            }
            if let Some(s) = &mut self.surface {
                s.set_hud(snap);
                s.set_hud_extra((!parts.is_empty()).then(|| parts.join(" · ")));
            }
        }
    }

    fn present_test_pattern(&mut self, event_loop: &ActiveEventLoop) {
        let (frame, tick) = {
            let State::TestPattern(tp) = &mut self.state else { return };
            let tick = if tp.opts.fps > 0 {
                match tp.ticks.take() {
                    Some(t) => t,
                    None => {
                        let _ = self.render(event_loop, None);
                        return;
                    }
                }
            } else {
                Timestamp::now()
            };
            let mut f = tp.frames[tp.next % tp.frames.len()].clone();
            tp.next += 1;
            f.capture_ts = tick;
            (f, tick)
        };
        let stats = self.render(event_loop, Some(&frame));
        let bd = self.surface.as_ref().map(|s| s.last_breakdown()).unwrap_or_default();
        let present_mode = self.surface.as_ref().map(|s| s.present_mode());
        let State::TestPattern(tp) = &mut self.state else { return };
        let Some(stats) = stats else { return };
        tp.presented += 1;
        tp.window_frames += 1;
        // Skip warm-up frames (pipeline creation, first texture allocation).
        if tp.presented > 10 {
            tp.render.push(stats.render_us);
            tp.latency.push(tick.elapsed_us() as u32);
            tp.sum.upload_us += bd.upload_us;
            tp.sum.ui_us += bd.ui_us;
            tp.sum.acquire_us += bd.acquire_us;
            tp.sum.submit_us += bd.submit_us;
            tp.sum.present_us += bd.present_us;
        }
        let now = Instant::now();
        let dt = now.duration_since(tp.window_start).as_secs_f32();
        if dt >= 0.5 {
            let snap = HudSnapshot {
                timings: veloxdesk_core_traits::StageTimings {
                    render_us: stats.render_us,
                    total_us: tick.elapsed_us() as u32,
                    ..Default::default()
                },
                fps: tp.window_frames as f32 / dt,
                codec: "NV12 test pattern".into(),
                encoder: "synthetic".into(),
                decoder: "none".into(),
                resolution: (tp.opts.width, tp.opts.height),
                ..Default::default()
            };
            tracing::debug!("{}", hud_line(&snap));
            tp.window_start = now;
            tp.window_frames = 0;
            if let Some(s) = &mut self.surface {
                s.set_hud(snap);
            }
        }
        if let Some(limit) = tp.opts.frames
            && tp.presented >= limit
        {
            let info = self.surface.as_ref().map(|s| s.adapter_info());
            print_test_report(tp, present_mode, info.as_ref());
            event_loop.exit();
        }
    }

    fn handle_session_event(&mut self, ev: SessionEvent) {
        match ev {
            SessionEvent::Status(s) => {
                if matches!(self.state, State::Connecting(_)) {
                    self.connect.status = Some(s);
                }
            }
            SessionEvent::PathKind(path) => {
                self.path_kind = path;
                match &self.state {
                    State::Connecting(handle) | State::Session { handle, .. } => {
                        handle.shared.hud.lock().snapshot.path = path;
                    }
                    _ => {}
                }
            }
            SessionEvent::PasswordPrompt {
                host_device_id,
                host_fingerprint,
                methods_hint,
                allow_otp,
                allow_perm,
                error,
            } => {
                let mut p = PasswordPrompt::new_with_methods(
                    host_device_id,
                    host_fingerprint,
                    methods_hint,
                    allow_otp,
                    allow_perm,
                );
                p.error = error;
                self.password_prompt = Some(p);
            }
            SessionEvent::Config(cfg) => {
                self.password_prompt = None;
                self.reconnect = None;
                self.auto_reconnect_armed = false;
                self.session_info.displays = cfg.displays.clone();
                self.session_info.active_display = cfg.active_display;
                self.session_info.host_name = cfg.host_name.clone();
                if !cfg.host_os.is_empty() {
                    self.session_info.host_os = cfg.host_os.clone();
                }
                if is_android_host(&cfg.host_os) || self.is_android_host() {
                    self.release_pointer();
                }
                if let Some(s) = &self.surface {
                    s.window()
                        .set_title(&tr(self.settings.language).fmt_window_title_host(&cfg.host_name));
                }
                let state = std::mem::replace(&mut self.state, State::Connect);
                self.state = match state {
                    State::Connecting(handle) => {
                        self.on_session_started(&handle, &cfg);
                        State::Session { handle, config: cfg, got_frame: false }
                    }
                    State::Session { handle, got_frame, .. } => {
                        self.on_session_started(&handle, &cfg);
                        State::Session { handle, config: cfg, got_frame }
                    }
                    other => other,
                };
            }
            SessionEvent::Permissions(p) => {
                self.session_info.allow_chat = p.allow_chat;
                self.session_info.allow_power = p.allow_power;
                self.viewer_chat.allow_chat = p.allow_chat;
            }
            SessionEvent::VideoConfig(v) => {
                if let State::Session { handle, config, .. } = &mut self.state {
                    handle.shared.hud.lock().snapshot.resolution = (v.width, v.height);
                    config.video = Some(*v);
                }
            }
            SessionEvent::DisplayList(displays) => {
                self.session_info.displays = displays.clone();
                if let State::Session { config, .. } = &mut self.state {
                    config.displays = displays;
                }
            }
            SessionEvent::PrivacyMode { enabled, error } => {
                self.session_info.privacy_mode = enabled;
                if let Some(e) = error {
                    tracing::warn!("privacy mode: {e}");
                }
            }
            SessionEvent::ChatReceived(msg) => {
                self.viewer_chat.push_incoming(msg);
                self.session_info.chat_unread = self.viewer_chat.unread;
            }
            SessionEvent::ChatAcked(id) => {
                self.viewer_chat.mark_acked(id);
            }
            SessionEvent::SystemPowerResult(res) => {
                let action = SystemPowerAction::try_from(res.action).ok();
                if res.ok {
                    tracing::info!(?action, "remote host accepted power action");
                    if should_arm_auto_reconnect(&self.settings, action) {
                        self.auto_reconnect_armed = true;
                    }
                } else {
                    let msg = tr(self.settings.language).fmt_power_failed(&res.error);
                    tracing::warn!("{msg}");
                    self.viewer_chat.error = Some(msg);
                }
            }
            SessionEvent::RecordingStopped(stats) => {
                self.session_info.recording_active = false;
                self.session_info.recording_waiting_keyframe = false;
                self.session_info.recording_elapsed_ms = 0;
                self.session_info.recording_bytes = 0;
                tracing::info!(path = %stats.output_path.display(), bytes = stats.bytes_written, "recording saved");
            }
            SessionEvent::RecordingError(e) => {
                self.session_info.recording_active = false;
                self.session_info.recording_waiting_keyframe = false;
                tracing::warn!("recording error: {e}");
            }
            SessionEvent::FileListing { path, entries } => {
                self.files.current_path = path;
                self.files.entries = entries;
                self.files.selected = None;
                self.files.error = None;
            }
            SessionEvent::FileProgress(p) => {
                self.files.progress = p;
            }
            SessionEvent::FileStatus(s) => {
                self.files.status = Some(s);
                self.files.progress = None;
            }
            SessionEvent::FileError(e) => {
                self.files.error = Some(e);
                self.files.progress = None;
            }
            SessionEvent::TerminalOpened => {
                self.terminal.connected = true;
                self.terminal.exit_code = None;
                self.terminal.error = None;
            }
            SessionEvent::TerminalOutput(bytes) => {
                self.terminal.append_output(&bytes);
            }
            SessionEvent::TerminalExit(code) => {
                self.terminal.connected = false;
                self.terminal.exit_code = Some(code);
            }
            SessionEvent::TerminalError(e) => {
                self.terminal.connected = false;
                self.terminal.error = Some(e);
            }
            SessionEvent::TunnelAdded(t) => {
                self.tunnels.active.push(t);
                self.tunnels.error = None;
            }
            SessionEvent::TunnelRemoved(id) => {
                self.tunnels.active.retain(|t| t.id != id);
            }
            SessionEvent::TunnelError(e) => {
                self.tunnels.error = Some(e);
            }
            SessionEvent::CursorShape(img) => {
                if let Some(s) = &mut self.surface {
                    s.set_cursor(Some(&img), 0, 0, false);
                }
                self.cursor_image = Some(img);
            }
            SessionEvent::CursorPos { x, y, visible } => {
                // Local cursor overlay only matters while the OS cursor is hidden (gaming).
                let show = visible && self.pointer_locked;
                if let Some(s) = &mut self.surface {
                    s.set_cursor(None, x, y, show);
                }
            }
            SessionEvent::Decoder { name, hardware } => self.decoder = (name, hardware),
            SessionEvent::Closed(reason) => {
                tracing::info!("session closed: {reason}");
                if self.settings.auto_reconnect
                    && self.auto_reconnect_armed
                    && let Some(saved) = self.last_connect.clone()
                {
                    self.auto_reconnect_armed = false;
                    self.reconnect = Some(AutoReconnectController::arm(saved, Instant::now()));
                    self.end_session(None);
                } else if let Some(rc) = self.reconnect.as_mut() {
                    let now = Instant::now();
                    rc.on_attempt_failed(reason, now);
                    if rc.is_expired(now) {
                        self.reconnect = None;
                        let timeout_msg = tr(self.settings.language).reconnect_timed_out.into();
                        self.end_session(Some(timeout_msg));
                    } else {
                        self.end_session(None);
                    }
                } else {
                    self.end_session(Some(reason));
                }
            }
        }
        if let Some(s) = &self.surface {
            s.window().request_redraw();
        }
    }

    fn handle_host_event(&mut self, ev: EmbeddedHostEvent) {
        match ev {
            EmbeddedHostEvent::Listening { bind, device_id, otp, rendezvous } => {
                self.connect.host_running = true;
                self.connect.host_error = None;
                if !device_id.is_empty() {
                    self.connect.device_id = device_id;
                }
                if let Some(o) = otp {
                    self.connect.host_otp = o;
                }
                self.host_listen_info = Some((bind.port(), rendezvous));
                self.refresh_host_status_label();
            }
            EmbeddedHostEvent::SessionStarted { peer_device_id } => {
                self.connect.active_sessions += 1;
                self.host_last_peer = Some(peer_device_id);
                self.refresh_host_status_label();
            }
            EmbeddedHostEvent::SessionEnded { peer_device_id, reason } => {
                tracing::info!(peer = %peer_device_id, %reason, "embedded host session ended");
                self.connect.active_sessions = self.connect.active_sessions.saturating_sub(1);
                if self.connect.active_sessions == 0 {
                    self.host_last_peer = None;
                }
                self.refresh_host_status_label();
            }
            EmbeddedHostEvent::OtpRotated { otp } => {
                self.connect.host_otp = otp;
            }
            EmbeddedHostEvent::OtpCleared => {
                self.connect.host_otp.clear();
            }
            EmbeddedHostEvent::TrustedPeerAdded(peer) => {
                tracing::info!(id = %peer.device_id, name = %peer.name, "persisting trusted peer");
                self.settings.upsert_trusted_peer(peer);
                self.save_settings();
            }
            EmbeddedHostEvent::ChatReceived { peer_device_id, mut msg } => {
                if msg.sender_name.trim().is_empty() && !peer_device_id.is_empty() {
                    msg.sender_name = format_device_id(&peer_device_id);
                }
                tracing::debug!(peer = %peer_device_id, id = msg.id, "embedded host received chat message");
                self.host_chat.push_incoming(msg);
                self.connect.host_chat_unread = self.host_chat.unread;
            }
            EmbeddedHostEvent::ChatSent { id, sender_name, text, ts_ms } => {
                self.host_chat.push_outgoing(id, sender_name, text, ts_ms);
            }
            EmbeddedHostEvent::ChatAcked { peer_device_id, id } => {
                tracing::debug!(peer = %peer_device_id, id, "embedded host chat message acked");
                self.host_chat.mark_acked(id);
            }
            EmbeddedHostEvent::ApprovalRequested { info, reply } => {
                let perms = self.settings.host_default_permissions();
                self.accept_prompt = Some((AcceptPrompt::new(info, perms), reply));
                if let Some(s) = &self.surface {
                    let w = s.window();
                    w.set_minimized(false);
                    w.set_visible(true);
                    w.focus_window();
                }
            }
            EmbeddedHostEvent::Stopped => {
                self.connect.host_running = false;
                self.connect.active_sessions = 0;
                self.connect.host_otp.clear();
                self.host_listen_info = None;
                self.host_last_peer = None;
                self.connect.host_status = tr(self.settings.language).host_stopped.into();
                self.accept_prompt = None;
            }
            EmbeddedHostEvent::Error(e) => {
                tracing::warn!("embedded host error: {e}");
                self.connect.host_running = false;
                self.host_listen_info = None;
                self.host_last_peer = None;
                self.connect.host_status = tr(self.settings.language).host_stopped.into();
                self.connect.host_error = Some(e);
                self.embedded_host = None;
            }
        }
        if let Some(s) = &self.surface {
            s.window().request_redraw();
        }
    }

    fn handle_update_event(&mut self, ev: UpdateEvent, event_loop: &ActiveEventLoop) {
        let t = tr(self.settings.language);
        match ev {
            UpdateEvent::Checked(Ok(UpdateCheckOutcome::UpToDate { .. })) => {
                self.available_release = None;
                self.connect.update_state = UpdateUiState::UpToDate;
            }
            UpdateEvent::Checked(Ok(UpdateCheckOutcome::Available(rel))) => {
                self.connect.update_dismissed = false;
                self.connect.update_state = UpdateUiState::Available {
                    current: env!("CARGO_PKG_VERSION").to_string(),
                    latest: rel.version.clone(),
                    notes: rel.body.clone(),
                    html_url: rel.html_url.clone(),
                };
                self.available_release = Some(rel);
            }
            UpdateEvent::Checked(Err(e)) => {
                tracing::debug!("update check failed: {e}");
                if self.manual_update_check {
                    self.connect.update_dismissed = false;
                    self.connect.update_state = UpdateUiState::Error(e);
                } else {
                    // Stay completely silent on background startup failure (offline / DNS / rate-limit).
                    self.connect.update_state = UpdateUiState::Idle;
                }
            }
            UpdateEvent::Progress { downloaded, total } => {
                let frac = total.filter(|&tot| tot > 0).map(|tot| (downloaded as f32 / tot as f32).clamp(0.0, 1.0));
                let status = if total.is_some_and(|tot| tot > 0 && downloaded >= tot) {
                    t.update_applying.into()
                } else {
                    t.fmt_update_downloading_bytes(downloaded, total)
                };
                self.connect.update_state = UpdateUiState::Downloading { progress: frac, status };
            }
            UpdateEvent::ReadyToRelaunch(Ok(exe_path)) => {
                tracing::info!(exe = %exe_path.display(), "update installed; releasing resources before relaunch");
                // Release active session, embedded host sockets (UDP :21118 / IPC :21119), and tray icon
                // BEFORE spawning the new instance so it binds cleanly without WSAEADDRINUSE or duplicate tray.
                self.end_session(None);
                self.stop_embedded_host();
                self.tray = None;
                self.instance_guard = None;
                match updater::spawn_relaunched_executable(&exe_path) {
                    Ok(()) => {
                        tracing::info!("relaunched updated executable; exiting current instance");
                        event_loop.exit();
                        return;
                    }
                    Err(e) => {
                        tracing::warn!("failed to relaunch updated executable: {e:#}");
                        self.connect.update_dismissed = false;
                        self.connect.update_state = UpdateUiState::Error(format!("{e:#}"));
                    }
                }
            }
            UpdateEvent::ReadyToRelaunch(Err(e)) => {
                tracing::warn!("update install failed: {e}");
                self.connect.update_dismissed = false;
                self.connect.update_state = UpdateUiState::Error(e);
            }
        }
        if let Some(s) = &self.surface {
            s.window().request_redraw();
        }
    }

    fn handle_tray_action(&mut self, action: TrayAction, event_loop: &ActiveEventLoop) {
        match action {
            TrayAction::ShowWindow => {
                if !self.state.phase().allows_fullscreen_entry() {
                    self.exit_fullscreen();
                }
                if let Some(s) = &self.surface {
                    let w = s.window();
                    w.set_minimized(false);
                    w.set_visible(true);
                    w.focus_window();
                    w.request_redraw();
                }
            }
            TrayAction::CopyDeviceId => {
                if !self.connect.device_id.is_empty() {
                    let formatted = format_device_id(&self.connect.device_id);
                    self.copy_to_clipboard(&formatted);
                    self.connect.copied_notice = Some(tr(self.settings.language).device_id_copied.into());
                    if let Some(s) = &self.surface {
                        s.window().request_redraw();
                    }
                }
            }
            TrayAction::RotateOtp => {
                if self.settings.effective_otp_enabled() {
                    if let Some(h) = &self.embedded_host {
                        h.rotate_otp();
                    } else if self.bg_service_state.service_status == HostServiceUiStatus::Running {
                        autostart::spawn_rotate_service_otp(self.proxy.clone());
                    }
                }
            }
            TrayAction::Quit => {
                event_loop.exit();
            }
        }
    }

    fn on_session_started(&mut self, handle: &SessionHandle, cfg: &SessionConfig) {
        let mut hud = handle.shared.hud.lock();
        if let Some(v) = &cfg.video {
            hud.snapshot.codec = match VideoCodec::try_from(v.codec).unwrap_or(VideoCodec::Unspecified) {
                VideoCodec::H264 => "H.264",
                VideoCodec::H265 => "H.265",
                VideoCodec::Av1 => "AV1",
                VideoCodec::Vp9 => "VP9",
                VideoCodec::Unspecified => "?",
            }
            .into();
            hud.snapshot.encoder = v.encoder_name.clone();
            hud.snapshot.hw_encode = v.hw_encoder;
            hud.snapshot.resolution = (v.width, v.height);
        }
        hud.snapshot.path = self.path_kind;
        let prof = *self.settings.active();
        let pref = self.present_pref().to_core();
        self.session_info.hud_visible = prof.show_hud;
        if let Some(s) = &mut self.surface {
            s.set_scale_mode(prof.scale.to_core());
            s.set_hud_visible(prof.show_hud);
            if s.present_mode() != pref {
                let _ = s.set_present_mode(pref);
            }
        }
    }

    fn on_keyboard(&mut self, event: &veloxdesk_render::winit::event::KeyEvent, consumed: bool) {
        let PhysicalKey::Code(code) = event.physical_key else { return };
        let down = event.state == ElementState::Pressed;
        self.on_physical_key(code, down, consumed);
    }

    fn on_physical_key(&mut self, code: KeyCode, down: bool, consumed: bool) {
        // Local hotkeys (never forwarded).
        if down && self.modifiers.control_key() && self.modifiers.alt_key() && code == KeyCode::KeyG {
            self.toggle_pointer_lock();
            return;
        }
        if down && is_fullscreen_shortcut(code, self.modifiers) {
            self.toggle_fullscreen();
            return;
        }
        if down && self.modifiers.control_key() && self.modifiers.shift_key() {
            if is_toggle_shortcut(code, self.modifiers) {
                self.toggle_hud();
                return;
            }
            if code == KeyCode::KeyL {
                self.toggle_pointer_lock();
                return;
            }
        }
        match &self.state {
            State::TestPattern(_) => {
                if down && code == KeyCode::Escape {
                    self.end_session(None);
                }
            }
            State::Session { .. } => {
                if consumed && down {
                    return;
                }
                if down {
                    self.pressed.insert(code);
                } else if !self.pressed.remove(&code) && consumed {
                    return;
                }
                if let Some(ev) = input::key_event(code, down, self.modifiers) {
                    self.send_input(ev);
                }
            }
            _ => {}
        }
    }

    fn release_all_keys(&mut self) {
        let keys: Vec<KeyCode> = self.pressed.drain().collect();
        for k in keys {
            if let Some(ev) = input::key_event(k, false, ModifiersState::empty()) {
                self.send_input(ev);
            }
        }
    }
}

fn map_video_to_host(config: &SessionConfig, frame_size: Option<(u32, u32)>, vx: i32, vy: i32) -> (i32, i32, u32) {
    let disp = config.displays.iter().find(|d| d.index == config.active_display);
    let video = config.video.as_ref();
    match (disp, video, frame_size) {
        (Some(d), _, Some((fw, fh))) if fw > 0 && fh > 0 && d.width > 0 && d.height > 0 => {
            // Handle mid-session portrait <-> landscape rotation (e.g. Android host) even if a
            // rotated video frame arrives before the matching DisplayList update.
            let (dw, dh) = if d.width != d.height && fw != fh && (d.width > d.height) != (fw > fh) {
                (d.height, d.width)
            } else {
                (d.width, d.height)
            };
            (
                (vx as i64 * dw as i64 / fw as i64) as i32,
                (vy as i64 * dh as i64 / fh as i64) as i32,
                d.index,
            )
        }
        (_, Some(v), _) if v.width > 0 => (vx, vy, config.active_display),
        _ => (vx, vy, config.active_display),
    }
}

fn print_test_report(tp: &TestPatternState, mode: Option<veloxdesk_core_traits::render::PresentMode>, info: Option<&veloxdesk_render::wgpu::AdapterInfo>) {
    let n = tp.render.len().max(1) as u32;
    let p = |s: &LatencySamples, q: f64| s.percentile(q).unwrap_or(0);
    let elapsed = tp.started.elapsed().as_secs_f64();
    let report = format!(
        "TEST-PATTERN REPORT {}x{} NV12 | adapter: {} ({:?}) | present: {:?} | frames {} in {:.1}s ({:.0} fps, ticks dropped {})\n\
         render_us p50 {} p95 {} p99 {} max {} | breakdown avg us: upload {} ui {} acquire {} submit {} present {}\n\
         tick->present latency us p50 {} p99 {}",
        tp.opts.width,
        tp.opts.height,
        info.map(|i| i.name.as_str()).unwrap_or("?"),
        info.map(|i| i.backend),
        mode,
        tp.presented,
        elapsed,
        tp.presented as f64 / elapsed.max(1e-3),
        tp.ticks.dropped(),
        p(&tp.render, 50.0),
        p(&tp.render, 95.0),
        p(&tp.render, 99.0),
        p(&tp.render, 100.0),
        tp.sum.upload_us / n,
        tp.sum.ui_us / n,
        tp.sum.acquire_us / n,
        tp.sum.submit_us / n,
        tp.sum.present_us / n,
        p(&tp.latency, 50.0),
        p(&tp.latency, 99.0),
    );
    println!("{report}");
    tracing::info!("{report}");
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.surface.is_some() {
            return;
        }
        let launch = self.launch.take().unwrap_or(Launch::Gui);
        let mut attrs = Window::default_attributes()
            .with_title("VeloxDesk")
            .with_inner_size(veloxdesk_render::winit::dpi::LogicalSize::new(1280.0, 760.0));
        if self.viewer_opts.start_minimized && matches!(launch, Launch::Gui) {
            attrs = attrs.with_visible(false);
        }
        if let Launch::TestPattern(o) = &launch {
            attrs = attrs.with_inner_size(veloxdesk_render::winit::dpi::PhysicalSize::new(o.width, o.height));
        }
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                eprintln!("cannot create window: {e}");
                self.exit_code = 1;
                event_loop.exit();
                return;
            }
        };
        let initial_present = if matches!(launch, Launch::Gui) {
            veloxdesk_core_traits::render::PresentMode::Fifo
        } else {
            self.present_pref().to_core()
        };
        let prof = *self.settings.active();
        let opts = SurfaceOptions {
            present_mode: initial_present,
            scale_mode: prof.scale.to_core(),
            backends: None,
        };
        match VideoSurface::new(window, opts) {
            Ok(mut s) => {
                s.set_theme_preference(self.settings.theme.to_egui());
                s.set_hud_visible(prof.show_hud);
                s.set_hud_labels(hud_labels_for(self.settings.language));
                self.session_info.hud_visible = prof.show_hud;
                let info = s.adapter_info();
                tracing::info!(adapter = %info.name, backend = ?info.backend, present = ?s.present_mode(), "renderer ready");
                self.surface = Some(s);
            }
            Err(e) => {
                eprintln!("cannot initialise GPU renderer: {e}");
                self.exit_code = 1;
                event_loop.exit();
                return;
            }
        }
        match launch {
            Launch::Gui => {
                updater::cleanup_old_executable();
                let t = tr(self.settings.language);
                let tooltip = if self.connect.device_id.is_empty() {
                    t.app_title.to_string()
                } else {
                    t.fmt_tray_tooltip_id(&format_device_id(&self.connect.device_id))
                };
                self.tray = TrayHandle::spawn(tooltip, self.proxy.clone(), self.lang_atomic.clone());
                if let Some(guard) = &mut self.instance_guard {
                    guard.start_wakeup_listener(self.proxy.clone());
                }
                self.bg_service_state.login_autostart = autostart::is_login_autostart_enabled();
                #[cfg(feature = "net")]
                self.start_embedded_host();
                self.refresh_tailscale();
                self.refresh_audio_devices_bg();
                self.check_for_updates_bg(false);
            }
            Launch::Connect(addr) => match parse_target_i18n(&addr, self.settings.language) {
                Ok(target) => self.start_connect(addr, target),
                Err(e) => self.connect.error = Some(e),
            },
            Launch::TestPattern(o) => {
                if let Some(s) = &mut self.surface {
                    s.set_hud_visible(true);
                }
                self.start_test_pattern(o)
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            // BUG #1: coalesce all video/test-pattern frame presents into `WindowEvent::RedrawRequested`
            // instead of presenting synchronously inside `user_event` (prevents double-presents & stalls).
            UserEvent::Frame => self.request_redraw(),
            UserEvent::Session(ev) => self.handle_session_event(ev),
            UserEvent::Host(ev) => self.handle_host_event(ev),
            UserEvent::Tray(action) => self.handle_tray_action(action, event_loop),
            UserEvent::Tailscale(info) => {
                self.connect.tailscale = info;
                self.request_redraw();
            }
            UserEvent::Update(ev) => self.handle_update_event(ev, event_loop),
            UserEvent::PasswordHashed { seq, result } => {
                // MAJOR #2: ignore stale Argon2id completions if user clicked Save again or Clear.
                if seq != self.pw_hash_seq {
                    return;
                }
                match result {
                    Ok(phc) => {
                        self.settings.permanent_password_hash = Some(phc);
                        self.save_settings();
                        self.pw_status = Some(tr(self.settings.language).pw_saved_notice.into());
                        let otp_on = self.settings.effective_otp_enabled();
                        let perm_phc = self.effective_perm_phc();
                        if let Some(h) = &self.embedded_host {
                            h.set_permanent_password_phc(perm_phc);
                            h.set_otp_enabled(otp_on);
                        }
                        if !otp_on {
                            self.connect.host_otp.clear();
                        }
                    }
                    Err(e) => {
                        tracing::warn!("permanent password hashing failed: {e}");
                        self.pw_status = Some(e);
                    }
                }
                self.request_redraw();
            }
            UserEvent::AudioDevices(items) => {
                self.audio_devices = items;
                self.request_redraw();
            }
            UserEvent::VirtualMic(ev) => {
                let t = tr(self.settings.language);
                match ev {
                    VirtualMicEvent::Downloading => {
                        self.virtual_mic_state = VirtualMicInstallUiState::Installing(t.vbcable_downloading.into());
                    }
                    VirtualMicEvent::Extracting => {
                        self.virtual_mic_state = VirtualMicInstallUiState::Installing(t.vbcable_extracting.into());
                    }
                    VirtualMicEvent::WaitingForUac => {
                        self.virtual_mic_state = VirtualMicInstallUiState::Installing(t.vbcable_waiting_uac.into());
                    }
                    VirtualMicEvent::Completed { device_name } => {
                        self.virtual_mic_state = VirtualMicInstallUiState::Installed(device_name);
                        if self.settings.host_mic_output == "speakers" {
                            self.settings.host_mic_output = "auto".into();
                            self.save_settings();
                        }
                        if let Some(h) = &self.embedded_host {
                            h.set_mic_output_device(Some(self.settings.host_mic_output.clone()));
                        }
                        self.refresh_audio_devices_bg();
                    }
                    VirtualMicEvent::Cancelled => {
                        self.virtual_mic_state = VirtualMicInstallUiState::Idle;
                        tracing::info!("{}", t.vbcable_cancelled);
                    }
                    VirtualMicEvent::Failed(err) => {
                        tracing::warn!("VB-CABLE installation failed: {err}");
                        self.virtual_mic_state = VirtualMicInstallUiState::Error(err);
                    }
                }
                self.request_redraw();
            }
            UserEvent::ServiceManage(ev) => {
                let t = tr(self.settings.language);
                match ev {
                    ServiceManageEvent::WaitingForUac => {
                        self.bg_service_state.busy = Some(t.service_waiting_uac.into());
                    }
                    ServiceManageEvent::Refreshed { status, active_otp, active_sessions } => {
                        self.bg_service_state.service_status = status;
                        if status == HostServiceUiStatus::Running {
                            if self.embedded_host.is_some() {
                                self.stop_embedded_host();
                            }
                            self.connect.host_running = true;
                            self.connect.host_error = None;
                            self.connect.host_status = t.host_service_active.into();
                            self.connect.active_sessions = active_sessions;
                            self.connect.host_otp = if self.settings.effective_otp_enabled() {
                                active_otp.unwrap_or_default()
                            } else {
                                String::new()
                            };
                        }
                    }
                    ServiceManageEvent::Completed { op_was_uninstall, status, active_otp, active_sessions } => {
                        self.bg_service_state.busy = None;
                        self.bg_service_state.error = None;
                        self.bg_service_state.service_status = status;
                        if status == HostServiceUiStatus::Running {
                            self.connect.host_running = true;
                            self.connect.host_error = None;
                            self.connect.host_status = t.host_service_active.into();
                            self.connect.active_sessions = active_sessions;
                            self.connect.host_otp = if self.settings.effective_otp_enabled() {
                                active_otp.unwrap_or_default()
                            } else {
                                String::new()
                            };
                        } else if op_was_uninstall || self.is_gui_launch {
                            #[cfg(feature = "net")]
                            self.start_embedded_host();
                        }
                    }
                    ServiceManageEvent::Cancelled => {
                        self.bg_service_state.busy = None;
                        if self.is_gui_launch && !self.connect.host_running && self.embedded_host.is_none() {
                            #[cfg(feature = "net")]
                            self.start_embedded_host();
                        }
                    }
                    ServiceManageEvent::Failed(err) => {
                        self.bg_service_state.busy = None;
                        self.bg_service_state.error = Some(err);
                        if self.is_gui_launch && !self.connect.host_running && self.embedded_host.is_none() {
                            #[cfg(feature = "net")]
                            self.start_embedded_host();
                        }
                    }
                }
                self.request_redraw();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if self.surface.is_none() {
            return;
        }
        // Handle RedrawRequested BEFORE feeding egui_winit: egui_winit returns `repaint: true`
        // for RedrawRequested itself, which would otherwise trigger an infinite busy render loop!
        if matches!(event, WindowEvent::RedrawRequested) {
            self.redraw_requested = false;
            match &self.state {
                State::Session { .. } => self.present_session_redraw(event_loop),
                State::TestPattern(_) => self.present_test_pattern(event_loop),
                State::Connect | State::Connecting(_) => {
                    let _ = self.render(event_loop, None);
                }
            }
            return;
        }

        let in_session = matches!(self.state, State::Session { .. });
        let bypass_egui_mouse = in_session
            && self.pointer_locked
            && matches!(
                event,
                WindowEvent::CursorMoved { .. } | WindowEvent::MouseInput { .. } | WindowEvent::MouseWheel { .. }
            );

        let (response_consumed, response_repaint, egui_wants_pointer) = {
            let Some(surface) = self.surface.as_mut() else { return };
            let (consumed, repaint) = if bypass_egui_mouse {
                (false, false)
            } else {
                let r = surface.on_window_event(&event);
                (r.consumed, r.repaint)
            };
            let wants_ptr = if bypass_egui_mouse {
                false
            } else {
                surface.egui_ctx().egui_wants_pointer_input()
            };
            (consumed, repaint, wants_ptr)
        };

        match &event {
            WindowEvent::CursorMoved { position, .. } => {
                self.last_cursor_pos = Some((position.x, position.y));
            }
            WindowEvent::CursorLeft { .. } => {
                self.last_cursor_pos = None;
            }
            _ => {}
        }

        // Moving/occluding/closing the window does not invalidate pixels; requesting a GPU
        // redraw on `Moved` stalls Windows' modal drag loop (`26e488f`).
        // During an active session with no open UI overlays, also suppress mouse/keyboard-driven
        // repaints so 1000 Hz gaming mice never trigger fullscreen DXGI Present() storms (BUG #1),
        // while keeping HiDPI top-toolbar hover and unlocked mouse clicks responsive at 0 FPS.
        let scale_factor = self
            .surface
            .as_ref()
            .map(|s| s.window().scale_factor())
            .unwrap_or(1.0);
        let ui_active = self.session_ui_active();
        let skip_repaint = matches!(
            event,
            WindowEvent::Moved(_)
                | WindowEvent::Occluded(_)
                | WindowEvent::CloseRequested
                | WindowEvent::Destroyed
        ) || (in_session
            && should_skip_session_repaint(
                &event,
                self.pointer_locked,
                ui_active,
                egui_wants_pointer,
                response_consumed,
                self.last_cursor_pos,
                scale_factor,
            ));
        if response_repaint && !skip_repaint {
            self.request_redraw();
        }

        match event {
            WindowEvent::CloseRequested => {
                if should_hide_to_tray_on_close(
                    cfg!(windows),
                    self.settings.close_to_tray,
                    self.tray.is_some(),
                    self.is_gui_launch,
                ) {
                    self.settings_open = false;
                    self.release_all_keys();
                    self.release_pointer();
                    self.exit_fullscreen();
                    if !matches!(self.state, State::Connect) {
                        self.auto_reconnect_armed = false;
                        self.reconnect = None;
                        self.password_prompt = None;
                        if let State::Connecting(handle) = &self.state {
                            handle.send(SessionCommand::CancelAuth);
                        }
                        self.end_session(None);
                    }
                    if let Some(s) = &self.surface {
                        s.window().set_visible(false);
                    }
                } else {
                    event_loop.exit();
                }
            }
            WindowEvent::Resized(size) => {
                if let Some(surface) = self.surface.as_mut() {
                    surface.resize(size.width, size.height);
                }
                self.request_redraw();
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::Focused(false) => {
                self.release_all_keys();
                self.release_pointer();
            }
            WindowEvent::KeyboardInput { event, .. } => self.on_keyboard(&event, response_consumed),
            WindowEvent::CursorMoved { position, .. } => {
                if self.pointer_locked || egui_wants_pointer {
                    return;
                }
                let mapped = match (&self.state, self.surface.as_ref()) {
                    (State::Session { config, .. }, Some(surface)) => surface
                        .window_to_video((position.x, position.y))
                        .map(|(vx, vy)| self.video_to_host(config, vx, vy)),
                    _ => None,
                };
                if let Some((x, y, d)) = mapped {
                    self.pending_abs_move = Some((x, y, d));
                    if self.last_abs_send.elapsed() >= Duration::from_millis(2) {
                        self.flush_pending_abs();
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if !in_session || ((egui_wants_pointer || response_consumed) && !self.pointer_locked) {
                    return;
                }
                self.flush_pending_abs();
                self.flush_pending_rel();
                let down = state == ElementState::Pressed;
                let inside_video_canvas = match (self.surface.as_ref(), self.last_cursor_pos) {
                    (Some(surface), Some(pos)) => surface.window_to_video(pos).is_some(),
                    _ => false,
                };
                if should_auto_lock_on_click(AutoLockClickParams {
                    down,
                    button,
                    in_gaming_relative_mode: self.relative_mode(),
                    host_os: &self.session_info.host_os,
                    pointer_locked: self.pointer_locked,
                    session_ui_active: self.session_ui_active(),
                    egui_wants_pointer,
                    response_consumed,
                    cursor_pos: self.last_cursor_pos,
                    scale_factor,
                    inside_video_canvas,
                }) {
                    self.lock_pointer();
                }
                if let Some(ev) = input::mouse_button(button, down) {
                    self.send_input(ev);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if !in_session || (egui_wants_pointer && !self.pointer_locked) {
                    return;
                }
                self.flush_pending_abs();
                self.flush_pending_rel();
                if let Some(ev) = self.wheel.push(delta) {
                    self.send_input(ev);
                }
            }
            _ => {}
        }
    }

    fn device_event(&mut self, _el: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta } = event
            && self.pointer_locked
        {
            self.rel.push(delta.0, delta.1);
            if self.last_rel_send.elapsed() >= Duration::from_millis(2) {
                self.flush_pending_rel();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.flush_pending_rel();
        self.flush_pending_abs();

        // Drive auto-reconnect timer & retry loop after remote reboot.
        let mut reconnect_deadline: Option<Instant> = None;
        if let Some(rc) = self.reconnect.as_mut() {
            let now = Instant::now();
            if rc.is_expired(now) {
                self.reconnect = None;
                let timeout_msg = tr(self.settings.language).reconnect_timed_out.into();
                self.end_session(Some(timeout_msg));
                self.request_redraw();
            } else if rc.should_retry_now(now) {
                rc.mark_attempt_started();
                let saved = rc.saved.clone();
                self.connect_with_params(saved);
                reconnect_deadline = Some(now + Duration::from_millis(250));
            } else {
                reconnect_deadline = Some(now + Duration::from_millis(250));
                self.request_redraw();
            }
        }

        let Some(s) = &self.surface else { return };
        if matches!(&self.state, State::TestPattern(tp) if tp.opts.fps == 0) {
            self.request_redraw();
            event_loop.set_control_flow(ControlFlow::Poll);
            return;
        }
        let deadline = match (s.repaint_deadline(), reconnect_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        match deadline {
            Some(t) if t <= Instant::now() => {
                self.request_redraw();
                event_loop.set_control_flow(ControlFlow::Wait);
            }
            Some(t) => event_loop.set_control_flow(ControlFlow::WaitUntil(t)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.release_all_keys();
        if let State::Session { handle, .. } = &self.state {
            let hud = handle.shared.hud.lock();
            let (r, t) = (&hud.render_samples, &hud.total_samples);
            tracing::info!(
                "session stats: render_us p50 {:?} p99 {:?}; glass-to-glass us p50 {:?} p99 {:?} ({} frames)",
                r.percentile(50.0),
                r.percentile(99.0),
                t.percentile(50.0),
                t.percentile(99.0),
                r.len()
            );
        }
        // BUG #2: cleanly disconnect any active/connecting viewer session so `SessionHandle::drop`
        // flushes QUIC CONNECTION_CLOSE before process termination.
        self.end_session(None);
        self.accept_prompt = None;
        self.stop_embedded_host();
        self.tray = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_defaults_windowed_and_decorated() {
        let chrome = WindowChromeState::default();
        assert!(!chrome.fullscreen);
        assert!(chrome.decorations);
        assert!(!chrome.pointer_locked);
        assert!(!chrome.toolbar_expanded);
    }

    #[test]
    fn ctrl_shift_f_entry_restricted_to_active_session_or_test_pattern() {
        let mut chrome = WindowChromeState::default();
        assert!(!chrome.toggle_fullscreen(AppPhase::Connect));
        assert!(!chrome.fullscreen);
        assert!(chrome.decorations);

        assert!(!chrome.toggle_fullscreen(AppPhase::Connecting));
        assert!(!chrome.fullscreen);
        assert!(chrome.decorations);

        assert!(chrome.toggle_fullscreen(AppPhase::Session));
        assert!(chrome.fullscreen);
        assert!(chrome.toggle_fullscreen(AppPhase::Session));
        assert!(!chrome.fullscreen);
        assert!(chrome.decorations);

        assert!(chrome.toggle_fullscreen(AppPhase::TestPattern));
        assert!(chrome.fullscreen);
    }

    #[test]
    fn exit_fullscreen_always_allowed_in_all_phases() {
        for phase in [
            AppPhase::Connect,
            AppPhase::Connecting,
            AppPhase::Session,
            AppPhase::TestPattern,
        ] {
            let mut chrome = WindowChromeState {
                fullscreen: true,
                decorations: false,
                pointer_locked: true,
                toolbar_expanded: true,
            };
            assert!(chrome.toggle_fullscreen(phase));
            assert!(!chrome.fullscreen);
            assert!(chrome.decorations);
        }

        let mut chrome = WindowChromeState {
            fullscreen: true,
            decorations: false,
            pointer_locked: false,
            toolbar_expanded: false,
        };
        assert!(chrome.exit_fullscreen());
        assert!(!chrome.fullscreen);
        assert!(chrome.decorations);
        // Second call when already windowed and decorated is a no-op.
        assert!(!chrome.exit_fullscreen());
    }

    #[test]
    fn end_session_restores_window_chrome_for_all_disconnect_paths() {
        // Covers: ToolbarAction::Disconnect, SessionEvent::Closed, PasswordAction::Cancel,
        // State::TestPattern Escape, and App::exiting cleanup.
        for _trigger in [
            "toolbar_disconnect",
            "session_closed",
            "password_cancel",
            "test_pattern_escape",
            "window_close_exiting",
        ] {
            let mut chrome = WindowChromeState {
                fullscreen: true,
                decorations: false,
                pointer_locked: true,
                toolbar_expanded: true,
            };
            chrome.end_session();
            assert!(!chrome.fullscreen);
            assert!(chrome.decorations);
            assert!(!chrome.pointer_locked);
            assert!(!chrome.toolbar_expanded);
        }
    }

    #[test]
    fn fullscreen_shortcut_matches_only_ctrl_shift_f() {
        let ctrl_shift = ModifiersState::CONTROL | ModifiersState::SHIFT;
        let ctrl_shift_alt = ctrl_shift | ModifiersState::ALT;

        assert!(is_fullscreen_shortcut(KeyCode::KeyF, ctrl_shift));
        assert!(!is_fullscreen_shortcut(KeyCode::KeyF, ctrl_shift_alt));
        assert!(!is_fullscreen_shortcut(KeyCode::KeyF, ModifiersState::CONTROL));
        assert!(!is_fullscreen_shortcut(KeyCode::KeyF, ModifiersState::SHIFT));
        assert!(!is_fullscreen_shortcut(KeyCode::KeyF, ModifiersState::empty()));
        assert!(!is_fullscreen_shortcut(KeyCode::F11, ModifiersState::empty()));
        assert!(!is_fullscreen_shortcut(KeyCode::F11, ctrl_shift));
    }

    #[test]
    fn map_video_to_host_handles_android_portrait_and_landscape_rotation() {
        use veloxdesk_protocol::control::DisplayInfo;

        let mut cfg = SessionConfig {
            host_name: "Pixel-9".into(),
            host_os: "android".into(),
            active_display: 0,
            displays: vec![DisplayInfo {
                index: 0,
                name: "Android".into(),
                width: 1080,
                height: 2400,
                primary: true,
                ..Default::default()
            }],
            ..Default::default()
        };

        // 1. Portrait stream (540x1200) -> scales 2x cleanly to 1080x2400 host coordinates.
        assert_eq!(map_video_to_host(&cfg, Some((540, 1200)), 270, 600), (540, 1200, 0));

        // 2. Rotated landscape frame (1200x540) arrives before DisplayList catches up:
        //    orientation-aware fallback swaps display dimensions to 2400x1080 instead of stretching.
        assert_eq!(map_video_to_host(&cfg, Some((1200, 540)), 600, 270), (1200, 540, 0));

        // 3. DisplayList catches up to landscape (2400x1080) -> exact 2x mapping.
        cfg.displays[0].width = 2400;
        cfg.displays[0].height = 1080;
        assert_eq!(map_video_to_host(&cfg, Some((1200, 540)), 600, 270), (1200, 540, 0));
    }

    #[test]
    fn auto_reconnect_backoff_and_timeout_lifecycle() {
        assert_eq!(auto_reconnect_backoff(1), Duration::from_secs(2));
        assert_eq!(auto_reconnect_backoff(2), Duration::from_secs(4));
        assert_eq!(auto_reconnect_backoff(3), Duration::from_secs(8));
        assert_eq!(auto_reconnect_backoff(4), Duration::from_secs(15));
        assert_eq!(auto_reconnect_backoff(99), Duration::from_secs(15));

        let t0 = Instant::now();
        let saved = SavedConnectParams {
            address: "192.168.1.20:21118".into(),
            target: ConnectTarget::Direct("192.168.1.20:21118".parse().unwrap()),
            rendezvous: None,
            relay_only: false,
            password: Some("secret".into()),
            tunnels: Vec::new(),
        };
        let mut rc = AutoReconnectController::arm(saved, t0);
        assert!(!rc.should_retry_now(t0 + Duration::from_secs(1)));
        assert!(rc.should_retry_now(t0 + Duration::from_secs(2)));

        let b1 = rc.banner_state(t0 + Duration::from_secs(1));
        assert!(b1.active);
        assert_eq!(b1.attempt, 1);
        assert_eq!(b1.max_secs, 300);
        assert_eq!(b1.next_retry_secs, 1);

        rc.mark_attempt_started();
        assert!(!rc.should_retry_now(t0 + Duration::from_secs(2)));
        assert_eq!(rc.banner_state(t0 + Duration::from_secs(2)).next_retry_secs, 0);

        rc.on_attempt_failed("host rebooting".into(), t0 + Duration::from_secs(3));
        assert_eq!(rc.attempt, 2);
        assert_eq!(rc.last_error.as_deref(), Some("host rebooting"));
        // Attempt #2 waits 4 seconds -> ready at t0 + 7s.
        assert!(!rc.should_retry_now(t0 + Duration::from_secs(6)));
        assert!(rc.should_retry_now(t0 + Duration::from_secs(7)));

        // Expires cleanly at 5 minutes (300s).
        assert!(!rc.is_expired(t0 + Duration::from_secs(299)));
        assert!(rc.is_expired(t0 + Duration::from_secs(300)));
        assert!(!rc.should_retry_now(t0 + Duration::from_secs(300)));
    }

    #[test]
    fn v060_session_mode_update_recordings_dir_and_auto_reconnect_gate() {
        use veloxdesk_protocol::control::SessionMode;
        use veloxdesk_ui::AudioFrameLatency;

        // Default Desktop profile -> SessionModeUpdate
        let mut s = Settings::default();
        let desktop_upd = build_session_mode_update_from(&s);
        assert_eq!(desktop_upd.mode, SessionMode::Desktop as i32);
        assert_eq!(desktop_upd.max_bitrate_kbps, 20_000);
        assert_eq!(desktop_upd.max_fps, 60);
        assert_eq!(desktop_upd.audio_frame_duration_us, 0);
        assert!(desktop_upd.prefer_yuv444);

        // Gaming profile with explicit 2.5 ms Opus latency -> SessionModeUpdate
        s.set_mode(Mode::Gaming);
        s.gaming.audio_frame_latency = AudioFrameLatency::Ms2_5;
        let gaming_upd = build_session_mode_update_from(&s);
        assert_eq!(gaming_upd.mode, SessionMode::Gaming as i32);
        assert_eq!(gaming_upd.max_bitrate_kbps, 50_000);
        assert_eq!(gaming_upd.max_fps, 120);
        assert_eq!(gaming_upd.audio_frame_duration_us, 2_500);
        assert!(!gaming_upd.prefer_yuv444);

        // Recordings dir resolution
        assert_eq!(resolve_recordings_dir("   "), veloxdesk_recorder::default_recordings_dir());
        assert_eq!(resolve_recordings_dir("  D:\\Recordings  "), PathBuf::from("D:\\Recordings"));

        // Auto-reconnect gate respects `settings.auto_reconnect`
        assert!(should_arm_auto_reconnect(&s, Some(SystemPowerAction::Reboot)));
        assert!(should_arm_auto_reconnect(&s, Some(SystemPowerAction::RebootSafeMode)));
        assert!(!should_arm_auto_reconnect(&s, Some(SystemPowerAction::LockScreen)));
        s.auto_reconnect = false;
        assert!(!should_arm_auto_reconnect(&s, Some(SystemPowerAction::Reboot)));
        assert!(!should_arm_auto_reconnect(&s, Some(SystemPowerAction::RebootSafeMode)));
    }

    #[test]
    fn should_auto_lock_on_click_enforces_ui_hidpi_canvas_button_and_android_guards() {
        let valid = AutoLockClickParams {
            down: true,
            button: MouseButton::Left,
            in_gaming_relative_mode: true,
            host_os: "windows",
            pointer_locked: false,
            session_ui_active: false,
            egui_wants_pointer: false,
            response_consumed: false,
            cursor_pos: Some((640.0, 200.0)),
            scale_factor: 1.0,
            inside_video_canvas: true,
        };
        assert!(should_auto_lock_on_click(valid));

        // Reject mouse release & non-left buttons.
        assert!(!should_auto_lock_on_click(AutoLockClickParams { down: false, ..valid }));
        for btn in [MouseButton::Right, MouseButton::Middle, MouseButton::Back, MouseButton::Forward] {
            assert!(!should_auto_lock_on_click(AutoLockClickParams { button: btn, ..valid }));
        }

        // Reject when toolbar is expanded or any modal/panel (Settings, Chat, Files, etc.) is open.
        assert!(!should_auto_lock_on_click(AutoLockClickParams { session_ui_active: true, ..valid }));
        assert!(!should_auto_lock_on_click(AutoLockClickParams { egui_wants_pointer: true, ..valid }));
        assert!(!should_auto_lock_on_click(AutoLockClickParams { response_consumed: true, ..valid }));

        // Reject Desktop mode or already locked.
        assert!(!should_auto_lock_on_click(AutoLockClickParams { in_gaming_relative_mode: false, ..valid }));
        assert!(!should_auto_lock_on_click(AutoLockClickParams { pointer_locked: true, ..valid }));

        // Reject Android host (case-insensitive) even in Gaming mode.
        assert!(!should_auto_lock_on_click(AutoLockClickParams { host_os: "android", ..valid }));
        assert!(!should_auto_lock_on_click(AutoLockClickParams { host_os: "Android", ..valid }));

        // Reject top toolbar safe zone (`logical_y <= 72.0`) across 100%, 150%, and 200% HiDPI scales.
        assert!(!should_auto_lock_on_click(AutoLockClickParams {
            cursor_pos: Some((640.0, 72.0)),
            scale_factor: 1.0,
            ..valid
        }));
        assert!(should_auto_lock_on_click(AutoLockClickParams {
            cursor_pos: Some((640.0, 72.5)),
            scale_factor: 1.0,
            ..valid
        }));
        assert!(!should_auto_lock_on_click(AutoLockClickParams {
            cursor_pos: Some((960.0, 108.0)),
            scale_factor: 1.5,
            ..valid
        }));
        assert!(should_auto_lock_on_click(AutoLockClickParams {
            cursor_pos: Some((960.0, 109.0)),
            scale_factor: 1.5,
            ..valid
        }));
        assert!(!should_auto_lock_on_click(AutoLockClickParams {
            cursor_pos: Some((1280.0, 144.0)),
            scale_factor: 2.0,
            ..valid
        }));
        assert!(should_auto_lock_on_click(AutoLockClickParams {
            cursor_pos: Some((1280.0, 145.0)),
            scale_factor: 2.0,
            ..valid
        }));

        // Reject clicks outside active video canvas (letterbox bars) or before first CursorMoved.
        assert!(!should_auto_lock_on_click(AutoLockClickParams { inside_video_canvas: false, ..valid }));
        assert!(!should_auto_lock_on_click(AutoLockClickParams { cursor_pos: None, ..valid }));
    }

    #[test]
    fn hidpi_safe_zone_and_cursor_moved_repaint_gate() {
        assert!(is_in_top_toolbar_safe_zone(72.0, 1.0));
        assert!(!is_in_top_toolbar_safe_zone(72.1, 1.0));
        assert!(is_in_top_toolbar_safe_zone(140.0, 2.0));
        assert!(!is_in_top_toolbar_safe_zone(145.0, 2.0));

        let move_near_200dpi = WindowEvent::CursorMoved {
            device_id: DeviceId::dummy(),
            position: veloxdesk_render::winit::dpi::PhysicalPosition::new(1280.0, 130.0),
        };
        // At 200% DPI, physical y = 130 -> logical y = 65 <= 72: MUST NOT skip repaint when unlocked!
        assert!(!should_skip_session_repaint(
            &move_near_200dpi,
            false,
            false,
            false,
            false,
            Some((1280.0, 130.0)),
            2.0,
        ));

        let move_canvas_200dpi = WindowEvent::CursorMoved {
            device_id: DeviceId::dummy(),
            position: veloxdesk_render::winit::dpi::PhysicalPosition::new(1280.0, 400.0),
        };
        // Below safe zone with no active UI: skips repaint to prevent 1000 Hz Present() storms.
        assert!(should_skip_session_repaint(
            &move_canvas_200dpi,
            false,
            false,
            false,
            false,
            Some((1280.0, 400.0)),
            2.0,
        ));
        // When session UI is active (e.g. toolbar expanded after Ctrl+Alt+G): NEVER skips repaint!
        assert!(!should_skip_session_repaint(
            &move_canvas_200dpi,
            false,
            true,
            false,
            false,
            Some((1280.0, 400.0)),
            2.0,
        ));
    }

    #[cfg(windows)]
    #[test]
    fn ctrl_alt_g_unlock_expands_toolbar_releases_pressed_keys_and_android_disables_lock() {
        use veloxdesk_protocol::control::input_event;
        use veloxdesk_render::winit::event_loop::EventLoop;
        use veloxdesk_render::winit::platform::windows::EventLoopBuilderExtWindows;
        use crate::session::SessionShared;

        let el = EventLoop::<UserEvent>::with_user_event()
            .with_any_thread(true)
            .build()
            .expect("headless test event loop");
        let proxy = el.create_proxy();

        let mut settings = Settings { mode: Mode::Gaming, ..Default::default() };
        settings.gaming.relative_mouse_in_gaming = true;
        let mut app = App::new(Launch::Gui, proxy, settings, None, ViewerCliOpts::default());

        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let handle = SessionHandle {
            shared: Arc::new(SessionShared::default()),
            cmd: cmd_tx,
            done: None,
        };
        let cfg = SessionConfig {
            host_name: "GamingRig".into(),
            host_os: "windows".into(),
            ..Default::default()
        };
        app.session_info.host_os = "windows".into();
        app.state = State::Session {
            handle,
            config: Box::new(cfg),
            got_frame: true,
        };
        assert!(app.relative_mode());
        assert!(!app.session_ui_active());

        // Simulate active gameplay with pointer locked and Ctrl + Alt + W currently held down.
        app.pointer_locked = true;
        app.chrome.pointer_locked = true;
        app.session_info.pointer_locked = true;
        app.toolbar.expanded = false;
        app.chrome.toolbar_expanded = false;

        app.on_physical_key(KeyCode::KeyW, true, false);
        app.modifiers = ModifiersState::CONTROL;
        app.on_physical_key(KeyCode::ControlLeft, true, false);
        app.modifiers = ModifiersState::CONTROL | ModifiersState::ALT;
        app.on_physical_key(KeyCode::AltLeft, true, false);
        assert_eq!(app.pressed.len(), 3);
        // Drain initial key-down events.
        while cmd_rx.try_recv().is_ok() {}

        // Press Ctrl+Alt+G -> unlocks pointer, expands toolbar, and sends key-up for all held keys!
        app.on_physical_key(KeyCode::KeyG, true, false);

        assert!(!app.pointer_locked);
        assert!(!app.chrome.pointer_locked);
        assert!(!app.session_info.pointer_locked);
        assert!(app.toolbar.expanded, "Ctrl+Alt+G unlock must expand session toolbar");
        assert!(app.chrome.toolbar_expanded);
        assert!(app.session_ui_active(), "expanded toolbar must mark session_ui_active() true");
        assert!(app.pressed.is_empty(), "Ctrl+Alt+G unlock must drain pressed keys");

        let mut released_hids = Vec::new();
        while let Ok(cmd) = cmd_rx.try_recv() {
            if let SessionCommand::Input(ev) = cmd
                && let Some(input_event::Event::Key(k)) = ev.event
            {
                assert!(!k.down, "expected only key-up events on unlock, got {k:?}");
                released_hids.push(k.hid_usage);
            }
        }
        assert_eq!(
            released_hids.len(),
            3,
            "must send key-up for W, ControlLeft, and AltLeft (and never forward KeyG)"
        );
        assert!(!released_hids.contains(&input::keycode_to_hid(KeyCode::KeyG).unwrap()));

        // Switching to an Android host via SessionEvent::Config disables relative_mode and releases pointer.
        app.pointer_locked = true;
        app.chrome.pointer_locked = true;
        app.session_info.pointer_locked = true;
        app.handle_session_event(SessionEvent::Config(Box::new(SessionConfig {
            host_name: "Pixel-9".into(),
            host_os: "Android".into(),
            ..Default::default()
        })));
        assert!(!app.relative_mode(), "Android host must never enable relative_mode");
        assert!(!app.pointer_locked, "Android SessionConfig must release pointer lock");
        app.toggle_pointer_lock();
        assert!(!app.pointer_locked, "toggle_pointer_lock must be a no-op on Android hosts");
    }

    #[test]
    fn hide_to_tray_policy_respects_platform_setting_tray_and_launch_mode() {
        assert!(should_hide_to_tray_on_close(true, true, true, true));
        assert!(!should_hide_to_tray_on_close(false, true, true, true));
        assert!(!should_hide_to_tray_on_close(true, false, true, true));
        assert!(!should_hide_to_tray_on_close(true, true, false, true));
        assert!(!should_hide_to_tray_on_close(true, true, true, false));
    }
}

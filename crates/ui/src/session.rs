//! Session toolbar (top-center overlay) and settings window.

use std::path::Path;

use veloxdesk_protocol::control::{DisplayInfo, SystemPowerAction};

use crate::auth::format_fingerprint;
use crate::connect::{UpdateUiState, format_device_id};
use crate::i18n::tr;
use crate::power::{PowerConfirmDialog, PowerConfirmOutcome, power_action_label};
use crate::settings::{
    AudioFrameLatency, AudioOutputDeviceItem, BackgroundServiceUiState, FpsCap, HostPrivacyMode, HostServiceUiStatus,
    Language, Mode, PasswordMode, Present, Quality, Scale, Settings, ThemePreference, VirtualMicInstallUiState,
};

/// What the toolbar / settings window asks the application to do.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolbarAction {
    SetLanguage(Language),
    SetTheme(ThemePreference),
    SetMode(Mode),
    SwitchDisplay(u32),
    SetQuality(Quality),
    SetFpsCap(FpsCap),
    SetYuv444(bool),
    SetPresent(Present),
    SetScale(Scale),
    SetAudio(bool),
    SetMic(bool),
    SetEchoCancellation(bool),
    SetNoiseSuppression(bool),
    SetAudioFrameLatency(AudioFrameLatency),
    SetClipboardSync(bool),
    SetPrivacyMode(bool),
    SetHud(bool),
    ToggleFiles,
    ToggleTerminal,
    ToggleTunnels,
    ToggleChat,
    ToggleRecording,
    OpenRecordingsFolder,
    SystemPower(SystemPowerAction),
    TogglePointerLock,
    ToggleHud,
    ToggleFullscreen,
    AndroidBack,
    AndroidHome,
    AndroidRecents,
    OpenSettings,
    CheckForUpdates,
    StartUpdate,
    SetPasswordMode(PasswordMode),
    SetPermanentPassword(String),
    ClearPermanentPassword,
    SetRequireAccept(bool),
    RemoveTrustedPeer(String),
    UpdateHostPolicy,
    RefreshAudioDevices,
    InstallVirtualMicDriver,
    SetCloseToTray(bool),
    SetLoginAutostart(bool),
    InstallHostService,
    StartHostService,
    RestartHostService,
    UninstallHostService,
    RefreshHostService,
    Disconnect,
}

/// Alias for [`ToolbarAction`] for callers referring to session toolbar actions.
pub type SessionAction = ToolbarAction;

/// Alias for [`ToolbarAction`] for callers referring to settings window actions.
pub type SettingsAction = ToolbarAction;

/// Format recording elapsed duration in milliseconds as `MM:SS` (or `H:MM:SS` once >= 1 hour).
pub fn format_recording_elapsed(elapsed_ms: u64) -> String {
    let total_secs = elapsed_ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

/// Format recording file size cleanly (`12.4 MB` / `12.4 МБ`, decimal megabytes for media files).
pub fn format_recording_size(bytes: u64, lang: Language) -> String {
    const KB: f64 = 1_000.0;
    const MB: f64 = 1_000_000.0;
    const GB: f64 = 1_000_000_000.0;
    let b = bytes as f64;
    let ru = lang == Language::Ru;
    if b >= GB {
        if ru { format!("{:.2} ГБ", b / GB) } else { format!("{:.2} GB", b / GB) }
    } else if b >= MB {
        if ru { format!("{:.1} МБ", b / MB) } else { format!("{:.1} MB", b / MB) }
    } else if b >= KB {
        if ru { format!("{:.0} КБ", b / KB) } else { format!("{:.0} KB", b / KB) }
    } else if ru {
        format!("{bytes} Б")
    } else {
        format!("{bytes} B")
    }
}

/// Session information shown in the toolbar.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub host_name: String,
    pub host_os: String,
    pub displays: Vec<DisplayInfo>,
    pub active_display: u32,
    pub hud_visible: bool,
    pub pointer_locked: bool,
    pub active_gamepads: u8,
    pub privacy_mode: bool,
    pub files_open: bool,
    pub terminal_open: bool,
    pub tunnels_open: bool,
    pub chat_open: bool,
    pub chat_unread: usize,
    pub allow_chat: bool,
    pub allow_power: bool,
    pub recording_active: bool,
    pub recording_waiting_keyframe: bool,
    pub recording_elapsed_ms: u64,
    pub recording_bytes: u64,
}

impl Default for SessionInfo {
    fn default() -> Self {
        Self {
            host_name: String::new(),
            host_os: String::new(),
            displays: Vec::new(),
            active_display: 0,
            hud_visible: false,
            pointer_locked: false,
            active_gamepads: 0,
            privacy_mode: false,
            files_open: false,
            terminal_open: false,
            tunnels_open: false,
            chat_open: false,
            chat_unread: 0,
            allow_chat: true,
            allow_power: false,
            recording_active: false,
            recording_waiting_keyframe: false,
            recording_elapsed_ms: 0,
            recording_bytes: 0,
        }
    }
}

#[derive(Debug, Default)]
pub struct SessionToolbar {
    pub expanded: bool,
    pub power_confirm: Option<PowerConfirmDialog>,
}

impl SessionToolbar {
    /// Draw the toolbar. Returns actions; `settings` is updated in place for choices.
    pub fn show(&mut self, ui: &mut egui::Ui, info: &SessionInfo, settings: &mut Settings) -> Vec<ToolbarAction> {
        let lang = settings.language;
        let t = tr(lang);
        let mut out = Vec::new();
        egui::Area::new(egui::Id::unique("veloxdesk-toolbar"))
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 0.0))
            .order(egui::Order::Foreground)
            .show(ui.ctx(), |ui| {
                let pal = crate::theme::palette_for(ui);
                crate::theme::toolbar_frame(ui).show(ui, |ui| {
                    let is_android = info.host_os.eq_ignore_ascii_case("android");
                    if !self.expanded {
                        ui.horizontal(|ui| {
                            if ui
                                .small_button((crate::icons::chevron_down_atom(10.0), t.app_title))
                                .on_hover_text(t.session_toolbar_tooltip)
                                .clicked()
                            {
                                self.expanded = true;
                            }
                            if !is_android {
                                if info.pointer_locked {
                                    ui.colored_label(pal.success, t.pointer_locked_pill);
                                } else if settings.mode == Mode::Gaming {
                                    let lock_pill = egui::Button::new(
                                        egui::RichText::new(t.toolbar_lock_cursor_btn)
                                            .strong()
                                            .small()
                                            .color(pal.badge_active_text),
                                    )
                                    .fill(pal.badge_active_bg)
                                    .small();
                                    if ui.add(lock_pill).on_hover_text(t.toolbar_lock_tooltip).clicked() {
                                        out.push(ToolbarAction::TogglePointerLock);
                                    }
                                }
                            }
                            if info.recording_active {
                                let elapsed = format_recording_elapsed(info.recording_elapsed_ms);
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    crate::icons::status_dot_widget(ui, 8.0, pal.danger);
                                    ui.colored_label(
                                        pal.danger,
                                        egui::RichText::new(format!("{} {elapsed}", t.toolbar_rec)).strong().small(),
                                    );
                                });
                            }
                            if info.chat_unread > 0 {
                                let badge_btn = egui::Button::new(
                                    egui::RichText::new(t.fmt_chat_with_unread(t.toolbar_chat, info.chat_unread))
                                        .strong()
                                        .small()
                                        .color(pal.badge_active_text),
                                )
                                .fill(pal.badge_active_bg)
                                .small();
                                if ui.add(badge_btn).on_hover_text(t.toolbar_chat_tooltip).clicked() {
                                    out.push(ToolbarAction::ToggleChat);
                                }
                            }
                        });
                        return;
                    }
                        ui.set_max_width((ui.ctx().content_rect().width() - 32.0).max(320.0));
                        ui.horizontal_wrapped(|ui| {
                            if crate::icons::icon_small_button(
                                ui,
                                egui::vec2(20.0, 18.0),
                                crate::icons::chevron_up_atom(10.0),
                            )
                            .on_hover_text(t.collapse_toolbar_tooltip)
                            .clicked()
                            {
                                self.expanded = false;
                            }
                            if !info.host_name.is_empty() {
                                ui.label(egui::RichText::new(&info.host_name).strong());
                                ui.separator();
                            }
                            for m in [Mode::Desktop, Mode::Gaming] {
                                if ui.selectable_label(settings.mode == m, m.label_for(lang)).clicked()
                                    && settings.mode != m
                                {
                                    settings.set_mode(m);
                                    out.push(ToolbarAction::SetMode(m));
                                }
                            }
                            let is_gaming = settings.mode == Mode::Gaming;
                            let prof = settings.active_mut();
                            ui.separator();
                            if info.displays.len() > 1 {
                                let current = info
                                    .displays
                                    .iter()
                                    .find(|d| d.index == info.active_display)
                                    .map(|d| t.display_label(d))
                                    .unwrap_or_else(|| t.display_numbered(info.active_display + 1));
                                egui::ComboBox::from_id_salt("veloxdesk-display")
                                    .selected_text(current)
                                    .show_ui(ui, |ui| {
                                        for d in &info.displays {
                                            if ui
                                                .selectable_label(d.index == info.active_display, t.display_label(d))
                                                .clicked()
                                                && d.index != info.active_display
                                            {
                                                out.push(ToolbarAction::SwitchDisplay(d.index));
                                            }
                                        }
                                    });
                            }
                            egui::ComboBox::from_id_salt("veloxdesk-quality")
                                .selected_text(prof.quality.label_for(lang))
                                .show_ui(ui, |ui| {
                                    for q in Quality::ALL {
                                        if ui.selectable_label(prof.quality == q, q.label_for(lang)).clicked()
                                            && prof.quality != q
                                        {
                                            prof.quality = q;
                                            out.push(ToolbarAction::SetQuality(q));
                                        }
                                    }
                                });
                            egui::ComboBox::from_id_salt("veloxdesk-scale")
                                .selected_text(prof.scale.label_for(lang))
                                .show_ui(ui, |ui| {
                                    for s in Scale::ALL {
                                        if ui.selectable_label(prof.scale == s, s.label_for(lang)).clicked()
                                            && prof.scale != s
                                        {
                                            prof.scale = s;
                                            out.push(ToolbarAction::SetScale(s));
                                        }
                                    }
                                });
                            egui::ComboBox::from_id_salt("veloxdesk-fps")
                                .selected_text(prof.fps_cap.label_for(lang))
                                .show_ui(ui, |ui| {
                                    for f in FpsCap::ALL {
                                        if ui.selectable_label(prof.fps_cap == f, f.label_for(lang)).clicked()
                                            && prof.fps_cap != f
                                        {
                                            prof.fps_cap = f;
                                            out.push(ToolbarAction::SetFpsCap(f));
                                        }
                                    }
                                });
                            if ui
                                .selectable_label(prof.audio_enabled, t.toolbar_audio)
                                .on_hover_text(t.toolbar_audio_tooltip)
                                .clicked()
                            {
                                prof.audio_enabled = !prof.audio_enabled;
                                out.push(ToolbarAction::SetAudio(prof.audio_enabled));
                            }
                            if ui
                                .selectable_label(prof.mic_enabled, t.toolbar_mic)
                                .on_hover_text(t.toolbar_mic_tooltip)
                                .clicked()
                            {
                                prof.mic_enabled = !prof.mic_enabled;
                                out.push(ToolbarAction::SetMic(prof.mic_enabled));
                            }
                            if !is_android {
                                let lock_clicked = if is_gaming {
                                    if info.pointer_locked {
                                        ui.add(
                                            egui::Button::new(
                                                egui::RichText::new(t.toolbar_unlock_cursor_btn)
                                                    .strong()
                                                    .color(pal.success),
                                            )
                                            .small(),
                                        )
                                        .on_hover_text(t.toolbar_lock_tooltip)
                                        .clicked()
                                    } else {
                                        ui.add(
                                            egui::Button::new(
                                                egui::RichText::new(t.toolbar_lock_cursor_btn)
                                                    .strong()
                                                    .color(pal.badge_active_text),
                                            )
                                            .fill(pal.badge_active_bg)
                                            .small(),
                                        )
                                        .on_hover_text(t.toolbar_lock_tooltip)
                                        .clicked()
                                    }
                                } else {
                                    ui.selectable_label(
                                        info.pointer_locked,
                                        if info.pointer_locked { t.toolbar_locked } else { t.toolbar_lock },
                                    )
                                    .on_hover_text(t.toolbar_lock_tooltip)
                                    .clicked()
                                };
                                if lock_clicked {
                                    out.push(ToolbarAction::TogglePointerLock);
                                }
                            }
                            if info.active_gamepads > 0 {
                                ui.label(t.toolbar_pads(info.active_gamepads));
                            }
                            if ui
                                .selectable_label(info.files_open, t.toolbar_files)
                                .on_hover_text(t.files_title)
                                .clicked()
                            {
                                out.push(ToolbarAction::ToggleFiles);
                            }
                            if ui
                                .selectable_label(info.terminal_open, t.toolbar_term)
                                .on_hover_text(t.terminal_title)
                                .clicked()
                            {
                                out.push(ToolbarAction::ToggleTerminal);
                            }
                            if ui
                                .selectable_label(info.tunnels_open, t.toolbar_tunnels)
                                .on_hover_text(t.tunnels_title)
                                .clicked()
                            {
                                out.push(ToolbarAction::ToggleTunnels);
                            }
                            {
                                let chat_label = t.fmt_chat_with_unread(t.toolbar_chat, info.chat_unread);
                                let chat_clicked = if info.chat_unread > 0 && !info.chat_open {
                                    ui.add(
                                        egui::Button::new(
                                            egui::RichText::new(chat_label)
                                                .strong()
                                                .color(pal.badge_active_text),
                                        )
                                        .fill(pal.badge_active_bg)
                                        .small(),
                                    )
                                    .on_hover_text(t.toolbar_chat_tooltip)
                                    .clicked()
                                } else {
                                    ui.selectable_label(info.chat_open, chat_label)
                                        .on_hover_text(t.toolbar_chat_tooltip)
                                        .clicked()
                                };
                                if chat_clicked {
                                    out.push(ToolbarAction::ToggleChat);
                                }
                            }
                            {
                                let rec_clicked = if info.recording_active {
                                    let elapsed = format_recording_elapsed(info.recording_elapsed_ms);
                                    let detail = if info.recording_waiting_keyframe {
                                        format!("{} {elapsed} · {}", t.toolbar_rec, t.toolbar_rec_waiting)
                                    } else {
                                        let size = format_recording_size(info.recording_bytes, lang);
                                        format!("{} {elapsed} · {size}", t.toolbar_rec)
                                    };
                                    ui.add(
                                        egui::Button::new((
                                            crate::icons::status_dot_atom(9.0, pal.danger),
                                            egui::RichText::new(detail).strong().color(pal.error_banner_text),
                                        ))
                                        .fill(pal.error_banner_bg)
                                        .stroke(egui::Stroke::new(1.0, pal.error_banner_stroke))
                                        .small(),
                                    )
                                    .on_hover_text(t.toolbar_rec_stop_tooltip)
                                    .clicked()
                                } else {
                                    ui.add(
                                        egui::Button::new((
                                            crate::icons::status_dot_atom(8.0, pal.danger),
                                            t.toolbar_rec,
                                        ))
                                        .small(),
                                    )
                                    .on_hover_text(t.toolbar_rec_start_tooltip)
                                    .clicked()
                                };
                                if rec_clicked {
                                    out.push(ToolbarAction::ToggleRecording);
                                }
                            }
                            if info.allow_power {
                                let menu_resp = ui.menu_button(t.toolbar_power, |ui| {
                                    for act in [
                                        SystemPowerAction::Reboot,
                                        SystemPowerAction::RebootSafeMode,
                                        SystemPowerAction::LockScreen,
                                        SystemPowerAction::Sleep,
                                    ] {
                                        if ui.button(power_action_label(act, lang)).clicked() {
                                            self.power_confirm =
                                                Some(PowerConfirmDialog::new(act, info.host_name.clone()));
                                            ui.close();
                                        }
                                    }
                                });
                                menu_resp.response.on_hover_text(t.toolbar_power_tooltip);
                            } else {
                                ui.add_enabled(false, egui::Button::new(t.toolbar_power).small())
                                    .on_disabled_hover_text(t.toolbar_power_denied_tooltip);
                            }
                            if ui
                                .selectable_label(info.privacy_mode, t.toolbar_privacy)
                                .on_hover_text(t.toolbar_privacy_tooltip)
                                .clicked()
                            {
                                out.push(ToolbarAction::SetPrivacyMode(!info.privacy_mode));
                            }
                            if ui
                                .selectable_label(prof.clipboard_sync, t.toolbar_clip)
                                .on_hover_text(t.toolbar_clip_tooltip)
                                .clicked()
                            {
                                prof.clipboard_sync = !prof.clipboard_sync;
                                out.push(ToolbarAction::SetClipboardSync(prof.clipboard_sync));
                            }
                            if ui
                                .selectable_label(info.hud_visible, t.toolbar_hud)
                                .on_hover_text("Ctrl+Shift+H")
                                .clicked()
                            {
                                out.push(ToolbarAction::ToggleHud);
                            }
                            if ui.small_button(t.toolbar_fullscreen).on_hover_text("Ctrl+Shift+F").clicked() {
                                out.push(ToolbarAction::ToggleFullscreen);
                            }
                            if info.host_os.eq_ignore_ascii_case("android") {
                                ui.separator();
                                if ui
                                    .small_button((crate::icons::arrow_left_atom(11.0), t.toolbar_android_back))
                                    .on_hover_text(t.toolbar_android_back_tooltip)
                                    .clicked()
                                {
                                    out.push(ToolbarAction::AndroidBack);
                                }
                                if ui
                                    .small_button((crate::icons::home_atom(11.0), t.toolbar_android_home))
                                    .on_hover_text(t.toolbar_android_home_tooltip)
                                    .clicked()
                                {
                                    out.push(ToolbarAction::AndroidHome);
                                }
                                if ui
                                    .small_button((crate::icons::recents_atom(11.0), t.toolbar_android_recents))
                                    .on_hover_text(t.toolbar_android_recents_tooltip)
                                    .clicked()
                                {
                                    out.push(ToolbarAction::AndroidRecents);
                                }
                            }
                            if crate::icons::icon_small_button(
                                ui,
                                egui::vec2(22.0, 18.0),
                                crate::icons::gear_atom(12.0),
                            )
                            .on_hover_text(t.settings_title)
                            .clicked()
                            {
                                out.push(ToolbarAction::OpenSettings);
                            }
                            if ui
                                .add(egui::Button::new(
                                    egui::RichText::new(t.toolbar_disconnect).color(pal.danger),
                                ))
                                .clicked()
                            {
                                out.push(ToolbarAction::Disconnect);
                            }
                        });
                    });
            });
        if let Some(dialog) = self.power_confirm.clone()
            && let Some(outcome) = dialog.show_for(ui.ctx(), lang)
        {
            self.power_confirm = None;
            if let PowerConfirmOutcome::Confirmed(action) = outcome {
                out.push(ToolbarAction::SystemPower(action));
            }
        }
        out
    }
}

#[cfg(test)]
fn display_label(d: &DisplayInfo) -> String {
    tr(Language::En).display_label(d)
}

/// Settings window (uses default settings path). Returns actions for settings that apply immediately.
pub fn settings_window(ctx: &egui::Context, open: &mut bool, settings: &mut Settings) -> Vec<ToolbarAction> {
    settings_window_at(ctx, open, settings, None)
}

/// Settings window with optional `--portable` override path. Returns actions for settings that apply immediately.
pub fn settings_window_at(
    ctx: &egui::Context,
    open: &mut bool,
    settings: &mut Settings,
    settings_path: Option<&Path>,
) -> Vec<ToolbarAction> {
    settings_window_full(ctx, open, settings, settings_path, None, None)
}

/// Settings window with optional `--portable` override path, build/commit display string (R6),
/// and auto-updater status/actions (R7).
pub fn settings_window_full(
    ctx: &egui::Context,
    open: &mut bool,
    settings: &mut Settings,
    settings_path: Option<&Path>,
    build_display: Option<&str>,
    update_state: Option<&UpdateUiState>,
) -> Vec<ToolbarAction> {
    settings_window_with_security(ctx, open, settings, settings_path, build_display, update_state, None)
}

/// Full Settings window including optional live permanent-password status notice (`"Hashing password…"` / `"Saved"`).
pub fn settings_window_with_security(
    ctx: &egui::Context,
    open: &mut bool,
    settings: &mut Settings,
    settings_path: Option<&Path>,
    build_display: Option<&str>,
    update_state: Option<&UpdateUiState>,
    pw_status: Option<&str>,
) -> Vec<ToolbarAction> {
    settings_window_with_host_audio(
        ctx,
        open,
        settings,
        settings_path,
        build_display,
        update_state,
        pw_status,
        &[],
        &VirtualMicInstallUiState::Idle,
    )
}

/// Full Settings window including runtime host audio output devices and built-in VB-CABLE installer state (v0.6.2).
#[allow(clippy::too_many_arguments)]
pub fn settings_window_with_host_audio(
    ctx: &egui::Context,
    open: &mut bool,
    settings: &mut Settings,
    settings_path: Option<&Path>,
    build_display: Option<&str>,
    update_state: Option<&UpdateUiState>,
    pw_status: Option<&str>,
    audio_devices: &[AudioOutputDeviceItem],
    virtual_mic_state: &VirtualMicInstallUiState,
) -> Vec<ToolbarAction> {
    settings_window_with_bg_service(
        ctx,
        open,
        settings,
        settings_path,
        build_display,
        update_state,
        pw_status,
        audio_devices,
        virtual_mic_state,
        &BackgroundServiceUiState::default(),
    )
}

/// Full Settings window including Background & Service Autostart state (v0.7.0).
#[allow(clippy::too_many_arguments)]
pub fn settings_window_with_bg_service(
    ctx: &egui::Context,
    open: &mut bool,
    settings: &mut Settings,
    settings_path: Option<&Path>,
    build_display: Option<&str>,
    update_state: Option<&UpdateUiState>,
    pw_status: Option<&str>,
    audio_devices: &[AudioOutputDeviceItem],
    virtual_mic_state: &VirtualMicInstallUiState,
    bg_service_state: &BackgroundServiceUiState,
) -> Vec<ToolbarAction> {
    let tab_id = egui::Id::unique("veloxdesk-settings-profile-tab");
    let pw_buf_id = egui::Id::unique("veloxdesk-settings-perm-pw-buf");
    let pw_err_id = egui::Id::unique("veloxdesk-settings-perm-pw-err");
    if !*open {
        ctx.data_mut(|d| {
            d.remove::<Mode>(tab_id);
            d.remove::<String>(pw_buf_id);
            d.remove::<bool>(pw_err_id);
        });
        return Vec::new();
    }

    let mut out = Vec::new();
    let before = settings.clone();
    let mut editing_mode: Mode = ctx.data_mut(|d| d.get_temp(tab_id).unwrap_or(settings.mode));
    let mut pw_buf: String = ctx.data_mut(|d| d.get_temp(pw_buf_id).unwrap_or_default());
    let mut pw_too_short: bool = ctx.data_mut(|d| d.get_temp(pw_err_id).unwrap_or(false));
    let lang = settings.language;
    let t = tr(lang);

    egui::Window::new(t.settings_title)
        .id(egui::Id::unique("veloxdesk-settings"))
        .open(open)
        .default_height(650.0)
        .resizable(false)
        .collapsible(false)
        .show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("veloxdesk-settings-scroll")
                .max_height(640.0)
                .show(ui, |ui| {
                    egui::Grid::new("veloxdesk-settings")
                        .num_columns(2)
                        .spacing([16.0, 5.0])
                        .show(ui, |ui| {
                    ui.label(t.settings_language_label).on_hover_text(t.tip_language);
                    ui.horizontal(|ui| {
                        for l in Language::ALL {
                            ui.selectable_value(&mut settings.language, l, l.label())
                                .on_hover_text(t.tip_language);
                        }
                    });
                    ui.end_row();

                    ui.label(t.settings_theme_label).on_hover_text(t.tip_theme);
                    ui.horizontal(|ui| {
                        for th in ThemePreference::ALL {
                            ui.selectable_value(&mut settings.theme, th, th.label_for(lang))
                                .on_hover_text(t.tip_theme);
                        }
                    });
                    ui.end_row();

                    ui.label(t.settings_default_mode).on_hover_text(t.tip_default_mode);
                    ui.horizontal(|ui| {
                        let d_changed = ui
                            .selectable_value(&mut settings.mode, Mode::Desktop, Mode::Desktop.label_for(lang))
                            .on_hover_text(t.tip_default_mode)
                            .changed();
                        let g_changed = ui
                            .selectable_value(&mut settings.mode, Mode::Gaming, Mode::Gaming.label_for(lang))
                            .on_hover_text(t.tip_default_mode)
                            .changed();
                        if d_changed || g_changed {
                            editing_mode = settings.mode;
                        }
                    });
                    ui.end_row();

                    ui.label(t.settings_editing_profile).on_hover_text(t.tip_editing_profile);
                    ui.horizontal(|ui| {
                        for m in [Mode::Desktop, Mode::Gaming] {
                            ui.selectable_value(&mut editing_mode, m, m.label_for(lang))
                                .on_hover_text(t.tip_editing_profile);
                        }
                        if ui
                            .button(t.settings_reset_profile_btn)
                            .on_hover_text(t.tip_reset_profile)
                            .clicked()
                        {
                            settings.reset_profile_defaults(editing_mode);
                        }
                    });
                    ui.end_row();

                    let prof = settings.profile_mut(editing_mode);

                    ui.label(t.settings_quality).on_hover_text(t.tip_quality);
                    egui::ComboBox::from_id_salt("set-quality")
                        .selected_text(prof.quality.label_for(lang))
                        .show_ui(ui, |ui| {
                            for q in Quality::ALL {
                                ui.selectable_value(&mut prof.quality, q, q.label_for(lang));
                            }
                        })
                        .response
                        .on_hover_text(t.tip_quality);
                    ui.end_row();

                    ui.label(t.settings_target_fps).on_hover_text(t.tip_target_fps);
                    egui::ComboBox::from_id_salt("set-fps")
                        .selected_text(prof.fps_cap.label_for(lang))
                        .show_ui(ui, |ui| {
                            for f in FpsCap::ALL {
                                ui.selectable_value(&mut prof.fps_cap, f, f.label_for(lang));
                            }
                        })
                        .response
                        .on_hover_text(t.tip_target_fps);
                    ui.end_row();

                    ui.label(t.settings_color_hdr).on_hover_text(t.tip_color_hdr);
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut prof.hdr_10bit, t.settings_hdr_10bit)
                            .on_hover_text(t.tip_hdr_10bit);
                        ui.checkbox(&mut prof.yuv444, t.settings_yuv444)
                            .on_hover_text(t.tip_yuv444);
                    });
                    ui.end_row();

                    ui.label(t.settings_presentation).on_hover_text(t.tip_presentation);
                    egui::ComboBox::from_id_salt("set-present")
                        .selected_text(prof.present.label_for(lang))
                        .show_ui(ui, |ui| {
                            for p in Present::ALL {
                                ui.selectable_value(&mut prof.present, p, p.label_for(lang));
                            }
                        })
                        .response
                        .on_hover_text(t.tip_presentation);
                    ui.end_row();

                    ui.label(t.settings_scaling).on_hover_text(t.tip_scaling);
                    egui::ComboBox::from_id_salt("set-scale")
                        .selected_text(prof.scale.label_for(lang))
                        .show_ui(ui, |ui| {
                            for s in Scale::ALL {
                                ui.selectable_value(&mut prof.scale, s, s.label_for(lang));
                            }
                        })
                        .response
                        .on_hover_text(t.tip_scaling);
                    ui.end_row();

                    ui.label(t.settings_perf_hud).on_hover_text(t.tip_perf_hud);
                    ui.checkbox(&mut prof.show_hud, t.settings_hud_show_on_connect)
                        .on_hover_text(t.tip_perf_hud);
                    ui.end_row();

                    ui.label(t.settings_decoder).on_hover_text(t.tip_decoder);
                    ui.checkbox(&mut prof.prefer_hw_decode, t.settings_prefer_hw_decode)
                        .on_hover_text(t.tip_decoder);
                    ui.end_row();

                    ui.label(t.settings_gaming_mouse).on_hover_text(t.tip_gaming_mouse);
                    ui.checkbox(&mut prof.relative_mouse_in_gaming, t.settings_relative_mouse)
                        .on_hover_text(t.tip_gaming_mouse);
                    ui.end_row();

                    ui.label(t.settings_clipboard).on_hover_text(t.tip_clipboard);
                    ui.checkbox(&mut prof.clipboard_sync, t.settings_clipboard_sync)
                        .on_hover_text(t.tip_clipboard);
                    ui.end_row();
                });

                    // v0.6.0 Audio & Voice section
                    ui.add_space(4.0);
                    ui.separator();
                    ui.label(egui::RichText::new(t.settings_audio_heading).strong());
                    ui.add_space(2.0);
                    egui::Grid::new("veloxdesk-settings-audio")
                        .num_columns(2)
                        .spacing([16.0, 5.0])
                        .show(ui, |ui| {
                            let prof = settings.profile_mut(editing_mode);
                            ui.label(t.settings_audio).on_hover_text(t.tip_audio);
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut prof.audio_enabled, t.settings_remote_audio)
                                    .on_hover_text(t.tip_remote_audio);
                                ui.checkbox(&mut prof.mic_enabled, t.settings_microphone)
                                    .on_hover_text(t.tip_microphone);
                            });
                            ui.end_row();

                            ui.label(t.settings_echo_cancellation).on_hover_text(t.tip_echo_cancellation);
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut prof.echo_cancellation, t.settings_echo_cancellation_cb)
                                    .on_hover_text(t.tip_echo_cancellation);
                                ui.checkbox(&mut prof.noise_suppression, t.settings_noise_suppression)
                                    .on_hover_text(t.tip_noise_suppression);
                            });
                            ui.end_row();

                            ui.label(t.settings_audio_frame_latency)
                                .on_hover_text(t.tip_audio_frame_latency);
                            egui::ComboBox::from_id_salt("set-audio-latency")
                                .selected_text(prof.audio_frame_latency.label_for(lang))
                                .show_ui(ui, |ui| {
                                    for lat in AudioFrameLatency::ALL {
                                        ui.selectable_value(
                                            &mut prof.audio_frame_latency,
                                            lat,
                                            lat.label_for(lang),
                                        );
                                    }
                                })
                                .response
                                .on_hover_text(t.tip_audio_frame_latency);
                            ui.end_row();
                        });

                    // v0.6.0 Recording & Session section
                    ui.add_space(4.0);
                    ui.separator();
                    ui.label(egui::RichText::new(t.settings_recording_heading).strong());
                    ui.add_space(2.0);
                    egui::Grid::new("veloxdesk-settings-recording")
                        .num_columns(2)
                        .spacing([16.0, 5.0])
                        .show(ui, |ui| {
                            ui.label(t.settings_recordings_dir).on_hover_text(t.tip_recordings_dir);
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut settings.recordings_dir)
                                        .hint_text(t.settings_recordings_dir_hint)
                                        .desired_width(200.0),
                                )
                                .on_hover_text(t.tip_recordings_dir);
                                if ui
                                    .button(t.settings_open_folder_btn)
                                    .on_hover_text(t.tip_open_folder)
                                    .clicked()
                                {
                                    out.push(SettingsAction::OpenRecordingsFolder);
                                }
                            });
                            ui.end_row();

                            ui.label(t.settings_auto_reconnect).on_hover_text(t.tip_auto_reconnect);
                            ui.checkbox(&mut settings.auto_reconnect, t.settings_auto_reconnect_cb)
                                .on_hover_text(t.tip_auto_reconnect);
                            ui.end_row();

                            ui.label(t.settings_rendezvous_server)
                                .on_hover_text(t.tip_rendezvous_server);
                            ui.add(
                                egui::TextEdit::singleline(&mut settings.rendezvous_server)
                                    .hint_text("127.0.0.1:21116")
                                    .desired_width(200.0),
                            )
                            .on_hover_text(t.tip_rendezvous_server);
                            ui.end_row();
                        });

                    // v0.3.0 Host Access & Security section
                    ui.add_space(10.0);
                    ui.separator();
                    ui.label(egui::RichText::new(t.settings_security_heading).strong());
                    ui.add_space(4.0);

                    let pal = crate::theme::palette_for(ui);
                    egui::Grid::new("veloxdesk-settings-security")
                        .num_columns(2)
                        .spacing([16.0, 8.0])
                        .show(ui, |ui| {
                            ui.label(t.settings_password_mode).on_hover_text(t.tip_password_mode);
                            egui::ComboBox::from_id_salt("set-password-mode")
                                .selected_text(settings.password_mode.label_for(lang))
                                .show_ui(ui, |ui| {
                                    for pm in PasswordMode::ALL {
                                        ui.selectable_value(&mut settings.password_mode, pm, pm.label_for(lang));
                                    }
                                })
                                .response
                                .on_hover_text(t.tip_password_mode);
                            ui.end_row();

                            if settings.password_mode == PasswordMode::Permanent && !settings.has_permanent_password() {
                                ui.label("");
                                ui.colored_label(
                                    pal.warning,
                                    egui::RichText::new(t.pw_mode_permanent_fallback_hint).small(),
                                );
                                ui.end_row();
                            }

                            ui.label(t.settings_permanent_password)
                                .on_hover_text(t.tip_permanent_password);
                            ui.vertical(|ui| {
                                let has_perm = settings.has_permanent_password();
                                ui.horizontal(|ui| {
                                    let (color, badge) = if has_perm {
                                        (pal.success, t.pw_status_set)
                                    } else {
                                        (pal.muted, t.pw_status_not_set)
                                    };
                                    ui.colored_label(color, egui::RichText::new(badge).strong())
                                        .on_hover_text(t.tip_permanent_password);
                                    if let Some(status) = pw_status
                                        && !status.is_empty()
                                    {
                                        ui.weak(status);
                                    }
                                });
                                ui.horizontal(|ui| {
                                    let resp = ui
                                        .add(
                                            egui::TextEdit::singleline(&mut pw_buf)
                                                .password(true)
                                                .hint_text(t.pw_new_placeholder)
                                                .desired_width(180.0),
                                        )
                                        .on_hover_text(t.tip_permanent_password);
                                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                    if ui.button(t.pw_save_btn).on_hover_text(t.tip_pw_save).clicked() || enter {
                                        if pw_buf.chars().count() < 6 {
                                            pw_too_short = true;
                                        } else {
                                            pw_too_short = false;
                                            let submitted = std::mem::take(&mut pw_buf);
                                            out.push(ToolbarAction::SetPermanentPassword(submitted));
                                        }
                                    }
                                    if has_perm
                                        && ui.button(t.pw_clear_btn).on_hover_text(t.tip_pw_clear).clicked()
                                    {
                                        pw_too_short = false;
                                        pw_buf.clear();
                                        out.push(ToolbarAction::ClearPermanentPassword);
                                    }
                                });
                                if pw_too_short {
                                    ui.colored_label(pal.danger, t.pw_too_short_err);
                                }
                            });
                            ui.end_row();

                            ui.label(t.settings_require_accept)
                                .on_hover_text(t.tip_settings_require_accept);
                            ui.checkbox(&mut settings.require_accept, t.require_accept_label)
                                .on_hover_text(t.tip_settings_require_accept);
                            ui.end_row();

                            ui.label(t.settings_host_permissions)
                                .on_hover_text(t.tip_host_permissions);
                            ui.vertical(|ui| {
                                egui::Grid::new("veloxdesk-settings-host-perms")
                                    .num_columns(2)
                                    .spacing([14.0, 4.0])
                                    .show(ui, |ui| {
                                        ui.checkbox(&mut settings.host_allow_input, t.host_perm_input)
                                            .on_hover_text(t.tip_host_permissions);
                                        ui.checkbox(&mut settings.host_allow_clipboard, t.host_perm_clipboard)
                                            .on_hover_text(t.tip_host_permissions);
                                        ui.end_row();
                                        ui.checkbox(&mut settings.host_allow_file_transfer, t.host_perm_file_transfer)
                                            .on_hover_text(t.tip_host_permissions);
                                        ui.checkbox(&mut settings.host_allow_audio, t.host_perm_audio)
                                            .on_hover_text(t.tip_host_permissions);
                                        ui.end_row();
                                        ui.checkbox(&mut settings.host_allow_chat, t.host_perm_chat)
                                            .on_hover_text(t.tip_host_permissions);
                                        ui.checkbox(
                                            &mut settings.host_allow_terminal_tunnel,
                                            t.host_perm_terminal_tunnel,
                                        )
                                        .on_hover_text(t.tip_host_permissions);
                                        ui.end_row();
                                        ui.checkbox(&mut settings.host_allow_power, t.host_perm_power)
                                            .on_hover_text(t.tip_host_permissions);
                                        ui.end_row();
                                    });
                            });
                            ui.end_row();

                            ui.label(t.settings_host_echo_exclusion)
                                .on_hover_text(t.tip_host_echo_exclusion);
                            ui.checkbox(&mut settings.host_echo_exclusion, t.settings_host_echo_exclusion_cb)
                                .on_hover_text(t.tip_host_echo_exclusion);
                            ui.end_row();

                            ui.label(t.settings_host_privacy_mode)
                                .on_hover_text(t.tip_host_privacy_mode);
                            egui::ComboBox::from_id_salt("set-host-privacy-mode")
                                .selected_text(settings.host_privacy_mode.label_for(lang))
                                .show_ui(ui, |ui| {
                                    for pm in HostPrivacyMode::ALL {
                                        ui.selectable_value(&mut settings.host_privacy_mode, pm, pm.label_for(lang));
                                    }
                                })
                                .response
                                .on_hover_text(t.tip_host_privacy_mode);
                            ui.end_row();

                            ui.label(t.settings_trusted_devices).on_hover_text(t.tip_trusted_devices);
                            ui.vertical(|ui| {
                                if settings.trusted_peers.is_empty() {
                                    ui.weak(t.trusted_devices_empty).on_hover_text(t.tip_trusted_devices);
                                } else {
                                    let mut revoke_key: Option<String> = None;
                                    for peer in &settings.trusted_peers {
                                        ui.horizontal(|ui| {
                                            let name = if peer.name.trim().is_empty() {
                                                t.unknown_device
                                            } else {
                                                peer.name.as_str()
                                            };
                                            ui.label(egui::RichText::new(name).strong());
                                            if !peer.device_id.is_empty() {
                                                ui.weak(format_device_id(&peer.device_id));
                                            }
                                            if !peer.fingerprint.is_empty() {
                                                ui.weak(format_fingerprint(&peer.fingerprint));
                                            }
                                            if crate::icons::icon_small_button(
                                                ui,
                                                egui::vec2(22.0, 20.0),
                                                crate::icons::delete_atom(12.0),
                                            )
                                            .on_hover_text(t.trusted_remove_tooltip)
                                            .clicked()
                                            {
                                                revoke_key = Some(peer.public_key_hex.clone());
                                            }
                                        });
                                    }
                                    if let Some(key) = revoke_key {
                                        out.push(ToolbarAction::RemoveTrustedPeer(key));
                                    }
                                }
                            });
                            ui.end_row();
                        });

                    ui.add_space(6.0);
                    render_host_mic_routing_card(ui, settings, audio_devices, virtual_mic_state, &mut out);

                    ui.add_space(6.0);
                    render_bg_service_card(ui, settings, bg_service_state, &mut out);

                    ui.add_space(6.0);
                    ui.separator();
                    egui::Grid::new("veloxdesk-settings-about")
                        .num_columns(2)
                        .spacing([16.0, 5.0])
                        .show(ui, |ui| {
                            let version_text = build_display
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .unwrap_or_else(|| format!("v{}", env!("CARGO_PKG_VERSION")));
                            ui.label(t.settings_version_label).on_hover_text(t.tip_version);
                            ui.label(egui::RichText::new(version_text).monospace())
                                .on_hover_text(t.tip_version);
                            ui.end_row();

                            ui.label(t.settings_updates_label).on_hover_text(t.tip_updates);
                            ui.horizontal(|ui| {
                                let pal = crate::theme::palette_for(ui);
                                let checking = matches!(
                                    update_state,
                                    Some(UpdateUiState::Checking | UpdateUiState::Downloading { .. })
                                );
                                if ui
                                    .add_enabled(!checking, egui::Button::new(t.update_check_btn))
                                    .on_hover_text(t.tip_updates)
                                    .clicked()
                                {
                                    out.push(ToolbarAction::CheckForUpdates);
                                }
                                if let Some(st) = update_state {
                                    match st {
                                        UpdateUiState::Idle => {}
                                        UpdateUiState::Checking => {
                                            ui.spinner();
                                            ui.weak(t.update_checking);
                                        }
                                        UpdateUiState::UpToDate => {
                                            ui.colored_label(pal.success, t.update_up_to_date);
                                        }
                                        UpdateUiState::Available { latest, .. } => {
                                            ui.colored_label(pal.info, t.fmt_update_available_short(latest));
                                            if ui.button(t.update_now_btn).on_hover_text(t.tip_updates).clicked() {
                                                out.push(ToolbarAction::StartUpdate);
                                            }
                                        }
                                        UpdateUiState::Downloading { status, .. } => {
                                            ui.spinner();
                                            ui.weak(if status.is_empty() {
                                                t.update_downloading
                                            } else {
                                                status.as_str()
                                            });
                                        }
                                        UpdateUiState::Error(e) => {
                                            ui.colored_label(pal.danger, t.fmt_update_error(e));
                                        }
                                    }
                                }
                            });
                            ui.end_row();
                        });
                });
        });

    if *open {
        ctx.data_mut(|d| {
            d.insert_temp(tab_id, editing_mode);
            d.insert_temp(pw_buf_id, pw_buf);
            d.insert_temp(pw_err_id, pw_too_short);
        });
    } else {
        ctx.data_mut(|d| {
            d.remove::<Mode>(tab_id);
            d.remove::<String>(pw_buf_id);
            d.remove::<bool>(pw_err_id);
        });
    }

    if *settings != before {
        if settings.language != before.language {
            out.push(ToolbarAction::SetLanguage(settings.language));
        }
        if settings.theme != before.theme {
            out.push(ToolbarAction::SetTheme(settings.theme));
        }
        if settings.password_mode != before.password_mode {
            out.push(ToolbarAction::SetPasswordMode(settings.password_mode));
        }
        if settings.require_accept != before.require_accept {
            out.push(ToolbarAction::SetRequireAccept(settings.require_accept));
        }
        if settings.close_to_tray != before.close_to_tray {
            out.push(ToolbarAction::SetCloseToTray(settings.close_to_tray));
        }
        let host_policy_changed = settings.host_allow_input != before.host_allow_input
            || settings.host_allow_clipboard != before.host_allow_clipboard
            || settings.host_allow_file_transfer != before.host_allow_file_transfer
            || settings.host_allow_audio != before.host_allow_audio
            || settings.host_allow_chat != before.host_allow_chat
            || settings.host_allow_terminal_tunnel != before.host_allow_terminal_tunnel
            || settings.host_allow_power != before.host_allow_power
            || settings.host_echo_exclusion != before.host_echo_exclusion
            || settings.host_privacy_mode != before.host_privacy_mode
            || settings.host_mic_output != before.host_mic_output;
        if host_policy_changed {
            out.push(SettingsAction::UpdateHostPolicy);
        }
        if settings.mode != before.mode {
            out.push(ToolbarAction::SetMode(settings.mode));
        } else {
            let cur = settings.active();
            let prev = before.active();
            if cur.present != prev.present {
                out.push(ToolbarAction::SetPresent(cur.present));
            }
            if cur.scale != prev.scale {
                out.push(ToolbarAction::SetScale(cur.scale));
            }
            if cur.quality != prev.quality {
                out.push(ToolbarAction::SetQuality(cur.quality));
            }
            if cur.fps_cap != prev.fps_cap {
                out.push(ToolbarAction::SetFpsCap(cur.fps_cap));
            }
            if cur.yuv444 != prev.yuv444 {
                out.push(ToolbarAction::SetYuv444(cur.yuv444));
            }
            if cur.audio_enabled != prev.audio_enabled {
                out.push(ToolbarAction::SetAudio(cur.audio_enabled));
            }
            if cur.mic_enabled != prev.mic_enabled {
                out.push(ToolbarAction::SetMic(cur.mic_enabled));
            }
            if cur.echo_cancellation != prev.echo_cancellation {
                out.push(ToolbarAction::SetEchoCancellation(cur.echo_cancellation));
            }
            if cur.noise_suppression != prev.noise_suppression {
                out.push(ToolbarAction::SetNoiseSuppression(cur.noise_suppression));
            }
            if cur.audio_frame_latency != prev.audio_frame_latency {
                out.push(ToolbarAction::SetAudioFrameLatency(cur.audio_frame_latency));
            }
            if cur.clipboard_sync != prev.clipboard_sync {
                out.push(ToolbarAction::SetClipboardSync(cur.clipboard_sync));
            }
            if cur.show_hud != prev.show_hud {
                out.push(ToolbarAction::SetHud(cur.show_hud));
            }
        }
        settings.save_to_or_default(settings_path);
    }
    out
}

fn render_bg_service_card(
    ui: &mut egui::Ui,
    settings: &mut Settings,
    bg: &BackgroundServiceUiState,
    out: &mut Vec<ToolbarAction>,
) {
    let t = tr(settings.language);
    let pal = crate::theme::palette_for(ui);

    egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(egui::RichText::new(t.settings_bg_service_heading).strong())
            .on_hover_text(t.tip_bg_service);
        ui.add_space(2.0);

        ui.checkbox(&mut settings.close_to_tray, t.settings_close_to_tray_cb)
            .on_hover_text(t.tip_close_to_tray);

        if cfg!(windows) {
            let mut login_auto = bg.login_autostart;
            if ui
                .checkbox(&mut login_auto, t.settings_login_autostart_cb)
                .on_hover_text(t.tip_login_autostart)
                .changed()
            {
                out.push(ToolbarAction::SetLoginAutostart(login_auto));
            }

            let busy = bg.busy.is_some();
            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(t.settings_service_status_label).on_hover_text(t.tip_bg_service);
                match bg.service_status {
                    HostServiceUiStatus::NotInstalled => {
                        ui.colored_label(pal.muted, egui::RichText::new(t.service_badge_not_installed).strong());
                    }
                    HostServiceUiStatus::Stopped => {
                        crate::icons::warning_widget(ui, 12.0, pal.warning);
                        ui.colored_label(pal.warning, egui::RichText::new(t.service_badge_stopped).strong());
                    }
                    HostServiceUiStatus::Running => {
                        crate::icons::check_widget(ui, 12.0, pal.success);
                        ui.colored_label(pal.success, egui::RichText::new(t.service_badge_running).strong());
                    }
                }
                if crate::icons::icon_small_button(ui, egui::vec2(24.0, 20.0), crate::icons::refresh_atom(12.0))
                    .on_hover_text(t.refresh_btn)
                    .clicked()
                {
                    out.push(ToolbarAction::RefreshHostService);
                }
                match bg.service_status {
                    HostServiceUiStatus::NotInstalled => {
                        if ui
                            .add_enabled(!busy, egui::Button::new(t.service_install_btn))
                            .on_hover_text(t.tip_service_install)
                            .clicked()
                        {
                            out.push(ToolbarAction::InstallHostService);
                        }
                    }
                    HostServiceUiStatus::Stopped => {
                        if ui
                            .add_enabled(!busy, egui::Button::new(t.service_start_btn))
                            .on_hover_text(t.tip_service_install)
                            .clicked()
                        {
                            out.push(ToolbarAction::StartHostService);
                        }
                        if ui
                            .add_enabled(!busy, egui::Button::new(t.service_uninstall_btn))
                            .on_hover_text(t.tip_service_uninstall)
                            .clicked()
                        {
                            out.push(ToolbarAction::UninstallHostService);
                        }
                    }
                    HostServiceUiStatus::Running => {
                        if ui
                            .add_enabled(!busy, egui::Button::new(t.service_restart_btn))
                            .on_hover_text(t.tip_service_restart)
                            .clicked()
                        {
                            out.push(ToolbarAction::RestartHostService);
                        }
                        if ui
                            .add_enabled(!busy, egui::Button::new(t.service_uninstall_btn))
                            .on_hover_text(t.tip_service_uninstall)
                            .clicked()
                        {
                            out.push(ToolbarAction::UninstallHostService);
                        }
                    }
                }
                if let Some(msg) = &bg.busy {
                    ui.spinner();
                    ui.weak(msg.as_str());
                }
            });

            if let Some(err) = &bg.error {
                ui.colored_label(pal.danger, err.as_str());
            }
            if !settings.has_permanent_password() && settings.trusted_peers.is_empty() {
                ui.colored_label(pal.warning, egui::RichText::new(t.service_unattended_hint).small());
            }
        }
    });
}

fn render_host_mic_routing_card(
    ui: &mut egui::Ui,
    settings: &mut Settings,
    audio_devices: &[AudioOutputDeviceItem],
    virtual_mic_state: &VirtualMicInstallUiState,
    out: &mut Vec<ToolbarAction>,
) {
    let lang = settings.language;
    let t = tr(lang);
    let pal = crate::theme::palette_for(ui);
    let detected_vcable = audio_devices.iter().find(|d| d.is_virtual_cable);

    egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(egui::RichText::new(t.settings_host_mic_routing_heading).strong())
            .on_hover_text(t.tip_host_mic_routing);
        ui.add_space(4.0);

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if let Some(vc) = detected_vcable {
                crate::icons::check_widget(ui, 12.0, pal.success);
                ui.colored_label(pal.success, t.fmt_host_mic_active(&vc.name));
            } else {
                crate::icons::warning_widget(ui, 13.0, pal.warning);
                ui.colored_label(pal.warning, t.host_mic_missing_warn);
            }
        });
        ui.add_space(6.0);

        let selected_label = match settings.host_mic_output.as_str() {
            "" | "auto" => t.host_mic_output_auto.to_string(),
            "speakers" | "default" => t.host_mic_output_speakers.to_string(),
            id => audio_devices
                .iter()
                .find(|d| d.id == id)
                .map(|d| d.name.clone())
                .unwrap_or_else(|| id.to_string()),
        };

        ui.horizontal(|ui| {
            ui.label(t.settings_host_mic_output_label).on_hover_text(t.tip_host_mic_routing);
            egui::ComboBox::from_id_salt("set-host-mic-output")
                .selected_text(selected_label)
                .width(240.0)
                .show_ui(ui, |ui| {
                    let is_auto = matches!(settings.host_mic_output.as_str(), "" | "auto");
                    if ui.selectable_label(is_auto, t.host_mic_output_auto).clicked() {
                        settings.host_mic_output = "auto".into();
                    }
                    let is_spk = matches!(settings.host_mic_output.as_str(), "speakers" | "default");
                    if ui.selectable_label(is_spk, t.host_mic_output_speakers).clicked() {
                        settings.host_mic_output = "speakers".into();
                    }
                    for dev in audio_devices {
                        let sel = settings.host_mic_output == dev.id;
                        if ui.selectable_label(sel, &dev.name).clicked() {
                            settings.host_mic_output = dev.id.clone();
                        }
                    }
                })
                .response
                .on_hover_text(t.tip_host_mic_routing);

            if crate::icons::icon_small_button(ui, egui::vec2(24.0, 20.0), crate::icons::refresh_atom(12.0))
                .on_hover_text(t.host_mic_refresh_tooltip)
                .clicked()
            {
                out.push(ToolbarAction::RefreshAudioDevices);
            }
        });

        if cfg!(windows) {
            ui.add_space(6.0);
            let installing = matches!(virtual_mic_state, VirtualMicInstallUiState::Installing(_));
            let btn_label = if detected_vcable.is_some() {
                t.vbcable_reinstall_btn
            } else {
                t.vbcable_install_btn
            };
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(!installing, egui::Button::new(btn_label))
                    .on_hover_text(t.tip_vbcable_install)
                    .clicked()
                {
                    out.push(ToolbarAction::InstallVirtualMicDriver);
                }
                if let VirtualMicInstallUiState::Installing(msg) = virtual_mic_state {
                    ui.spinner();
                    ui.weak(msg.as_str());
                }
            });
            match virtual_mic_state {
                VirtualMicInstallUiState::Installed(dev_name) => {
                    ui.colored_label(pal.success, t.fmt_vbcable_installed(dev_name.as_deref()));
                }
                VirtualMicInstallUiState::Error(err) => {
                    ui.colored_label(pal.danger, t.fmt_vbcable_error(err));
                }
                _ => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(f: impl FnMut(&mut egui::Ui)) {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, f);
        out.textures_delta.clear();
    }

    fn find_text_rect(shape: &egui::epaint::Shape, needle: &str) -> Option<egui::Rect> {
        match shape {
            egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| find_text_rect(s, needle)),
            egui::epaint::Shape::Text(ts) => {
                if ts.galley.text().contains(needle) {
                    Some(ts.galley.rect.translate(ts.pos.to_vec2()))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn find_all_text_rects(shape: &egui::epaint::Shape, needle: &str, out: &mut Vec<egui::Rect>) {
        match shape {
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    find_all_text_rects(s, needle, out);
                }
            }
            egui::epaint::Shape::Text(ts) if ts.galley.text().contains(needle) => {
                out.push(ts.galley.rect.translate(ts.pos.to_vec2()));
            }
            _ => {}
        }
    }

    fn shapes_contain_text(shapes: &[egui::epaint::ClippedShape], needle: &str) -> bool {
        shapes.iter().any(|c| find_text_rect(&c.shape, needle).is_some())
    }

    fn click_at(ctx: &egui::Context, pos: egui::Pos2, mut f: impl FnMut(&egui::Context)) {
        for pressed in [true, false] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
                events: vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| f(ui.ctx()));
            out.textures_delta.clear();
        }
    }

    #[test]
    fn widgets_render_headless() {
        let mut settings = Settings::default();
        let mut tb = SessionToolbar { expanded: true, ..Default::default() };
        let info = SessionInfo {
            host_name: "host".into(),
            host_os: "windows".into(),
            displays: vec![
                DisplayInfo { index: 0, name: "A".into(), width: 1920, height: 1080, primary: true, ..Default::default() },
                DisplayInfo { index: 1, name: "B".into(), width: 2560, height: 1440, ..Default::default() },
            ],
            active_display: 0,
            hud_visible: false,
            pointer_locked: true,
            active_gamepads: 2,
            privacy_mode: false,
            files_open: false,
            terminal_open: false,
            tunnels_open: false,
            allow_power: true,
            recording_active: true,
            recording_elapsed_ms: 83_000,
            recording_bytes: 12_400_000,
            chat_unread: 2,
            ..Default::default()
        };
        let mut screen = crate::connect::ConnectScreen::new(&settings);
        let mut open = true;
        run(|ui| {
            let a = tb.show(ui, &info, &mut settings);
            assert!(a.is_empty());
            let _ = screen.show(ui, &mut settings, false);
            let a = settings_window(ui.ctx(), &mut open, &mut Settings::default());
            assert!(a.is_empty());
        });
        assert_eq!(display_label(&info.displays[0]), "A (1920x1080, primary)");
    }

    #[test]
    fn toolbar_edits_active_profile_without_mutating_other_profile() {
        let ctx = egui::Context::default();
        let info = SessionInfo::default();
        let mut settings = Settings { mode: Mode::Gaming, ..Default::default() };
        let desktop_before = settings.desktop;
        let mut tb = SessionToolbar { expanded: true, ..Default::default() };

        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
                ..Default::default()
            },
            |ui| {
                let _ = tb.show(ui, &info, &mut settings);
            },
        );
        out.textures_delta.clear();
        out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
                ..Default::default()
            },
            |ui| {
                let _ = tb.show(ui, &info, &mut settings);
            },
        );
        out.textures_delta.clear();
        let audio_pos = out
            .shapes
            .iter()
            .find_map(|c| find_text_rect(&c.shape, "Audio"))
            .expect("Audio button in toolbar")
            .center();

        let mut emitted = Vec::new();
        for pressed in [true, false] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
                events: vec![
                    egui::Event::PointerMoved(audio_pos),
                    egui::Event::PointerButton {
                        pos: audio_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            };
            let mut out_click = ctx.run_ui(input, |ui| {
                emitted = tb.show(ui, &info, &mut settings);
            });
            out_click.textures_delta.clear();
        }
        assert_eq!(emitted, vec![ToolbarAction::SetAudio(false)]);
        assert!(!settings.gaming.audio_enabled);
        assert_eq!(settings.desktop, desktop_before);
    }

    #[test]
    fn settings_window_profile_tabs_edit_independently_and_respect_portable_path() {
        let dir = std::env::temp_dir().join(format!("veloxdesk-settings-tabs-{}", std::process::id()));
        let path = dir.join("veloxdesk-settings.json");
        let ctx = egui::Context::default();
        let mut settings = Settings { mode: Mode::Desktop, ..Default::default() };
        let mut open = true;

        let make_input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(make_input(), |ui| {
            let _ = settings_window_at(ui.ctx(), &mut open, &mut settings, Some(&path));
        });
        out.textures_delta.clear();
        out = ctx.run_ui(make_input(), |ui| {
            let _ = settings_window_at(ui.ctx(), &mut open, &mut settings, Some(&path));
        });
        out.textures_delta.clear();

        let edit_row = out
            .shapes
            .iter()
            .find_map(|c| find_text_rect(&c.shape, "Editing profile"))
            .expect("Editing profile label");
        let mut gaming_rects = Vec::new();
        for c in &out.shapes {
            find_all_text_rects(&c.shape, "Gaming", &mut gaming_rects);
        }
        let gaming_tab = gaming_rects
            .into_iter()
            .find(|r| (r.center().y - edit_row.center().y).abs() < 16.0)
            .expect("Gaming profile tab on Editing profile row")
            .center();

        let mut tab_actions = Vec::new();
        click_at(&ctx, gaming_tab, |c| {
            tab_actions = settings_window_at(c, &mut open, &mut settings, Some(&path));
        });
        assert!(tab_actions.is_empty());
        assert_eq!(settings.mode, Mode::Desktop);

        let mut out2 = ctx.run_ui(make_input(), |ui| {
            let _ = settings_window_at(ui.ctx(), &mut open, &mut settings, Some(&path));
        });
        out2.textures_delta.clear();
        let hdr_pos = out2
            .shapes
            .iter()
            .find_map(|c| find_text_rect(&c.shape, "10-bit HDR"))
            .expect("10-bit HDR checkbox")
            .center();

        let mut edit_actions = Vec::new();
        click_at(&ctx, hdr_pos, |c| {
            edit_actions = settings_window_at(c, &mut open, &mut settings, Some(&path));
        });
        assert!(edit_actions.is_empty(), "editing inactive profile must not emit live ToolbarActions");
        assert!(settings.gaming.hdr_10bit);
        assert!(!settings.desktop.hdr_10bit);
        let reloaded = Settings::load(&path).unwrap();
        assert!(reloaded.gaming.hdr_10bit);
        assert!(!reloaded.desktop.hdr_10bit);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn settings_window_switching_default_mode_emits_set_mode() {
        let dir = std::env::temp_dir().join(format!("veloxdesk-settings-mode-{}", std::process::id()));
        let path = dir.join("veloxdesk-settings.json");
        let ctx = egui::Context::default();
        let mut settings = Settings { mode: Mode::Desktop, ..Default::default() };
        let mut open = true;

        let make_input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
            ..Default::default()
        };
        let mut out0 = ctx.run_ui(make_input(), |ui| {
            let _ = settings_window_at(ui.ctx(), &mut open, &mut settings, Some(&path));
        });
        out0.textures_delta.clear();
        let mut out = ctx.run_ui(make_input(), |ui| {
            let _ = settings_window_at(ui.ctx(), &mut open, &mut settings, Some(&path));
        });
        out.textures_delta.clear();

        let default_row = out
            .shapes
            .iter()
            .find_map(|c| find_text_rect(&c.shape, "Default mode"))
            .expect("Default mode label");
        let mut gaming_rects = Vec::new();
        for c in &out.shapes {
            find_all_text_rects(&c.shape, "Gaming", &mut gaming_rects);
        }
        let gaming_btn = gaming_rects
            .into_iter()
            .find(|r| (r.center().y - default_row.center().y).abs() < 16.0)
            .expect("Gaming button on Default mode row")
            .center();

        let mut emitted = Vec::new();
        click_at(&ctx, gaming_btn, |c| {
            emitted = settings_window_at(c, &mut open, &mut settings, Some(&path));
        });
        assert_eq!(emitted, vec![ToolbarAction::SetMode(Mode::Gaming)]);
        assert_eq!(settings.mode, Mode::Gaming);
        assert_eq!(Settings::load(&path).unwrap().mode, Mode::Gaming);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn settings_tooltips_catalog_complete_en_and_ru() {
        let ctx = egui::Context::default();
        let mut init_out = ctx.run_ui(egui::RawInput::default(), |_| {});
        init_out.textures_delta.clear();
        let en = tr(Language::En);
        let ru = tr(Language::Ru);

        let pairs = [
            ("tip_language", en.tip_language, ru.tip_language),
            ("tip_theme", en.tip_theme, ru.tip_theme),
            ("tip_caps", en.tip_caps, ru.tip_caps),
            ("tip_default_mode", en.tip_default_mode, ru.tip_default_mode),
            ("tip_editing_profile", en.tip_editing_profile, ru.tip_editing_profile),
            ("tip_quality", en.tip_quality, ru.tip_quality),
            ("tip_target_fps", en.tip_target_fps, ru.tip_target_fps),
            ("tip_color_hdr", en.tip_color_hdr, ru.tip_color_hdr),
            ("tip_hdr_10bit", en.tip_hdr_10bit, ru.tip_hdr_10bit),
            ("tip_yuv444", en.tip_yuv444, ru.tip_yuv444),
            ("tip_audio", en.tip_audio, ru.tip_audio),
            ("tip_remote_audio", en.tip_remote_audio, ru.tip_remote_audio),
            ("tip_microphone", en.tip_microphone, ru.tip_microphone),
            ("tip_presentation", en.tip_presentation, ru.tip_presentation),
            ("tip_scaling", en.tip_scaling, ru.tip_scaling),
            ("tip_perf_hud", en.tip_perf_hud, ru.tip_perf_hud),
            ("tip_decoder", en.tip_decoder, ru.tip_decoder),
            ("tip_gaming_mouse", en.tip_gaming_mouse, ru.tip_gaming_mouse),
            ("tip_clipboard", en.tip_clipboard, ru.tip_clipboard),
            ("tip_rendezvous_server", en.tip_rendezvous_server, ru.tip_rendezvous_server),
            ("tip_version", en.tip_version, ru.tip_version),
            ("tip_updates", en.tip_updates, ru.tip_updates),
            ("tip_password_mode", en.tip_password_mode, ru.tip_password_mode),
            ("tip_permanent_password", en.tip_permanent_password, ru.tip_permanent_password),
            ("tip_pw_save", en.tip_pw_save, ru.tip_pw_save),
            ("tip_pw_clear", en.tip_pw_clear, ru.tip_pw_clear),
            ("tip_settings_require_accept", en.tip_settings_require_accept, ru.tip_settings_require_accept),
            ("tip_trusted_devices", en.tip_trusted_devices, ru.tip_trusted_devices),
            ("tip_echo_cancellation", en.tip_echo_cancellation, ru.tip_echo_cancellation),
            ("tip_echo_cancellation_gaming", en.tip_echo_cancellation_gaming, ru.tip_echo_cancellation_gaming),
            ("tip_recordings_dir", en.tip_recordings_dir, ru.tip_recordings_dir),
            ("tip_reset_profile", en.tip_reset_profile, ru.tip_reset_profile),
            ("tip_noise_suppression", en.tip_noise_suppression, ru.tip_noise_suppression),
            ("tip_audio_frame_latency", en.tip_audio_frame_latency, ru.tip_audio_frame_latency),
            ("tip_open_folder", en.tip_open_folder, ru.tip_open_folder),
            ("tip_auto_reconnect", en.tip_auto_reconnect, ru.tip_auto_reconnect),
            ("tip_host_permissions", en.tip_host_permissions, ru.tip_host_permissions),
            ("tip_host_echo_exclusion", en.tip_host_echo_exclusion, ru.tip_host_echo_exclusion),
            ("tip_host_privacy_mode", en.tip_host_privacy_mode, ru.tip_host_privacy_mode),
        ];
        for (name, e, r) in pairs {
            assert!(!e.trim().is_empty(), "{name} EN empty");
            assert!(!r.trim().is_empty(), "{name} RU empty");
            assert_ne!(e, r, "{name} EN and RU must differ");
            assert!(
                r.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)),
                "{name} RU must contain Cyrillic: {r:?}"
            );
            assert!(ctx.fonts_mut(|f| f.has_glyphs(&egui::FontId::proportional(14.0), r)));
        }
    }

    #[test]
    fn settings_window_hover_delay_shows_tooltips_in_en_and_ru() {
        fn run_settings_frame(
            ctx: &egui::Context,
            time: f64,
            events: Vec<egui::Event>,
            settings: &mut Settings,
            open: &mut bool,
        ) -> egui::FullOutput {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                let _ = settings_window_at(ui.ctx(), open, settings, None);
            });
            out.textures_delta.clear();
            out
        }

        for lang in Language::ALL {
            let t = tr(lang);
            let targets: Vec<(&str, &str)> = vec![
                (t.settings_quality, t.tip_quality),
                (Quality::Balanced.label_for(lang), t.tip_quality),
                (t.settings_hdr_10bit, t.tip_hdr_10bit),
                (t.settings_microphone, t.tip_microphone),
                (Language::Ru.label(), t.tip_language),
                (t.settings_theme_label, t.tip_theme),
                (t.settings_rendezvous_server, t.tip_rendezvous_server),
            ];
            for (needle, expected_tip) in targets {
                let ctx = egui::Context::default();
                let mut settings = Settings { language: lang, ..Default::default() };
                let mut open = true;

                let _ = run_settings_frame(&ctx, 0.0, Vec::new(), &mut settings, &mut open);
                let warm = run_settings_frame(&ctx, 0.02, Vec::new(), &mut settings, &mut open);
                let pos = warm
                    .shapes
                    .iter()
                    .find_map(|c| find_text_rect(&c.shape, needle))
                    .unwrap_or_else(|| panic!("target {needle:?} not found for {lang:?}"))
                    .center();

                let move_out = run_settings_frame(
                    &ctx,
                    0.10,
                    vec![egui::Event::PointerMoved(pos)],
                    &mut settings,
                    &mut open,
                );
                assert!(
                    !shapes_contain_text(&move_out.shapes, expected_tip),
                    "tooltip {expected_tip:?} should not appear immediately on move"
                );

                let pre_delay = run_settings_frame(&ctx, 0.15, Vec::new(), &mut settings, &mut open);
                assert!(
                    !shapes_contain_text(&pre_delay.shapes, expected_tip),
                    "tooltip {expected_tip:?} should not appear before 0.5s hover delay"
                );
                let delay = pre_delay.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
                assert!(
                    delay <= std::time::Duration::from_secs_f32(0.55),
                    "egui must schedule repaint <= 0.55s for hover tooltip wakeup, got {delay:?}"
                );

                let _ = run_settings_frame(&ctx, 0.75, Vec::new(), &mut settings, &mut open);
                let post_delay = run_settings_frame(&ctx, 0.76, Vec::new(), &mut settings, &mut open);
                assert!(
                    shapes_contain_text(&post_delay.shapes, expected_tip),
                    "tooltip {expected_tip:?} should appear after holding cursor on {needle:?} ({lang:?})"
                );

                let leave_out = run_settings_frame(
                    &ctx,
                    0.80,
                    vec![egui::Event::PointerMoved(egui::pos2(5.0, 5.0))],
                    &mut settings,
                    &mut open,
                );
                assert!(
                    !shapes_contain_text(&leave_out.shapes, expected_tip),
                    "tooltip {expected_tip:?} should hide when pointer leaves"
                );
            }
        }
    }

    #[test]
    fn settings_window_switching_theme_emits_set_theme_and_persists() {
        let dir = std::env::temp_dir().join(format!("veloxdesk-settings-theme-{}", std::process::id()));
        let path = dir.join("veloxdesk-settings.json");
        let ctx = egui::Context::default();
        let mut settings = Settings::default();
        let mut open = true;
        let make_input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
            ..Default::default()
        };

        let mut out = ctx.run_ui(make_input(), |ui| {
            let _ = settings_window_at(ui.ctx(), &mut open, &mut settings, Some(&path));
        });
        out.textures_delta.clear();
        out = ctx.run_ui(make_input(), |ui| {
            let _ = settings_window_at(ui.ctx(), &mut open, &mut settings, Some(&path));
        });
        out.textures_delta.clear();

        let light_pos = out
            .shapes
            .iter()
            .find_map(|c| find_text_rect(&c.shape, "Light"))
            .expect("Light theme button in Settings")
            .center();

        let mut emitted = Vec::new();
        click_at(&ctx, light_pos, |c| {
            let a = settings_window_at(c, &mut open, &mut settings, Some(&path));
            if !a.is_empty() {
                emitted = a;
            }
        });
        assert_eq!(emitted, vec![ToolbarAction::SetTheme(ThemePreference::Light)]);
        assert_eq!(settings.theme, ThemePreference::Light);
        assert_eq!(Settings::load(&path).unwrap().theme, ThemePreference::Light);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn android_toolbar_nav_buttons_visibility_and_actions() {
        let make_input = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
            events,
            ..Default::default()
        };

        // Non-Android host must NOT display Android nav buttons.
        {
            let ctx = egui::Context::default();
            let mut settings = Settings::default();
            let mut tb = SessionToolbar { expanded: true, ..Default::default() };
            let win_info = SessionInfo { host_name: "win-pc".into(), host_os: "windows".into(), ..Default::default() };
            let mut out = ctx.run_ui(make_input(Vec::new()), |ui| {
                let _ = tb.show(ui, &win_info, &mut settings);
            });
            out.textures_delta.clear();
            assert!(!shapes_contain_text(&out.shapes, "Recents"));
            assert!(!shapes_contain_text(&out.shapes, "Home"));
        }

        // Android host shows localized Back / Home / Recents and emits the right ToolbarAction.
        for lang in Language::ALL {
            let t = tr(lang);
            let ctx = egui::Context::default();
            let mut settings = Settings { language: lang, ..Default::default() };
            let mut tb = SessionToolbar { expanded: true, ..Default::default() };
            let android_info = SessionInfo {
                host_name: "Pixel-9".into(),
                host_os: "Android".into(),
                ..Default::default()
            };

            let mut out = ctx.run_ui(make_input(Vec::new()), |ui| {
                let _ = tb.show(ui, &android_info, &mut settings);
            });
            out.textures_delta.clear();
            out = ctx.run_ui(make_input(Vec::new()), |ui| {
                let _ = tb.show(ui, &android_info, &mut settings);
            });
            out.textures_delta.clear();

            for (label, expected) in [
                (t.toolbar_android_back, ToolbarAction::AndroidBack),
                (t.toolbar_android_home, ToolbarAction::AndroidHome),
                (t.toolbar_android_recents, ToolbarAction::AndroidRecents),
            ] {
                let pos = out
                    .shapes
                    .iter()
                    .find_map(|c| find_text_rect(&c.shape, label))
                    .unwrap_or_else(|| panic!("missing Android nav button {label:?} ({lang:?})"))
                    .center();
                let mut emitted = Vec::new();
                for pressed in [true, false] {
                    let mut c = ctx.run_ui(
                        make_input(vec![
                            egui::Event::PointerMoved(pos),
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ]),
                        |ui| {
                            let a = tb.show(ui, &android_info, &mut settings);
                            if !a.is_empty() {
                                emitted = a;
                            }
                        },
                    );
                    c.textures_delta.clear();
                }
                assert_eq!(emitted, vec![expected], "button {label:?} ({lang:?})");
            }
        }
    }

    #[test]
    fn recording_duration_and_size_formatting() {
        assert_eq!(format_recording_elapsed(0), "00:00");
        assert_eq!(format_recording_elapsed(65_000), "01:05");
        assert_eq!(format_recording_elapsed(3_661_000), "1:01:01");
        assert_eq!(format_recording_size(512, Language::En), "512 B");
        assert_eq!(format_recording_size(12_400_000, Language::En), "12.4 MB");
        assert_eq!(format_recording_size(12_400_000, Language::Ru), "12.4 МБ");
    }

    #[test]
    fn power_confirm_modal_gates_system_power_action() {
        let ctx = egui::Context::default();
        let make_input = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
            events,
            ..Default::default()
        };
        let mut settings = Settings::default();
        let info = SessionInfo { host_name: "HostPC".into(), allow_power: true, ..Default::default() };
        let mut tb = SessionToolbar {
            expanded: true,
            power_confirm: Some(PowerConfirmDialog::new(SystemPowerAction::Reboot, "HostPC".into())),
        };
        let mut out = ctx.run_ui(make_input(Vec::new()), |ui| {
            let actions = tb.show(ui, &info, &mut settings);
            assert!(actions.is_empty());
        });
        out.textures_delta.clear();
        out = ctx.run_ui(make_input(Vec::new()), |ui| {
            let actions = tb.show(ui, &info, &mut settings);
            assert!(actions.is_empty());
        });
        out.textures_delta.clear();
        let mut confirm_rects = Vec::new();
        for c in &out.shapes {
            find_all_text_rects(&c.shape, "Confirm", &mut confirm_rects);
        }
        // Pick the bottom-most "Confirm" rect (the Confirm button, not the window title bar).
        let confirm_pos = confirm_rects
            .into_iter()
            .max_by(|a, b| a.center().y.total_cmp(&b.center().y))
            .expect("Confirm button in PowerConfirmDialog")
            .center();
        let mut emitted = Vec::new();
        for pressed in [true, false] {
            let mut c = ctx.run_ui(
                make_input(vec![
                    egui::Event::PointerMoved(confirm_pos),
                    egui::Event::PointerButton {
                        pos: confirm_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]),
                |ui| {
                    let a = tb.show(ui, &info, &mut settings);
                    if !a.is_empty() {
                        emitted = a;
                    }
                },
            );
            c.textures_delta.clear();
        }
        assert_eq!(emitted, vec![ToolbarAction::SystemPower(SystemPowerAction::Reboot)]);
        assert!(tb.power_confirm.is_none());
    }

    #[test]
    fn settings_window_reset_profile_open_folder_gaming_aec_and_host_policy_actions() {
        let dir = std::env::temp_dir().join(format!("veloxdesk-settings-v060-{}", std::process::id()));
        let path = dir.join("settings.json");
        let make_input = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
            events,
            ..Default::default()
        };

        // 1. Gaming mode: AEC and Noise Suppression are both user-toggleable; Reset profile restores defaults.
        {
            let ctx = egui::Context::default();
            let mut settings = Settings { mode: Mode::Gaming, ..Default::default() };
            settings.gaming.quality = Quality::Low;
            settings.gaming.yuv444 = true;
            settings.gaming.audio_frame_latency = AudioFrameLatency::Ms20;
            settings.desktop.quality = Quality::Ultra;
            let mut open = true;

            let mut out = ctx.run_ui(make_input(Vec::new()), |ui| {
                let _ = settings_window_at(ui.ctx(), &mut open, &mut settings, Some(&path));
            });
            out.textures_delta.clear();
            out = ctx.run_ui(make_input(Vec::new()), |ui| {
                let _ = settings_window_at(ui.ctx(), &mut open, &mut settings, Some(&path));
            });
            out.textures_delta.clear();

            // Toggle AEC OFF in Gaming mode (no longer locked).
            let aec_pos = out
                .shapes
                .iter()
                .find_map(|c| find_text_rect(&c.shape, tr(Language::En).settings_echo_cancellation_cb))
                .expect("AEC checkbox in Gaming mode")
                .center();
            let mut aec_actions = Vec::new();
            click_at(&ctx, aec_pos, |c| {
                let a = settings_window_at(c, &mut open, &mut settings, Some(&path));
                if !a.is_empty() {
                    aec_actions = a;
                }
            });
            assert!(!settings.gaming.echo_cancellation);
            assert_eq!(aec_actions, vec![ToolbarAction::SetEchoCancellation(false)]);

            // Toggle Noise Suppression OFF in Gaming mode.
            let ns_pos = out
                .shapes
                .iter()
                .find_map(|c| find_text_rect(&c.shape, tr(Language::En).settings_noise_suppression))
                .expect("Noise suppression checkbox")
                .center();
            let mut ns_actions = Vec::new();
            click_at(&ctx, ns_pos, |c| {
                let a = settings_window_at(c, &mut open, &mut settings, Some(&path));
                if !a.is_empty() {
                    ns_actions = a;
                }
            });
            assert!(!settings.gaming.noise_suppression);
            assert_eq!(ns_actions, vec![ToolbarAction::SetNoiseSuppression(false)]);

            // Click "Reset profile defaults" -> restores Gaming defaults without touching Desktop.
            let reset_pos = out
                .shapes
                .iter()
                .find_map(|c| find_text_rect(&c.shape, tr(Language::En).settings_reset_profile_btn))
                .expect("Reset profile defaults button")
                .center();
            let mut reset_actions = Vec::new();
            click_at(&ctx, reset_pos, |c| {
                let a = settings_window_at(c, &mut open, &mut settings, Some(&path));
                if !a.is_empty() {
                    reset_actions = a;
                }
            });
            assert_eq!(settings.gaming, crate::settings::StreamSettings::default_for(Mode::Gaming));
            assert_eq!(settings.desktop.quality, Quality::Ultra);
            assert!(reset_actions.contains(&ToolbarAction::SetQuality(Quality::High)));
            assert!(reset_actions.contains(&ToolbarAction::SetYuv444(false)));
            assert!(reset_actions.contains(&ToolbarAction::SetEchoCancellation(true)));
            assert!(reset_actions.contains(&ToolbarAction::SetNoiseSuppression(true)));
            assert!(reset_actions.contains(&ToolbarAction::SetAudioFrameLatency(AudioFrameLatency::Auto)));

            // Click "Open folder" -> emits SettingsAction::OpenRecordingsFolder.
            let folder_pos = out
                .shapes
                .iter()
                .find_map(|c| find_text_rect(&c.shape, tr(Language::En).settings_open_folder_btn))
                .expect("Open folder button")
                .center();
            let mut folder_actions = Vec::new();
            click_at(&ctx, folder_pos, |c| {
                let a = settings_window_at(c, &mut open, &mut settings, Some(&path));
                if !a.is_empty() {
                    folder_actions = a;
                }
            });
            assert_eq!(folder_actions, vec![SettingsAction::OpenRecordingsFolder]);
        }

        // 2. Host policy toggle emits SettingsAction::UpdateHostPolicy.
        {
            let ctx = egui::Context::default();
            let mut settings = Settings::default();
            let mut open = true;
            let mut last_shapes = Vec::new();
            let mut win_center = egui::pos2(300.0, 300.0);
            for step in 0..5 {
                let events = if step >= 2 {
                    vec![
                        egui::Event::PointerMoved(win_center),
                        egui::Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta: egui::vec2(0.0, -600.0),
                            modifiers: egui::Modifiers::NONE,
                            phase: egui::TouchPhase::Move,
                            source: egui::MouseWheelSource::Trackpad,
                        },
                    ]
                } else {
                    Vec::new()
                };
                let mut out = ctx.run_ui(make_input(events), |ui| {
                    let _ = settings_window_at(ui.ctx(), &mut open, &mut settings, Some(&path));
                });
                out.textures_delta.clear();
                if step == 1
                    && let Some(r) = out
                        .shapes
                        .iter()
                        .find_map(|c| find_text_rect(&c.shape, tr(Language::En).settings_quality))
                {
                    win_center = r.center();
                }
                last_shapes = out.shapes;
            }
            let power_pos = last_shapes
                .iter()
                .find_map(|c| find_text_rect(&c.shape, tr(Language::En).host_perm_power))
                .expect("Remote Power / Reboot checkbox in Host Access & Security")
                .center();
            let mut policy_actions = Vec::new();
            click_at(&ctx, power_pos, |c| {
                let a = settings_window_at(c, &mut open, &mut settings, Some(&path));
                if !a.is_empty() {
                    policy_actions = a;
                }
            });
            assert!(settings.host_allow_power);
            assert!(settings.host_default_permissions().allow_power);
            assert_eq!(policy_actions, vec![SettingsAction::UpdateHostPolicy]);
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn gaming_lock_cursor_button_renders_in_en_and_ru_without_missing_glyphs() {
        fn verify_shapes_have_glyphs(ctx: &egui::Context, shape: &egui::epaint::Shape) {
            match shape {
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        verify_shapes_have_glyphs(ctx, s);
                    }
                }
                egui::epaint::Shape::Text(ts) => {
                    for section in &ts.galley.job.sections {
                        let range = section.byte_range.start.0..section.byte_range.end.0;
                        let slice = &ts.galley.job.text[range];
                        let printable: String = slice.chars().filter(|c| !c.is_control()).collect();
                        let ok = ctx.fonts_mut(|f| f.has_glyphs(&section.format.font_id, &printable));
                        assert!(ok, "missing glyph in rendered text section: {slice:?}");
                    }
                }
                _ => {}
            }
        }

        let make_input = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
            events,
            ..Default::default()
        };

        for lang in Language::ALL {
            let t = tr(lang);

            // 1. Collapsed toolbar in Gaming mode (unlocked, Windows host): shows 1-click Lock Cursor pill.
            {
                let ctx = egui::Context::default();
                let mut settings = Settings { language: lang, mode: Mode::Gaming, ..Default::default() };
                let mut tb = SessionToolbar { expanded: false, ..Default::default() };
                let info = SessionInfo {
                    host_name: "GamingPC".into(),
                    host_os: "windows".into(),
                    pointer_locked: false,
                    ..Default::default()
                };
                let mut out = ctx.run_ui(make_input(Vec::new()), |ui| {
                    let _ = tb.show(ui, &info, &mut settings);
                });
                out.textures_delta.clear();
                out = ctx.run_ui(make_input(Vec::new()), |ui| {
                    let _ = tb.show(ui, &info, &mut settings);
                });
                out.textures_delta.clear();
                for clipped in &out.shapes {
                    verify_shapes_have_glyphs(&ctx, &clipped.shape);
                }
                let lock_pos = out
                    .shapes
                    .iter()
                    .find_map(|c| find_text_rect(&c.shape, t.toolbar_lock_cursor_btn))
                    .unwrap_or_else(|| panic!("collapsed Gaming Lock Cursor pill missing for {lang:?}"))
                    .center();
                let mut emitted = Vec::new();
                for pressed in [true, false] {
                    let mut c = ctx.run_ui(
                        make_input(vec![
                            egui::Event::PointerMoved(lock_pos),
                            egui::Event::PointerButton {
                                pos: lock_pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ]),
                        |ui| {
                            let a = tb.show(ui, &info, &mut settings);
                            if !a.is_empty() {
                                emitted = a;
                            }
                        },
                    );
                    c.textures_delta.clear();
                }
                assert_eq!(emitted, vec![ToolbarAction::TogglePointerLock]);
            }

            // 2. Expanded toolbar in Gaming mode (unlocked & locked, Windows host): renders EN/RU labels cleanly.
            for (locked, expected_label) in [
                (false, t.toolbar_lock_cursor_btn),
                (true, t.toolbar_unlock_cursor_btn),
            ] {
                let ctx = egui::Context::default();
                let mut settings = Settings { language: lang, mode: Mode::Gaming, ..Default::default() };
                let mut tb = SessionToolbar { expanded: true, ..Default::default() };
                let info = SessionInfo {
                    host_name: "GamingPC".into(),
                    host_os: "windows".into(),
                    pointer_locked: locked,
                    ..Default::default()
                };
                let mut out = ctx.run_ui(make_input(Vec::new()), |ui| {
                    let _ = tb.show(ui, &info, &mut settings);
                });
                out.textures_delta.clear();
                out = ctx.run_ui(make_input(Vec::new()), |ui| {
                    let _ = tb.show(ui, &info, &mut settings);
                });
                out.textures_delta.clear();
                for clipped in &out.shapes {
                    verify_shapes_have_glyphs(&ctx, &clipped.shape);
                }
                let btn_pos = out
                    .shapes
                    .iter()
                    .find_map(|c| find_text_rect(&c.shape, expected_label))
                    .unwrap_or_else(|| panic!("expanded Gaming cursor button {expected_label:?} missing ({lang:?})"))
                    .center();
                let mut emitted = Vec::new();
                for pressed in [true, false] {
                    let mut c = ctx.run_ui(
                        make_input(vec![
                            egui::Event::PointerMoved(btn_pos),
                            egui::Event::PointerButton {
                                pos: btn_pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ]),
                        |ui| {
                            let a = tb.show(ui, &info, &mut settings);
                            if !a.is_empty() {
                                emitted = a;
                            }
                        },
                    );
                    c.textures_delta.clear();
                }
                assert_eq!(emitted, vec![ToolbarAction::TogglePointerLock]);
            }

            // 3. Android host never shows pointer lock controls even in Gaming mode.
            for expanded in [false, true] {
                let ctx = egui::Context::default();
                let mut settings = Settings { language: lang, mode: Mode::Gaming, ..Default::default() };
                let mut tb = SessionToolbar { expanded, ..Default::default() };
                let android_info = SessionInfo {
                    host_name: "Pixel-9".into(),
                    host_os: "Android".into(),
                    pointer_locked: false,
                    ..Default::default()
                };
                let mut out = ctx.run_ui(make_input(Vec::new()), |ui| {
                    let _ = tb.show(ui, &android_info, &mut settings);
                });
                out.textures_delta.clear();
                assert!(!shapes_contain_text(&out.shapes, t.toolbar_lock_cursor_btn));
                assert!(!shapes_contain_text(&out.shapes, t.toolbar_unlock_cursor_btn));
            }
        }
    }

    #[test]
    fn host_mic_routing_card_renders_amber_green_and_installer_states_en_and_ru() {
        for lang in Language::ALL {
            let t = tr(lang);
            let ctx = egui::Context::default();
            let mut settings = Settings { language: lang, ..Default::default() };

            // 1. Missing virtual cable (Amber) + Idle installer
            let mut actions = Vec::new();
            let mut out_amber = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                    ..Default::default()
                },
                |ui| {
                    render_host_mic_routing_card(
                        ui,
                        &mut settings,
                        &[],
                        &VirtualMicInstallUiState::Idle,
                        &mut actions,
                    );
                },
            );
            out_amber.textures_delta.clear();
            assert!(shapes_contain_text(&out_amber.shapes, t.settings_host_mic_routing_heading));
            assert!(shapes_contain_text(&out_amber.shapes, t.host_mic_missing_warn));
            if cfg!(windows) {
                assert!(shapes_contain_text(&out_amber.shapes, t.vbcable_install_btn));
            }

            // 2. Virtual cable present (Green) + Installed hint
            let devs = vec![AudioOutputDeviceItem {
                id: "wasapi-vbcable".into(),
                name: "CABLE Input (VB-Audio Virtual Cable)".into(),
                is_virtual_cable: true,
            }];
            let installed = VirtualMicInstallUiState::Installed(Some(devs[0].name.clone()));
            let mut out_green = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                    ..Default::default()
                },
                |ui| {
                    render_host_mic_routing_card(ui, &mut settings, &devs, &installed, &mut actions);
                },
            );
            out_green.textures_delta.clear();
            assert!(shapes_contain_text(
                &out_green.shapes,
                &t.fmt_host_mic_active("CABLE Input (VB-Audio Virtual Cable)")
            ));
            if cfg!(windows) {
                assert!(shapes_contain_text(&out_green.shapes, t.vbcable_reinstall_btn));
                assert!(shapes_contain_text(&out_green.shapes, t.vbcable_post_install_hint));
            }
        }
    }

    #[test]
    fn bg_service_card_renders_statuses_and_buttons_en_and_ru() {
        for lang in Language::ALL {
            let t = tr(lang);
            let ctx = egui::Context::default();
            let mut settings = Settings { language: lang, ..Default::default() };

            for (st, expected_badge, expected_btn) in [
                (HostServiceUiStatus::NotInstalled, t.service_badge_not_installed, t.service_install_btn),
                (HostServiceUiStatus::Stopped, t.service_badge_stopped, t.service_start_btn),
                (HostServiceUiStatus::Running, t.service_badge_running, t.service_restart_btn),
            ] {
                let bg = BackgroundServiceUiState {
                    login_autostart: true,
                    service_status: st,
                    busy: None,
                    error: None,
                };
                let mut actions = Vec::new();
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                        ..Default::default()
                    },
                    |ui| render_bg_service_card(ui, &mut settings, &bg, &mut actions),
                );
                out.textures_delta.clear();
                assert!(shapes_contain_text(&out.shapes, t.settings_bg_service_heading));
                assert!(shapes_contain_text(&out.shapes, t.settings_close_to_tray_cb));
                if cfg!(windows) {
                    assert!(shapes_contain_text(&out.shapes, expected_badge));
                    assert!(shapes_contain_text(&out.shapes, expected_btn));
                    assert!(shapes_contain_text(&out.shapes, t.service_unattended_hint));
                }
            }
        }
    }
}

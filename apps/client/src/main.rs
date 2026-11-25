#![cfg_attr(not(test), windows_subsystem = "windows")]
//! VeloxDesk client and host application (`veloxdesk`).

mod app;
mod autostart;
mod embedded_host;
mod gamepad;
mod input;
mod latest;
mod session;
mod stats;
mod tailscale;
mod tray;
mod updater;
mod viewer;
mod virtual_mic;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, ValueEnum};
use tracing_subscriber::EnvFilter;
use veloxdesk_render::winit::event_loop::EventLoop;
use veloxdesk_ui::{Mode, Present, Settings, TunnelSpec, parse_tunnel_spec};

use crate::app::{App, Launch, TestPatternOpts, UserEvent, ViewerCliOpts};

pub(crate) fn device_id_label() -> String {
    viewer::device_id_label()
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum PresentArg {
    Mailbox,
    Immediate,
    Fifo,
}

impl PresentArg {
    fn to_ui(self) -> Present {
        match self {
            Self::Mailbox => Present::Mailbox,
            Self::Immediate => Present::Immediate,
            Self::Fifo => Present::Fifo,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "veloxdesk",
    version = env!("VELOXDESK_BUILD_DISPLAY"),
    about = "VeloxDesk low-latency remote desktop"
)]
struct Cli {
    /// Run as host (stream this desktop to connecting viewers).
    #[arg(long, conflicts_with_all = ["connect", "test_pattern"])]
    host: bool,

    /// Connect to a host by 9-digit Device ID or direct address (`ip[:port]`).
    #[arg(long, value_name = "ID_OR_ADDR", conflicts_with_all = ["host", "test_pattern"])]
    connect: Option<String>,

    /// Rendezvous server address (`host[:port]`, default port 21116) for Device ID connections.
    #[arg(long, value_name = "ADDR")]
    rendezvous: Option<String>,

    /// Password or one-time password for viewer authentication.
    #[arg(long, value_name = "PASSWORD")]
    password: Option<String>,

    /// Force zero-knowledge relay fallback when connecting by Device ID.
    #[arg(long)]
    relay_only: bool,

    /// Present a synthetic NV12 test pattern to benchmark the renderer.
    #[arg(long, conflicts_with_all = ["host", "connect"])]
    test_pattern: bool,

    /// Test-pattern width in pixels.
    #[arg(long, default_value_t = 1920)]
    width: u32,

    /// Test-pattern height in pixels.
    #[arg(long, default_value_t = 1080)]
    height: u32,

    /// Test-pattern target FPS (0 = uncapped).
    #[arg(long, default_value_t = 120)]
    fps: u32,

    /// Exit test-pattern mode after presenting N frames and print stats.
    #[arg(long)]
    frames: Option<u32>,

    /// Override presentation mode (`mailbox`, `immediate`, `fifo`).
    #[arg(long, value_enum)]
    present: Option<PresentArg>,

    /// Start with the Performance HUD visible.
    #[arg(long)]
    hud: bool,

    /// Start in Gaming mode (relative mouse, separate cursor).
    #[arg(long)]
    gaming: bool,

    /// Force software video decoding on the viewer.
    #[arg(long)]
    sw_decode: bool,

    /// Stream local microphone audio to the host (track 1).
    #[arg(long)]
    mic: bool,

    /// Forward a local TCP port through the remote host (`local_port:remote_host:remote_port`, repeatable).
    #[arg(long = "tunnel", value_name = "SPEC")]
    tunnels: Vec<String>,

    /// Start silently in the system tray without showing the main window.
    #[arg(long)]
    minimized: bool,

    /// Data directory containing `settings.json` and `identity.key` for the background host service.
    #[arg(long, value_name = "DIR")]
    data_dir: Option<PathBuf>,

    /// Query the OS host service status, active desktop kind, and local daemon IPC status.
    #[arg(
        long,
        conflicts_with_all = ["host", "connect", "test_pattern", "service_install", "service_uninstall", "service_start", "service_stop", "service_run", "service_child"]
    )]
    service_status: bool,

    /// Install VeloxDesk as an OS system service (Windows SCM / Linux systemd).
    #[arg(
        long,
        conflicts_with_all = ["host", "connect", "test_pattern", "service_status", "service_uninstall", "service_start", "service_stop", "service_run", "service_child"]
    )]
    service_install: bool,

    /// Uninstall the VeloxDesk OS system service.
    #[arg(
        long,
        conflicts_with_all = ["host", "connect", "test_pattern", "service_status", "service_install", "service_start", "service_stop", "service_run", "service_child"]
    )]
    service_uninstall: bool,

    /// Start the installed VeloxDesk OS system service.
    #[arg(
        long,
        conflicts_with_all = ["host", "connect", "test_pattern", "service_status", "service_install", "service_uninstall", "service_stop", "service_run", "service_child"]
    )]
    service_start: bool,

    /// Stop the running VeloxDesk OS system service.
    #[arg(
        long,
        conflicts_with_all = ["host", "connect", "test_pattern", "service_status", "service_install", "service_uninstall", "service_start", "service_run", "service_child"]
    )]
    service_stop: bool,

    /// Service entry point invoked by the OS service manager (implies `--host`).
    #[arg(
        long,
        conflicts_with_all = ["connect", "test_pattern", "service_status", "service_install", "service_uninstall", "service_start", "service_stop", "service_child"]
    )]
    service_run: bool,

    /// Interactive-session worker spawned by the Windows Session-0 service supervisor.
    #[arg(
        long,
        hide = true,
        conflicts_with_all = ["connect", "test_pattern", "service_status", "service_install", "service_uninstall", "service_start", "service_stop", "service_run"]
    )]
    service_child: bool,

    /// Portable mode: store config, settings, and identity next to the executable (also provided by `HostArgs` when `net` is enabled).
    #[cfg(not(feature = "net"))]
    #[arg(long)]
    portable: bool,

    /// Optional configuration file path (provided by `HostArgs` when `net` is enabled).
    #[cfg(not(feature = "net"))]
    #[arg(long = "config", value_name = "FILE")]
    config: Option<PathBuf>,

    /// Host options (used with `--host`, includes `--config` and `--portable`).
    #[cfg(feature = "net")]
    #[command(flatten)]
    host_args: veloxdesk_service::HostArgs,
}

impl Cli {
    fn is_portable(&self) -> bool {
        #[cfg(feature = "net")]
        {
            self.host_args.portable
        }
        #[cfg(not(feature = "net"))]
        {
            self.portable
        }
    }
}

fn should_attach_parent_console<I, S>(args_after_exe: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    for arg in args_after_exe {
        let s = arg.as_ref();
        if s != "--minimized" && s != "--portable" && s != "--service-child" && s != "--service-run" {
            return true;
        }
    }
    false
}

fn maybe_attach_parent_console() {
    #[cfg(windows)]
    if should_attach_parent_console(std::env::args_os().skip(1)) {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Console::{
            ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
        };
        // SAFETY: only attach parent console when stdout is not already redirected (e.g. piped test/script),
        // preserving `Command::output()` pipes while letting interactive PowerShell/cmd see `--version`/`--help`.
        unsafe {
            let out = GetStdHandle(STD_OUTPUT_HANDLE);
            if out.is_null() || out == INVALID_HANDLE_VALUE {
                let _ = AttachConsole(ATTACH_PARENT_PROCESS);
            }
        }
    }
}

pub(crate) fn portable_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn parse_cli_tunnels(raw: &[String]) -> anyhow::Result<Vec<TunnelSpec>> {
    raw.iter()
        .map(|s| parse_tunnel_spec(s).map_err(|e| anyhow::anyhow!("invalid --tunnel `{s}`: {e}")))
        .collect()
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,wgpu=warn,naga=warn"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_target(false).try_init();
}

#[cfg(feature = "net")]
fn run_service_status() -> anyhow::Result<()> {
    let status = veloxdesk_service::service_status().map_err(anyhow::Error::from)?;
    let desktop = veloxdesk_service::detect_desktop();
    println!("service: {status}");
    println!("desktop: {desktop}");
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, veloxdesk_service::DEFAULT_IPC_PORT));
    match rt.block_on(veloxdesk_service::IpcClient::request(addr, &veloxdesk_service::IpcRequest::Status)) {
        Ok(veloxdesk_service::IpcResponse::Status { device_id, active_otp, active_sessions, desktop }) => {
            println!("ipc: connected ({addr})");
            println!("  device_id: {}", veloxdesk_ui::format_device_id(&device_id));
            if let Some(otp) = active_otp {
                println!("  active_otp: {otp}");
            }
            println!("  active_sessions: {active_sessions}");
            println!("  host_desktop: {desktop}");
        }
        Ok(veloxdesk_service::IpcResponse::Error { message }) => {
            println!("ipc: error ({message})");
        }
        Ok(other) => {
            println!("ipc: {other:?}");
        }
        Err(_) => {
            println!("ipc: not running");
        }
    }
    Ok(())
}

#[cfg(feature = "net")]
fn resolve_default_service_data_dir(portable: bool, explicit: Option<&std::path::Path>) -> PathBuf {
    if let Some(d) = explicit {
        return d.to_path_buf();
    }
    if portable {
        return portable_dir();
    }
    Settings::default_path()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
        .unwrap_or_else(portable_dir)
}

#[cfg(feature = "net")]
fn run_service_install(
    args: &veloxdesk_service::HostArgs,
    rendezvous: Option<&str>,
    data_dir: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    let exe = std::env::current_exe().map_err(anyhow::Error::from)?;
    let resolved_dir = resolve_default_service_data_dir(args.portable, data_dir);
    let mut extra = vec![
        "--data-dir".to_string(),
        resolved_dir.display().to_string(),
    ];
    if args.portable {
        extra.push("--portable".into());
    }
    if let Some(cfg) = &args.config {
        extra.push("--config".into());
        extra.push(cfg.display().to_string());
    }
    if let Some(bind) = args.bind {
        extra.push("--bind".into());
        extra.push(bind.to_string());
    }
    if let Some(rdv) = rendezvous {
        extra.push("--rendezvous".into());
        extra.push(rdv.to_string());
    }
    let msg = veloxdesk_service::install_service(&exe, &extra).map_err(anyhow::Error::from)?;
    if !msg.is_empty() {
        println!("{msg}");
    }
    Ok(())
}

#[cfg(feature = "net")]
fn run_service_uninstall() -> anyhow::Result<()> {
    let msg = veloxdesk_service::uninstall_service().map_err(anyhow::Error::from)?;
    if !msg.is_empty() {
        println!("{msg}");
    }
    Ok(())
}

#[cfg(feature = "net")]
fn run_service_start() -> anyhow::Result<()> {
    let msg = veloxdesk_service::start_service().map_err(anyhow::Error::from)?;
    if !msg.is_empty() {
        println!("{msg}");
    }
    Ok(())
}

#[cfg(feature = "net")]
fn run_service_stop() -> anyhow::Result<()> {
    let msg = veloxdesk_service::stop_service().map_err(anyhow::Error::from)?;
    if !msg.is_empty() {
        println!("{msg}");
    }
    Ok(())
}

#[cfg(not(feature = "net"))]
fn run_service_unavailable(flag: &str) -> anyhow::Result<()> {
    anyhow::bail!("{flag} requires the `net` feature (rebuild with `--features net`)")
}

#[cfg(feature = "net")]
fn load_service_data_dir_host(
    data_dir: &std::path::Path,
    portable: bool,
    rendezvous_cli: Option<&str>,
    bind_cli: Option<std::net::SocketAddr>,
) -> anyhow::Result<(veloxdesk_service::HostConfig, veloxdesk_crypto::DeviceIdentity)> {
    let portable_settings = data_dir.join("veloxdesk-settings.json");
    let std_settings = data_dir.join("settings.json");
    let settings_file = if portable || (!std_settings.exists() && portable_settings.exists()) {
        portable_settings
    } else {
        std_settings
    };
    let settings = Settings::load(&settings_file).unwrap_or_default();
    let id_path = data_dir.join("identity.key");
    let id = viewer::load_identity(Some(&id_path))?;
    let rdv_override = match rendezvous_cli.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Some(veloxdesk_ui::parse_rendezvous_addr(s).map_err(anyhow::Error::msg)?),
        None => None,
    };
    let mut cfg = embedded_host::build_service_host_config(&settings, rdv_override, portable);
    cfg.identity_path = Some(id_path);
    if let Some(b) = bind_cli {
        cfg.bind = b;
    }
    Ok((cfg, id))
}

#[cfg(feature = "net")]
fn run_service_child(
    args: &veloxdesk_service::HostArgs,
    rendezvous: Option<&str>,
    data_dir: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    let dir = resolve_default_service_data_dir(args.portable, data_dir);
    let (cfg, id) = load_service_data_dir_host(&dir, args.portable, rendezvous, args.bind)?;
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(veloxdesk_service::run_host(cfg, id))?;
    Ok(())
}

#[cfg(feature = "net")]
fn run_host_cli(
    mut args: veloxdesk_service::HostArgs,
    rendezvous: Option<String>,
    password: Option<String>,
    service_run: bool,
    data_dir: Option<PathBuf>,
) -> anyhow::Result<()> {
    if service_run && cfg!(windows) && veloxdesk_service::current_process_session_id() == Some(0) {
        let exe = std::env::current_exe().map_err(anyhow::Error::from)?;
        let resolved_dir = resolve_default_service_data_dir(args.portable, data_dir.as_deref());
        let mut child_args = vec![
            "--service-child".to_string(),
            "--data-dir".to_string(),
            resolved_dir.display().to_string(),
        ];
        if args.portable {
            child_args.push("--portable".into());
        }
        if let Some(bind) = args.bind {
            child_args.push("--bind".into());
            child_args.push(bind.to_string());
        }
        if let Some(rdv) = &rendezvous {
            child_args.push("--rendezvous".into());
            child_args.push(rdv.clone());
        }
        veloxdesk_service::daemon::run_service_or_console(move |stop_rx| {
            veloxdesk_service::supervise_session0_worker(&exe, &child_args, stop_rx)
        })
        .map_err(anyhow::Error::from)?;
        return Ok(());
    }

    let (cfg, id) = if service_run && let Some(dir) = data_dir.as_deref() {
        load_service_data_dir_host(dir, args.portable, rendezvous.as_deref(), args.bind)?
    } else {
        if let Some(rdv) = rendezvous {
            args.rendezvous = Some(veloxdesk_ui::parse_rendezvous_addr(&rdv).map_err(anyhow::Error::msg)?);
        }
        if password.is_some() {
            args.password = password;
        }
        let c = args.resolve()?;
        let ident = viewer::load_identity(c.identity_path.as_deref())?;
        (c, ident)
    };
    println!(
        "VeloxDesk host {} listening on {} (device ID: {})",
        env!("VELOXDESK_BUILD_DISPLAY"),
        cfg.bind,
        veloxdesk_ui::format_device_id(&id.device_id()),
    );
    if cfg.portable {
        println!("  mode: portable");
    }
    if let Some(rdv) = cfg.rendezvous {
        println!("  rendezvous: {rdv}");
    }
    if service_run {
        veloxdesk_service::daemon::run_service_or_console(move |stop_rx| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(veloxdesk_core_traits::CoreError::Io)?;
            rt.block_on(async move {
                let running = veloxdesk_service::RunningHost::start(
                    cfg,
                    id,
                    veloxdesk_service::HostBackends::system(),
                    None,
                )
                .await?;
                veloxdesk_service::daemon::wait_for_shutdown(stop_rx).await;
                running.stop();
                running.join().await?;
                Ok(())
            })
        })
        .map_err(anyhow::Error::from)?;
        return Ok(());
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(veloxdesk_service::run_host(cfg, id))?;
    Ok(())
}

#[cfg(not(feature = "net"))]
fn run_host_cli() -> anyhow::Result<()> {
    anyhow::bail!("--host requires the `net` feature (rebuild with `--features net`)")
}

fn exit_from_result(label: &str, res: anyhow::Result<()>) -> ExitCode {
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{label}: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    maybe_attach_parent_console();
    let cli = Cli::parse();
    init_logging();

    if cli.service_status {
        #[cfg(feature = "net")]
        return exit_from_result("service-status error", run_service_status());
        #[cfg(not(feature = "net"))]
        return exit_from_result("service-status error", run_service_unavailable("--service-status"));
    }
    if cli.service_install {
        #[cfg(feature = "net")]
        return exit_from_result(
            "service-install error",
            run_service_install(&cli.host_args, cli.rendezvous.as_deref(), cli.data_dir.as_deref()),
        );
        #[cfg(not(feature = "net"))]
        return exit_from_result("service-install error", run_service_unavailable("--service-install"));
    }
    if cli.service_uninstall {
        #[cfg(feature = "net")]
        return exit_from_result("service-uninstall error", run_service_uninstall());
        #[cfg(not(feature = "net"))]
        return exit_from_result("service-uninstall error", run_service_unavailable("--service-uninstall"));
    }
    if cli.service_start {
        #[cfg(feature = "net")]
        return exit_from_result("service-start error", run_service_start());
        #[cfg(not(feature = "net"))]
        return exit_from_result("service-start error", run_service_unavailable("--service-start"));
    }
    if cli.service_stop {
        #[cfg(feature = "net")]
        return exit_from_result("service-stop error", run_service_stop());
        #[cfg(not(feature = "net"))]
        return exit_from_result("service-stop error", run_service_unavailable("--service-stop"));
    }
    if cli.service_child {
        #[cfg(feature = "net")]
        return exit_from_result(
            "service-child error",
            run_service_child(&cli.host_args, cli.rendezvous.as_deref(), cli.data_dir.as_deref()),
        );
        #[cfg(not(feature = "net"))]
        return exit_from_result("service-child error", run_service_unavailable("--service-child"));
    }

    if cli.host || cli.service_run {
        #[cfg(feature = "net")]
        let res = run_host_cli(cli.host_args, cli.rendezvous, cli.password, cli.service_run, cli.data_dir);
        #[cfg(not(feature = "net"))]
        let res = run_host_cli();
        return exit_from_result("host error", res);
    }

    let parsed_tunnels = match parse_cli_tunnels(&cli.tunnels) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e:#}");
            return ExitCode::FAILURE;
        }
    };

    let (mut settings, settings_path) = if cli.is_portable() {
        let dir = portable_dir();
        viewer::set_identity_override(dir.join("identity.key"));
        let path = dir.join("veloxdesk-settings.json");
        let loaded = Settings::load(&path).unwrap_or_default();
        (loaded, Some(path))
    } else {
        (Settings::load_or_default(), None)
    };
    if cli.gaming {
        settings.set_mode(Mode::Gaming);
    }
    let active = settings.active_mut();
    if cli.hud {
        active.show_hud = true;
    }
    if cli.sw_decode {
        active.prefer_hw_decode = false;
    }
    if cli.mic {
        active.mic_enabled = true;
    }
    #[cfg(feature = "net")]
    {
        if cli.host_args.no_audio {
            active.audio_enabled = false;
        }
        if cli.host_args.hdr {
            active.hdr_10bit = true;
        }
        if cli.host_args.yuv444 {
            active.yuv444 = true;
        }
    }

    let portable_mode = cli.is_portable();
    let launch = if cli.test_pattern {
        Launch::TestPattern(TestPatternOpts {
            width: cli.width,
            height: cli.height,
            fps: cli.fps,
            frames: cli.frames,
        })
    } else if let Some(addr) = cli.connect {
        Launch::Connect(addr)
    } else {
        Launch::Gui
    };

    let instance_guard = if matches!(launch, Launch::Gui) {
        let p_dir = if portable_mode { Some(portable_dir()) } else { None };
        match autostart::acquire_single_instance(p_dir.as_deref(), !cli.minimized) {
            autostart::InstanceCheck::Primary(g) => Some(g),
            autostart::InstanceCheck::AlreadyRunning => return ExitCode::SUCCESS,
        }
    } else {
        None
    };

    let event_loop = match EventLoop::<UserEvent>::with_user_event().build() {
        Ok(el) => el,
        Err(e) => {
            eprintln!("cannot create window event loop: {e}");
            return ExitCode::FAILURE;
        }
    };
    let viewer_opts = ViewerCliOpts {
        rendezvous: cli.rendezvous,
        password: cli.password,
        relay_only: cli.relay_only,
        tunnels: parsed_tunnels,
        settings_path,
        start_minimized: cli.minimized,
        portable: portable_mode,
    };
    let proxy = event_loop.create_proxy();
    let mut app = App::new(launch, proxy, settings, cli.present.map(PresentArg::to_ui), viewer_opts);
    if let Some(guard) = instance_guard {
        app.set_instance_guard(guard);
    }
    if let Err(e) = event_loop.run_app(&mut app) {
        eprintln!("event loop error: {e}");
        return ExitCode::FAILURE;
    }
    if app.exit_code == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(app.exit_code as u8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_modes() {
        let gui = Cli::try_parse_from(["veloxdesk"]).unwrap();
        assert!(!gui.host && gui.connect.is_none() && !gui.test_pattern);

        let conn = Cli::try_parse_from(["veloxdesk", "--connect", "127.0.0.1:21118", "--hud", "--gaming"]).unwrap();
        assert_eq!(conn.connect.as_deref(), Some("127.0.0.1:21118"));
        assert!(conn.hud && conn.gaming);

        let tp = Cli::try_parse_from([
            "veloxdesk",
            "--test-pattern",
            "--width",
            "1280",
            "--height",
            "720",
            "--fps",
            "0",
            "--frames",
            "60",
            "--present",
            "immediate",
        ])
        .unwrap();
        assert!(tp.test_pattern);
        assert_eq!((tp.width, tp.height, tp.fps, tp.frames), (1280, 720, 0, Some(60)));
        assert!(matches!(tp.present, Some(PresentArg::Immediate)));

        let p2p = Cli::try_parse_from([
            "veloxdesk",
            "--connect",
            "123 456 789",
            "--rendezvous",
            "127.0.0.1:21116",
            "--password",
            "s3cr3t",
            "--relay-only",
        ])
        .unwrap();
        assert_eq!(p2p.connect.as_deref(), Some("123 456 789"));
        assert_eq!(p2p.rendezvous.as_deref(), Some("127.0.0.1:21116"));
        assert_eq!(p2p.password.as_deref(), Some("s3cr3t"));
        assert!(p2p.relay_only);

        assert!(Cli::try_parse_from(["veloxdesk", "--host", "--connect", "127.0.0.1"]).is_err());
    }

    #[cfg(feature = "net")]
    #[test]
    fn cli_parses_host_flags() {
        let mut host = Cli::try_parse_from([
            "veloxdesk",
            "--host",
            "--bind",
            "127.0.0.1:21118",
            "--rendezvous",
            "127.0.0.1:21116",
            "--password",
            "hunter2",
            "--otp",
            "auto",
            "--require-accept",
            "--max-fps",
            "120",
            "--bitrate",
            "30000",
            "--codec",
            "h264",
            "--no-hw",
        ])
        .unwrap();
        assert!(host.host);
        host.host_args.rendezvous = host.rendezvous.as_deref().map(|s| veloxdesk_ui::parse_rendezvous_addr(s).unwrap());
        host.host_args.password = host.password.clone();
        let cfg = host.host_args.resolve().unwrap();
        assert_eq!(cfg.bind, "127.0.0.1:21118".parse().unwrap());
        assert_eq!(cfg.rendezvous, Some("127.0.0.1:21116".parse().unwrap()));
        assert!(cfg.auth.permanent_password_hash.is_some());
        assert!(cfg.auth.auto_otp);
        assert!(cfg.auth.require_accept);
        assert_eq!(cfg.max_fps, 120);
        assert_eq!(cfg.bitrate_kbps, 30000);
        assert!(!cfg.prefer_hw);
    }

    #[test]
    fn cli_m4_flags_and_no_clap_collisions() {
        use clap::CommandFactory;
        Cli::command().debug_assert();

        let conn = Cli::try_parse_from([
            "veloxdesk",
            "--connect",
            "127.0.0.1:21118",
            "--portable",
            "--tunnel",
            "8080:127.0.0.1:80",
            "--tunnel",
            "5432:db.internal:5432",
        ])
        .unwrap();
        assert!(conn.is_portable());
        let specs = parse_cli_tunnels(&conn.tunnels).unwrap();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].local_port, 8080);
        assert_eq!(specs[0].remote_host, "127.0.0.1");
        assert_eq!(specs[0].remote_port, 80);
        assert_eq!(specs[1].local_port, 5432);
        assert_eq!(specs[1].remote_host, "db.internal");
        assert_eq!(specs[1].remote_port, 5432);
        assert!(parse_cli_tunnels(&["not-a-tunnel".into()]).is_err());

        let svc_st = Cli::try_parse_from(["veloxdesk", "--service-status"]).unwrap();
        assert!(svc_st.service_status);
        let svc_in = Cli::try_parse_from(["veloxdesk", "--service-install", "--portable"]).unwrap();
        assert!(svc_in.service_install && svc_in.is_portable());
        let svc_un = Cli::try_parse_from(["veloxdesk", "--service-uninstall"]).unwrap();
        assert!(svc_un.service_uninstall);
        let svc_run = Cli::try_parse_from(["veloxdesk", "--host", "--service-run", "--config", "veloxdesk.toml"]).unwrap();
        assert!(svc_run.host && svc_run.service_run);

        assert!(Cli::try_parse_from(["veloxdesk", "--service-status", "--host"]).is_err());
        assert!(Cli::try_parse_from(["veloxdesk", "--service-install", "--service-uninstall"]).is_err());
    }

    #[test]
    fn cli_v070_background_service_flags_and_console_attachment_policy() {
        let min = Cli::try_parse_from(["veloxdesk", "--minimized", "--portable"]).unwrap();
        assert!(min.minimized && min.is_portable());

        let child = Cli::try_parse_from([
            "veloxdesk",
            "--service-child",
            "--data-dir",
            r"C:\Users\Foo Bar\AppData\Roaming\veloxdesk",
        ])
        .unwrap();
        assert!(child.service_child);
        assert_eq!(
            child.data_dir.as_deref(),
            Some(std::path::Path::new(r"C:\Users\Foo Bar\AppData\Roaming\veloxdesk"))
        );

        assert!(!should_attach_parent_console(Vec::<&str>::new()));
        assert!(!should_attach_parent_console(["--minimized"]));
        assert!(!should_attach_parent_console(["--minimized", "--portable"]));
        assert!(!should_attach_parent_console(["--service-child"]));
        assert!(!should_attach_parent_console(["--service-run"]));
        assert!(should_attach_parent_console(["--version"]));
        assert!(should_attach_parent_console(["--help"]));
        assert!(should_attach_parent_console(["--service-status"]));
        assert!(should_attach_parent_console(["--minimized", "--help"]));

        #[cfg(feature = "net")]
        {
            let tmp = std::env::temp_dir().join(format!("vdk-svc-datadir-{}", std::process::id()));
            std::fs::create_dir_all(&tmp).unwrap();
            let s = Settings {
                require_accept: true,
                password_mode: veloxdesk_ui::PasswordMode::Both,
                permanent_password_hash: Some(embedded_host::hash_password_phc("secret123").unwrap()),
                ..Default::default()
            };
            s.save(&tmp.join("settings.json")).unwrap();

            let (cfg, id1) = load_service_data_dir_host(&tmp, false, None, None).unwrap();
            let (_, id2) = load_service_data_dir_host(&tmp, false, None, None).unwrap();
            assert_eq!(id1.device_id(), id2.device_id());
            assert!(!cfg.auth.require_accept, "unattended service must force require_accept=false");
            assert!(cfg.allow_mic, "service host must enable allow_mic=true");
            assert!(cfg.auth.permanent_password_hash.is_some());
            let _ = std::fs::remove_dir_all(&tmp);
        }
    }
}

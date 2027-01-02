use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use tokio::sync::watch;
use tracing::{debug, info};
use tracing_subscriber::EnvFilter;

use slatelink_host::capture::{
    detect_compositor_gpu, run_video_pipeline_with_control, CaptureConfig, EncoderBackend,
    MonitorPosition,
};
use slatelink_host::protocol::PressurePreset;
use slatelink_host::audio::{run_audio_pipeline, AudioConfig};
use slatelink_host::mic::{run_mic, MicConfig};
use slatelink_host::hypr_ipc;
use slatelink_host::transport::{
    run_input_receiver_usb, run_input_receiver_wifi, InputFeatures, InputSetup,
};
use slatelink_host::uinput_pen::{
    parse_app_list, parse_key_combo, PenButtonAction, PenButtonConfig, PenKeyMode, PenMode,
    PenRouting, StylusCalibration, DEFAULT_TABLET_APPS,
};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Mode {
    Usb,
    Wifi,
}

#[derive(Parser, Debug)]
#[command(
    name = "slatelink-host",
    about = "Low-latency Hyprland mirror & S-Pen uinput host"
)]
struct Cli {
    #[arg(long, value_enum, default_value_t = Mode::Usb)]
    mode: Mode,

    #[arg(long, default_value = "192.168.1.50")]
    tablet_ip: String,

    #[arg(long, default_value_t = 7420)]
    video_port: u16,

    #[arg(long, default_value_t = 7421)]
    input_port: u16,

    /// Forward the PC's audio (whatever is playing) to the tablet.
    #[arg(long, default_value_t = false)]
    audio: bool,

    #[arg(long, default_value_t = 7422)]
    audio_port: u16,

    /// Offer the tablet's microphone to the PC as "SlateLink Tablet Mic".
    #[arg(long, default_value_t = false)]
    mic: bool,

    #[arg(long, default_value_t = 7428)]
    mic_port: u16,

    #[arg(long, default_value_t = 2560)]
    width: u32,

    #[arg(long, default_value_t = 1600)]
    height: u32,

    /// Locked stream frame rate. 90 is the highest this Intel iGPU sustains at 2560x1600.
    #[arg(long, default_value_t = 90)]
    fps: u32,

    /// Game mode: the display SlateLink manages (the virtual display) switches to a lower
    /// resolution (1280x800 for the tablet) so games render fewer pixels and the stream is
    /// cheaper; native again without it. A plugged-in monitor keeps its resolution (only the
    /// stream is scaled then).
    #[arg(long, default_value_t = false)]
    game_lowres: bool,

    #[arg(long, default_value_t = 32_000)]
    bitrate_kbps: u32,

    /// auto = NVENC when Hyprland runs on the NVIDIA GPU, Intel VA-API otherwise.
    #[arg(long, value_enum, default_value_t = EncoderBackend::Auto)]
    encoder: EncoderBackend,

    #[arg(long, default_value = "SLATELINK-1")]
    output: String,

    /// Skip creating/removing a headless Hyprland output (mirror an existing monitor).
    #[arg(long, default_value_t = false)]
    no_headless: bool,

    /// Placement of headless output relative to the main monitor.
    #[arg(long, value_enum, default_value_t = MonitorPosition::Auto)]
    position: MonitorPosition,

    /// Scale factor for the headless virtual monitor.
    #[arg(long, default_value_t = 1.0)]
    scale: f32,

    /// Make the headless monitor mirror an existing monitor (e.g. eDP-1).
    #[arg(long)]
    mirror_of: Option<String>,

    /// Hyprland monitor output to map S-Pen input onto (use "all" to span all outputs).
    #[arg(long)]
    tablet_output: Option<String>,

    /// Preserve source aspect ratio using hardware borders when scaling.
    #[arg(long, default_value_t = false)]
    aspect_borders: bool,

    /// Run S-Pen uinput receiver only without starting video capture.
    #[arg(long, default_value_t = false)]
    pen_only: bool,

    /// Bypass xdg-desktop-portal ScreenCast picker using a known PipeWire node ID.
    #[arg(long)]
    node_id: Option<u32>,

    /// Clear any cached ScreenCast restore tokens and prompt Hyprland monitor picker again.
    #[arg(long, default_value_t = false)]
    reset_portal_token: bool,

    #[arg(long, value_enum, default_value_t = PressurePreset::Linear)]
    pressure_preset: PressurePreset,

    #[arg(long, default_value_t = 1.0)]
    pressure_gamma: f32,

    #[arg(long, default_value_t = 1.0)]
    tilt_scale: f32,

    #[arg(long, default_value_t = false)]
    invert_tilt_x: bool,

    #[arg(long, default_value_t = false)]
    invert_tilt_y: bool,

    /// What the S-Pen side button does: stylus (right-click style), key, eraser, disabled.
    #[arg(long, value_enum, default_value_t = PenButtonAction::Stylus)]
    pen_button: PenButtonAction,

    /// Key/shortcut sent when the side button is pressed (with --pen-button key), e.g. "e", "ctrl+z".
    #[arg(long, default_value = "")]
    pen_button_key: String,

    /// tap = tap the key on press (and --pen-button-release-key on release); hold = key held with button.
    #[arg(long, value_enum, default_value_t = PenKeyMode::Tap)]
    pen_button_mode: PenKeyMode,

    /// Optional key tapped when the side button is released (tap mode), e.g. "p" to go back to the pen.
    #[arg(long, default_value = "")]
    pen_button_release_key: String,

    /// auto = drawing tablet in drawing apps, mouse-style (taps click) elsewhere;
    /// tablet = always pressure/tilt; mouse = always clicks, no pressure.
    #[arg(long, value_enum, default_value_t = PenMode::Auto)]
    pen_mode: PenMode,

    /// Comma-separated window-class fragments that get the drawing tablet in auto mode.
    #[arg(long, default_value = DEFAULT_TABLET_APPS)]
    tablet_apps: String,

    /// Do not forward finger touches from the tablet.
    #[arg(long, default_value_t = false)]
    no_touch: bool,

    /// Do not forward a keyboard (physical or on-screen) from the tablet.
    #[arg(long, default_value_t = false)]
    no_keyboard: bool,

    /// Do not forward a mouse connected to the tablet.
    #[arg(long, default_value_t = false)]
    no_mouse: bool,

    /// Do not forward game controllers connected to the tablet.
    #[arg(long, default_value_t = false)]
    no_gamepad: bool,

    /// How tablet input reaches the desktop. auto = uinput devices, except in a GNOME session
    /// without a seat (Remote Desktop login), which reads no devices: Mutter's remote-desktop API.
    #[arg(long, value_enum, default_value_t = InputBackend::Auto)]
    input_backend: InputBackend,

    /// Apply a display policy and exit (GNOME). `idle` = no tablet session: every real monitor
    /// on and a real one primary, the virtual display (vkms) off; with no real monitor, the
    /// virtual display alone. Used by the agent at login, after sessions and on monitor hot-plug.
    #[arg(long, value_name = "POLICY")]
    display_policy: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum InputBackend {
    Auto,
    Uinput,
    GnomeRemote,
}

/// The tablet's "lower resolution" game-mode option (see --game-lowres).
static GAME_LOWRES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn game_lowres() -> bool {
    GAME_LOWRES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Game-mode size: the largest even size within 1280x800 with the same aspect ratio.
fn game_size(w: u32, h: u32) -> (u32, u32) {
    software_size(w, h, 120, true)
}

/// Stream size for a captured screen: native, or (game mode) the largest even size within
/// 1280x800 with the same aspect ratio. Used when mirroring a monitor SlateLink can't resize.
fn software_size(w: u32, h: u32, fps: u32, lowres: bool) -> (u32, u32) {
    if fps <= 90 || !lowres {
        return (w.max(2) & !1, h.max(2) & !1);
    }
    let (bw, bh) = (1280.0, 800.0);
    let (w, h) = (w.max(2) as f64, h.max(2) as f64);
    let f = (bw / w).min(bh / h).min(1.0);
    (((w * f) as u32) & !1, ((h * f) as u32) & !1)
}

/// Point the capture at a Mutter stream.
fn apply_mutter_stream(cfg: &mut CaptureConfig, m: &slatelink_host::mutter::MutterSession) {
    cfg.node_id_override = Some(m.node_id);
    cfg.gpu_zero_copy = cfg.encoder == slatelink_host::capture::EncoderBackend::Nvenc
        && cfg.compositor_gpu == slatelink_host::capture::GpuVendor::Nvidia;
    // Frames can't come faster than the captured monitor refreshes (GNOME's own virtual monitors:
    // 60 Hz), nor usefully faster than the tablet's 120 Hz screen. The encoder needs the real rate
    // for its per-frame bit budget.
    let source_hz = m.refresh_hz.map(|r| r.round() as u32).unwrap_or(60);
    cfg.refresh_hz = cfg.refresh_hz.min(source_hz).clamp(30, 120);
    if m.is_virtual {
        // The tablet's own monitor (Extend, or Mirror with no monitor connected): the stream
        // asks for the tablet's size, which makes the monitor that size.
        cfg.create_headless = true;
        cfg.mirror_of = None;
    } else if game_lowres() {
        // Mirror in game mode: the virtual display was already switched to the game size (then
        // this is a no-op); a plugged-in monitor SlateLink doesn't resize is scaled in the stream.
        (cfg.width, cfg.height) = software_size(m.size.0, m.size.1, 120, true);
    } else {
        // Mirror: stream the monitor at its own size.
        cfg.width = m.size.0 & !1;
        cfg.height = m.size.1 & !1;
    }
}

/// Local GNOME session: keep the screen stream alive whatever happens. GNOME refuses screen
/// sharing while the screen is locked and ends running shares when it locks; input (uinput)
/// keeps working the whole time, so the lock screen can be operated from the tablet. As soon as
/// GNOME allows it again, a fresh stream starts by itself.
async fn gnome_video_loop(
    base: CaptureConfig,
    extend: bool,
    tablet_size: (u32, u32),
    mut shutdown: watch::Receiver<bool>,
    keyframe_rx: watch::Receiver<u64>,
    retransmit: Option<std::sync::Arc<slatelink_host::retransmit::RtpRetransmit>>,
) -> Result<()> {
    use slatelink_host::state;
    let mut waiting_logged = false;
    // Game mode with only the kernel's virtual display: a GNOME virtual monitor at the game size
    // and 120 Hz instead (the kernel display has just one 120 Hz mode). Falls back to the kernel
    // display if that doesn't work twice in a row.
    let mut own_monitor_failures = 0u32;
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let only_virtual_display = connected_monitors().iter().all(|c| slatelink_host::mutter::is_vkms_connector(c));
        // Not on the open NVIDIA driver (nouveau/NVK): creating and swapping GNOME's extra virtual
        // monitor (or even resizing `Virtual-1` down to game size) faults the GPU and kills the
        // shell's rendering context (black screen until GNOME restarts). There game mode keeps
        // the kernel display at its current size and scales the stream in software instead.
        let gpu_ok = base.compositor_gpu == slatelink_host::capture::GpuVendor::Nvidia;
        let nouveau = slatelink_host::capture::compositor_uses_nouveau();
        let own_monitor = game_lowres() && !extend && only_virtual_display && own_monitor_failures < 2 && gpu_ok;
        let session_size = if nouveau && !extend { (base.width, base.height) } else { tablet_size };
        match slatelink_host::mutter::MutterSession::start(extend.then_some(tablet_size), false, session_size, own_monitor).await {
            Ok(m) => {
                waiting_logged = false;
                let mut cfg = base.clone();
                apply_mutter_stream(&mut cfg, &m);
                let game_display = own_monitor.then(|| {
                    let m2 = m.clone();
                    tokio::spawn(async move {
                        if let Err(err) = m2.become_only_monitor().await {
                            tracing::warn!("Game display: {err:#}");
                        }
                    })
                });
                let plugged = connected_monitors();
                let began = std::time::Instant::now();
                state::set("streaming", "");
                let res = tokio::select! {
                    r = run_video_pipeline_with_control(
                        cfg,
                        shutdown.clone(),
                        Some(keyframe_rx.clone()),
                        retransmit.clone(),
                    ) => r,
                    _ = m.closed() => Err(anyhow::anyhow!("GNOME ended the screen session")),
                    // Mirror: a monitor plugged in -> show what it shows; unplugged -> the tablet
                    // gets its own screen again. (Extend keeps its own monitor either way.)
                    _ = monitors_changed(plugged), if !extend => {
                        Err(anyhow::anyhow!("A monitor was plugged in or out; following it"))
                    }
                };
                if let Some(task) = game_display {
                    task.abort(); // must not change the displays of the next session
                }
                m.stop().await;
                match res {
                    Ok(()) => return Ok(()), // shutdown
                    Err(err) => {
                        // An encoder that fails to start (GPU memory full) says nothing about
                        // the game monitor: don't let it switch game mode off.
                        if own_monitor
                            && began.elapsed() < std::time::Duration::from_secs(5)
                            && !slatelink_host::capture::is_encoder_start_failure(&err)
                        {
                            own_monitor_failures += 1;
                        }
                        tracing::warn!("{err:#}; restarting the screen stream");
                        state::set("restarting", &format!("Restarting the picture: {}", state::reason(&err)));
                        if began.elapsed() > std::time::Duration::from_secs(5) {
                            continue; // ran fine for a while: restart straight away
                        }
                    }
                }
            }
            Err(err) => {
                if own_monitor {
                    own_monitor_failures += 1;
                }
                if !waiting_logged {
                    tracing::warn!("Screen not available ({err:#}); retrying every 2 s (locked screen?). Input keeps working.");
                    waiting_logged = true;
                }
                state::set("waiting", &format!("Waiting for the PC's screen: {}", state::reason(&err)));
            }
        }
        tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
        }
    }
}

use slatelink_host::mutter::connected_monitors;

async fn monitors_changed(initial: Vec<String>) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if connected_monitors() != initial {
            // Let GNOME finish setting the new monitor up before re-recording.
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            return;
        }
    }
}

async fn wait_for_shutdown() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).expect("failed to bind SIGTERM");
        tokio::select! {
            _ = ctrl_c => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = ctrl_c.await;
    }
}

fn acquire_instance_lock() -> Result<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let path = dir.join("slatelink-host.lock");
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
    // Released automatically when the process exits, however it exits.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        anyhow::bail!(
            "another slatelink-host is already running (lock {}); stop it first \
             (tablet app, Control Panel, or the SlateLink agent)",
            path.display()
        );
    }
    Ok(file)
}

fn main() -> Result<()> {
    // Best-effort scheduling priority boost for the input/audio/video threads. Linux applies
    // it per thread, and new threads inherit it, so it must happen before the runtime starts
    // its workers. Without CAP_SYS_NICE / RLIMIT_NICE it fails and nothing changes.
    let boosted = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, -10) } == 0;
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(async_main(boosted))
}

/// The tablet's address from `--tablet-ip` (an IP, or a name resolved once now).
fn resolve_tablet_ip(s: &str) -> Result<std::net::IpAddr> {
    use std::net::ToSocketAddrs;
    let v4 = |ip: std::net::IpAddr| match ip {
        std::net::IpAddr::V4(v4) => Some(v4),
        std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped(),
    };
    // The input socket is IPv4 (0.0.0.0): only an IPv4 address can ever match the sender.
    if let Ok(ip) = s.parse::<std::net::IpAddr>() {
        return v4(ip)
            .map(std::net::IpAddr::V4)
            .with_context(|| format!("--tablet-ip {s:?}: the tablet must be reached over IPv4"));
    }
    (s, 0u16)
        .to_socket_addrs()
        .with_context(|| format!("--tablet-ip {s:?} is not an address and does not resolve"))?
        .find_map(|a| v4(a.ip()))
        .map(std::net::IpAddr::V4)
        .with_context(|| format!("--tablet-ip {s:?} has no IPv4 address"))
}

async fn async_main(boosted: bool) -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();
    if !boosted {
        debug!("Scheduling priority boost unavailable (no CAP_SYS_NICE / RLIMIT_NICE); running at default priority");
    }

    let mut cli = Cli::parse();
    if let Some(policy) = cli.display_policy.as_deref() {
        // One-shot, independent of any running session (no instance lock).
        anyhow::ensure!(policy == "idle", "unknown --display-policy {policy:?} (known: idle)");
        if slatelink_host::capture::detect_desktop() != slatelink_host::capture::Desktop::Gnome {
            info!("Display policy: only GNOME is managed; nothing to do");
            return Ok(());
        }
        slatelink_host::mutter::apply_idle_display_policy().await?;
        return Ok(());
    }
    // Wi-Fi: only the tablet may inject input, so its address must be known before anything
    // starts. A name that doesn't resolve is an error, never "accept input from anyone".
    let allowed_peer = match cli.mode {
        Mode::Wifi => Some(resolve_tablet_ip(&cli.tablet_ip)?),
        Mode::Usb => None,
    };
    // Video and audio go to exactly the address input is accepted from.
    if let Some(ip) = allowed_peer {
        cli.tablet_ip = ip.to_string();
    }
    // Wi-Fi video loss recovery: cache recent RTP packets on the host and answer the tablet's
    // NACKs immediately. USB's TCP tunnel handles loss itself, so this is Wi-Fi-only.
    let retransmit = if matches!(cli.mode, Mode::Wifi) && !cli.pen_only {
        cli.tablet_ip.parse::<std::net::IpAddr>().ok().and_then(|ip| {
            let dest = std::net::SocketAddr::new(ip, cli.video_port);
            match slatelink_host::retransmit::RtpRetransmit::new(dest) {
                Ok(rt) => Some(std::sync::Arc::new(rt)),
                Err(err) => {
                    tracing::warn!(?err, "Video retransmission disabled");
                    None
                }
            }
        })
    } else {
        None
    };
    // One SlateLink at a time: a second copy would fight over the input port, the virtual
    // monitor and the adb tunnels, and its cleanup would tear down the running session's.
    let _instance_lock = acquire_instance_lock()?;
    slatelink_host::state::clear(); // a crashed earlier run may have left one
    let calibration = StylusCalibration {
        pressure_preset: cli.pressure_preset,
        pressure_gamma: cli.pressure_gamma,
        tilt_scale: cli.tilt_scale,
        invert_tilt_x: cli.invert_tilt_x,
        invert_tilt_y: cli.invert_tilt_y,
    };
    let buttons = PenButtonConfig {
        action: cli.pen_button,
        mode: cli.pen_button_mode,
        press_combo: parse_key_combo(&cli.pen_button_key)?,
        release_combo: parse_key_combo(&cli.pen_button_release_key)?,
    };
    if buttons.action == PenButtonAction::Key {
        anyhow::ensure!(
            !(buttons.press_combo.is_empty() && buttons.release_combo.is_empty()),
            "--pen-button key needs --pen-button-key (and/or --pen-button-release-key)"
        );
        info!(
            key = %cli.pen_button_key,
            release_key = %cli.pen_button_release_key,
            mode = ?buttons.mode,
            "S-Pen side button mapped to keyboard shortcut"
        );
    }

    let desktop = slatelink_host::capture::detect_desktop();
    info!(?desktop, "Desktop");
    let compositor_gpu = detect_compositor_gpu();
    let (encoder, encoder_note) =
        slatelink_host::capture::choose_encoder(cli.encoder, compositor_gpu, slatelink_host::capture::gst_element_available_cached);
    if let Some(note) = &encoder_note {
        tracing::warn!("{note}");
    }
    GAME_LOWRES.store(cli.game_lowres, std::sync::atomic::Ordering::Relaxed);
    slatelink_host::mutter::set_game_mode(cli.game_lowres);
    if encoder == EncoderBackend::Software {
        // CPU encoding: game mode reaches 120 fps at its lower resolution; normal mode keeps the
        // full resolution and quality at 60 fps (a 2560x1600 frame takes ~11 ms on the CPU, too
        // long for 120 fps without cutting quality).
        cli.fps = cli.fps.min(if cli.game_lowres { 120 } else { 60 });
    }
    // Displays SlateLink sets up (the kernel virtual display) get the mode closest to this rate.
    slatelink_host::mutter::set_wanted_refresh(cli.fps);
    info!(?compositor_gpu, requested = ?cli.encoder, ?encoder, "Selected video encoder");

    // Determine which Hyprland monitor the virtual S-Pen digitizer should map to.
    let explicit_tablet_output = cli.tablet_output.clone().filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
    let resolved_tablet_output = match explicit_tablet_output {
        Some(o) => Some(o),
        None if cli.pen_only => Some("all".to_string()),
        None if !cli.no_headless => Some(cli.mirror_of.clone().unwrap_or_else(|| cli.output.clone())),
        None if desktop == slatelink_host::capture::Desktop::Hyprland => {
            slatelink_host::capture::primary_hyprland_monitor().await
        }
        None => None,
    };

    // GNOME without a seat (Remote Desktop login): the screen and input go through Mutter's
    // remote-desktop API. Extend = a virtual monitor of the tablet's size, its own screen.
    let gnome_remote = match cli.input_backend {
        InputBackend::Uinput => false,
        InputBackend::GnomeRemote => true,
        InputBackend::Auto => {
            desktop == slatelink_host::capture::Desktop::Gnome
                && slatelink_host::mutter::session_is_remote().await
        }
    };
    let extend = !cli.no_headless && !cli.pen_only && cli.mirror_of.as_deref().is_none_or(str::is_empty);
    // Any GNOME session: the screen comes straight from Mutter (no share dialog, which nobody
    // could click when the tablet is the only screen). Extend = a full extra monitor.
    let use_mutter = desktop == slatelink_host::capture::Desktop::Gnome
        && cli.node_id.is_none()
        && (gnome_remote || !cli.pen_only);
    // Remote (seatless) sessions: one Mutter session carries screen *and* input, made up front.
    // Local sessions: input is uinput (always available, also on the lock screen) and the screen
    // session is (re)made by the video loop whenever GNOME allows it.
    let local_mutter = use_mutter && !gnome_remote;
    // Game mode: the virtual display itself goes to 1280x800 (games render fewer pixels).
    let tablet_size = if cli.game_lowres { game_size(cli.width, cli.height) } else { (cli.width, cli.height) };
    if cli.game_lowres {
        info!(width = tablet_size.0, height = tablet_size.1, "Game mode: lower display resolution");
    }
    let mutter = if use_mutter && gnome_remote {
        info!(extend, remote_input = gnome_remote, "GNOME: screen via Mutter's screen-cast API");
        Some(
            slatelink_host::mutter::MutterSession::start(
                extend.then_some((cli.width, cli.height)),
                gnome_remote,
                (cli.width, cli.height),
                false,
            )
            .await?,
        )
    } else {
        None
    };

    let mut capture_cfg = CaptureConfig {
        width: cli.width,
        height: cli.height,
        refresh_hz: cli.fps,
        bitrate_kbps: cli.bitrate_kbps,
        video_port: cli.video_port,
        target_host: cli.tablet_ip.clone(),
        transport_usb: matches!(cli.mode, Mode::Usb),
        encoder,
        compositor_gpu,
        hyprland_output: cli.output,
        create_headless: !cli.no_headless,
        monitor_position: cli.position,
        monitor_scale: cli.scale,
        mirror_of: cli.mirror_of,
        tablet_output: resolved_tablet_output.clone(),
        aspect_borders: cli.aspect_borders,
        pen_only: cli.pen_only,
        node_id_override: cli.node_id,
        reset_portal_token: cli.reset_portal_token,
        desktop,
        gpu_zero_copy: false,
        game_mode: cli.game_lowres,
    };

    if cli.game_lowres {
        (capture_cfg.width, capture_cfg.height) = tablet_size;
    }
    if let Some(m) = &mutter {
        apply_mutter_stream(&mut capture_cfg, m);
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Live focused-app / monitor layout from Hyprland's event socket (pen auto mode + mapping).
    if desktop != slatelink_host::capture::Desktop::Hyprland && cli.pen_mode != PenMode::Tablet {
        // Per-app switching needs Hyprland's focused-window events. GNOME/KDE handle a tablet
        // natively (pressure in drawing apps, plain clicks elsewhere), so tablet mode is right.
        info!("Not on Hyprland: pen works as a standard drawing tablet everywhere");
        cli.pen_mode = PenMode::Tablet;
    }
    let hypr = if cli.pen_mode != PenMode::Tablet {
        Some(hypr_ipc::spawn_tracker().await)
    } else {
        None
    };
    let audio_relay = if cli.audio && matches!(cli.mode, Mode::Wifi) {
        cli.tablet_ip.parse::<std::net::IpAddr>().ok().and_then(|ip| {
            let dest = std::net::SocketAddr::new(ip, cli.audio_port);
            match slatelink_host::retransmit::AudioRelay::new(dest) {
                Ok(relay) => Some(std::sync::Arc::new(relay)),
                Err(err) => {
                    tracing::warn!(?err, "Audio retransmission relay unavailable; sending audio directly");
                    None
                }
            }
        })
    } else {
        None
    };
    let (keyframe_tx, keyframe_rx) = watch::channel(0u64);
    let setup = InputSetup {
        calibration,
        buttons,
        routing: PenRouting {
            mode: cli.pen_mode,
            tablet_apps: parse_app_list(&cli.tablet_apps),
            hypr,
            output: resolved_tablet_output.clone(),
        },
        features: InputFeatures {
            touch: !cli.no_touch,
            keyboard: !cli.no_keyboard,
            mouse: !cli.no_mouse,
            gamepad: !cli.no_gamepad,
        },
        tablet_output: resolved_tablet_output.clone(),
        remote: if gnome_remote { mutter.clone() } else { None },
        keyframe_tx: Some(keyframe_tx),
        retransmit: retransmit.clone(),
        audio_retransmit: audio_relay.clone(),
    };

    let pen_shutdown = shutdown_rx.clone();
    // A Hyprland config reload (e.g. every HyprMod save) drops the runtime pen/touch -> monitor
    // binding; bind them again each time.
    if let Some(output) = resolved_tablet_output.clone() {
        let mut reloads = hypr_ipc::config_reloads();
        tokio::spawn(async move {
            loop {
                match reloads.recv().await {
                    Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                        slatelink_host::capture::apply_tablet_output_mapping(&output).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    let pen_task = tokio::spawn(async move {
        match cli.mode {
            Mode::Usb => run_input_receiver_usb(cli.input_port, setup, pen_shutdown).await,
            Mode::Wifi => {
                // Only the tablet may inject input (anyone else on the network is ignored).
                run_input_receiver_wifi(cli.input_port, setup, allowed_peer, pen_shutdown).await
            }
        }
    });

    if cli.audio {
        let audio_cfg = AudioConfig {
            port: cli.audio_port,
            transport_usb: matches!(cli.mode, Mode::Usb),
            target_host: cli.tablet_ip.clone(),
            relay_port: audio_relay.as_ref().map(|r| r.local_port()),
            game_mode: cli.game_lowres,
        };
        // Detached: audio trouble never stops video/input; it ends with the process.
        tokio::spawn(run_audio_pipeline(audio_cfg, shutdown_rx.clone()));
    }

    let mut mic_task = None;
    if cli.mic {
        let mic_cfg = MicConfig {
            port: cli.mic_port,
            transport_usb: matches!(cli.mode, Mode::Usb),
            tablet_ip: cli.tablet_ip.parse().ok(),
        };
        let mic_shutdown = shutdown_rx.clone();
        mic_task = Some(tokio::spawn(async move {
            if let Err(err) = run_mic(mic_cfg, mic_shutdown).await {
                tracing::warn!(?err, "Tablet microphone unavailable");
            }
        }));
    }

    let video_shutdown = shutdown_rx;
    let video_stats = retransmit.clone();
    let video_task = tokio::spawn(async move {
        if local_mutter {
            gnome_video_loop(
                capture_cfg,
                extend,
                tablet_size,
                video_shutdown,
                keyframe_rx,
                retransmit.clone(),
            )
            .await
        } else {
            run_video_pipeline_with_control(
                capture_cfg,
                video_shutdown,
                Some(keyframe_rx),
                retransmit.clone(),
            )
            .await
        }
    });

    tokio::pin!(pen_task);
    tokio::pin!(video_task);

    // GNOME ended the screen session (screen locked...): end this run with an error so the tablet
    // starts a fresh one (retried until GNOME allows it again), instead of retrying a dead stream.
    let gnome_closed = {
        let m = mutter.clone();
        async move {
            match m {
                Some(m) => m.closed().await,
                None => std::future::pending::<()>().await,
            }
        }
    };
    tokio::pin!(gnome_closed);

    let result: Result<()> = tokio::select! {
        _ = &mut gnome_closed => {
            let _ = shutdown_tx.send(true);
            let _ = tokio::join!(pen_task, video_task);
            Err(anyhow::anyhow!("GNOME ended the screen session (locked screen?); the tablet will reconnect"))
        }
        _ = wait_for_shutdown() => {
            info!("Shutdown signal received; stopping SlateLink cleanly");
            let _ = shutdown_tx.send(true);
            let (p_res, v_res) = tokio::join!(pen_task, video_task);
            p_res.map_err(anyhow::Error::from).and_then(|r| r).and(v_res.map_err(anyhow::Error::from).and_then(|r| r))
        }
        res = &mut pen_task => {
            let _ = shutdown_tx.send(true);
            let _ = video_task.await;
            res.map_err(anyhow::Error::from).and_then(|r| r)
        }
        res = &mut video_task => {
            let _ = shutdown_tx.send(true);
            let _ = pen_task.await;
            res.map_err(anyhow::Error::from).and_then(|r| r)
        }
    };

    if let Some(task) = mic_task {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), task).await;
    }
    let video_drops = video_stats.as_ref().map_or(0, |r| r.nack_drops());
    let audio_drops = audio_relay.as_ref().map_or(0, |r| r.nack_drops());
    if video_drops + audio_drops > 0 {
        info!(video_drops, audio_drops, "Session retransmit requests dropped");
    }
    // Clean up on errors too: the GNOME session and the "running" state must not outlive us.
    if let Some(m) = &mutter {
        m.stop().await;
    }
    slatelink_host::state::clear();
    result
}

#[cfg(test)]
mod tests {
    use super::software_size;

    #[test]
    fn cpu_encoding_budget_depends_on_frame_rate() {
        assert_eq!(software_size(2560, 1600, 60, true), (2560, 1600)); // native outside game mode
        assert_eq!(software_size(2560, 1600, 90, true), (2560, 1600)); // the PC panel's default
        assert_eq!(software_size(2560, 1600, 120, false), (2560, 1600)); // game mode is native
        assert_eq!(software_size(2560, 1600, 120, true), (1280, 800)); // + lower-resolution option
        assert_eq!(software_size(1920, 1080, 120, true), (1280, 720));
        assert_eq!(software_size(1280, 800, 120, true), (1280, 800)); // never upscaled
    }
}

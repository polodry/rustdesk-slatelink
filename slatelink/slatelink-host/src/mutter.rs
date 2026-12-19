//! GNOME sessions without a seat (Remote Desktop / "remote login", headless): Mutter reads no
//! input devices there, so uinput devices are invisible. Instead, use Mutter's own remote-control
//! D-Bus API (what gnome-remote-desktop uses):
//! - org.gnome.Mutter.ScreenCast: `RecordVirtual` makes a real extra monitor for the tablet,
//!   rendered by the desktop's GPU and independent of the Remote Desktop view (Extend);
//!   `RecordMonitor` captures the existing monitor (Mirror). No portal dialog.
//! - org.gnome.Mutter.RemoteDesktop: keyboard, pointer (relative and absolute *on that stream*),
//!   scrolling, multi-touch. It has no pen device, so the pen drives the pointer (no pressure).
//!
//! Input is sent fire-and-forget (no reply awaited) from one task, in order.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use zbus::{OwnedObjectPath, OwnedVariant as OwnedValue, Variant as Value};
use zbus::{Connection, Proxy};

use crate::protocol::{
    KeyPacket, MousePacket, PenPacket, TouchPacket, KEY_STATE_DOWN, KEY_STATE_RELEASE_ALL,
    KEY_STATE_UP, MAX_TOUCH_SLOTS, MOUSE_BTN_BACK, MOUSE_BTN_FORWARD, MOUSE_BTN_LEFT,
    MOUSE_BTN_MIDDLE, MOUSE_BTN_RIGHT,
};

const RD_BUS: &str = "org.gnome.Mutter.RemoteDesktop";
const SC_BUS: &str = "org.gnome.Mutter.ScreenCast";

const BTN_LEFT: i32 = 0x110;
const BTN_RIGHT: i32 = 0x111;
const BTN_MIDDLE: i32 = 0x112;
const BTN_SIDE: i32 = 0x113;
const BTN_EXTRA: i32 = 0x114;

// NotifyPointerAxis flags (meta-remote-desktop-session.c).
const AXIS_FINISH: u32 = 1 << 0;
const AXIS_SOURCE_FINGER: u32 = 1 << 2;

/// True when the user's graphical session has no seat (Remote Desktop login, headless).
pub async fn session_is_remote() -> bool {
    let user = std::env::var("USER").unwrap_or_default();
    let out = |args: Vec<String>| async move {
        Command::new("loginctl")
            .args(args)
            .output()
            .await
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    };
    let id = out(vec!["show-user".into(), user, "-p".into(), "Display".into(), "--value".into()]).await;
    if id.is_empty() {
        return false;
    }
    let props = out(vec!["show-session".into(), id, "-p".into(), "Remote".into(), "-p".into(), "Seat".into()]).await;
    let remote = props.lines().any(|l| l == "Remote=yes");
    let seatless = props.lines().any(|l| l == "Seat=");
    remote || seatless
}

#[derive(Debug, Clone, Copy)]
enum Ev {
    Key(u32, bool),
    Button(i32, bool),
    Rel(f64, f64),
    /// Normalized 0..1 on the stream.
    Abs(f64, f64),
    Axis(f64, f64, u32),
    AxisDiscrete(u32, i32),
    TouchDown(u32, f64, f64),
    TouchMotion(u32, f64, f64),
    TouchUp(u32),
}

impl std::fmt::Debug for MutterSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MutterSession").field("node_id", &self.node_id).field("size", &self.size).finish()
    }
}

/// Mutter remote-desktop + screencast session. Lives as long as this process's D-Bus connection.
pub struct MutterSession {
    /// The remote-desktop session (or the screen-cast session when screen-only): Stop ends all.
    rd: Proxy<'static>,
    pub node_id: u32,
    /// Stream size in pixels (what absolute input is relative to).
    pub size: (u32, u32),
    /// The stream is a virtual monitor made for the tablet (vs. an existing monitor).
    pub is_virtual: bool,
    /// Refresh rate of the captured monitor, when known (GNOME's own virtual monitors: 60 Hz).
    pub refresh_hz: Option<f64>,
    tx: mpsc::UnboundedSender<Ev>,
    /// Becomes true when GNOME ends the session (e.g. the screen locked): the stream is gone.
    closed: tokio::sync::watch::Receiver<bool>,
    /// Virtual display temporarily enabled for Extend alongside a real monitor; hidden on stop.
    managed_vkms: Option<String>,
}

/// Watch a Mutter session's `Closed` signal.
async fn watch_closed(session: &Proxy<'static>) -> Result<tokio::sync::watch::Receiver<bool>> {
    let mut signal = session.receive_signal("Closed").await?;
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        tokio::select! {
            got = signal.next() => {
                if got.is_some() {
                    warn!("GNOME ended the screen-sharing session (screen locked, or GNOME stopped it)");
                }
                let _ = tx.send(true);
            }
            // Nobody watches any more (the session failed to start, or ended): stop listening
            // so the signal stream and its D-Bus connection are freed.
            _ = tx.closed() => {}
        }
    });
    Ok(rx)
}

/// Session D-Bus connection bounded by an 8 s method timeout so a wedged `gnome-shell` never
/// leaves `MutterSession::start` or display policy hanging indefinitely.
async fn session_bus() -> Result<Connection> {
    zbus::connection::Builder::session()
        .method_timeout(Duration::from_secs(8))
        .build()
        .await
        .context("D-Bus session bus")
}

/// A *platform* virtual monitor: GNOME treats it like a plugged-in screen (top bar, dash,
/// windows, can be primary; the only monitor when none is connected). Cursor drawn into the stream.
fn virtual_props() -> HashMap<&'static str, Value<'static>> {
    vardict(&[("cursor-mode", Value::from(1u32)), ("is-platform", Value::from(true))])
}

fn vardict(entries: &[(&'static str, Value<'static>)]) -> HashMap<&'static str, Value<'static>> {
    entries.iter().cloned().collect()
}

impl MutterSession {
    /// `virtual_size`: Some = a new monitor of that size (Extend / the tablet as the only screen);
    /// None = the primary monitor (Mirror). Always a remote-desktop session with its screen cast
    /// (the kind GNOME's own Remote Desktop uses, which keeps showing the lock screen).
    /// `remote_input`: input goes through it (sessions without a seat); otherwise it stays idle
    /// and input uses real uinput devices (pen pressure).
    /// `tablet_size`: size for a virtual monitor when Mirror finds no monitor to mirror (the
    /// tablet is the desktop's only screen).
    /// `own_monitor`: game mode with no real monitor plugged in: a GNOME virtual monitor of
    /// exactly `tablet_size` at the wanted refresh (any size/rate, unlike the kernel's virtual
    /// display), which [`Self::become_only_monitor`] then makes the desktop's only screen.
    pub async fn start(
        virtual_size: Option<(u32, u32)>,
        remote_input: bool,
        tablet_size: (u32, u32),
        own_monitor: bool,
    ) -> Result<Arc<Self>> {
        let virtual_size = if own_monitor { Some(tablet_size) } else { virtual_size };
        let conn = session_bus().await?;
        let rd_root = Proxy::new(&conn, RD_BUS, "/org/gnome/Mutter/RemoteDesktop", RD_BUS).await?;
        let rd_path: OwnedObjectPath = rd_root
            .call("CreateSession", &())
            .await
            .context("Mutter RemoteDesktop.CreateSession (is this a GNOME session?)")?;
        let rd: Proxy<'static> =
            Proxy::new(&conn, RD_BUS, rd_path.clone(), "org.gnome.Mutter.RemoteDesktop.Session").await?;
        match Self::finish_start(conn, rd.clone(), virtual_size, remote_input, tablet_size, own_monitor).await {
            Ok(session) => Ok(session),
            Err(err) => {
                // A half-started session (and the virtual monitor it may have made) only goes
                // away when stopped; the caller retries every 2 s, so they would pile up.
                let _ = rd.call_noreply("Stop", &()).await;
                Err(err)
            }
        }
    }

    async fn finish_start(
        conn: Connection,
        rd: Proxy<'static>,
        virtual_size: Option<(u32, u32)>,
        remote_input: bool,
        tablet_size: (u32, u32),
        own_monitor: bool,
    ) -> Result<Arc<Self>> {
        let session_id: String = rd.get_property("SessionId").await?;

        let sc_root = Proxy::new(&conn, SC_BUS, "/org/gnome/Mutter/ScreenCast", SC_BUS).await?;
        let sc_path: OwnedObjectPath = sc_root
            .call(
                "CreateSession",
                &(vardict(&[("remote-desktop-session-id", Value::from(session_id))]),),
            )
            .await
            .context("Mutter ScreenCast.CreateSession")?;
        let sc = Proxy::new(&conn, SC_BUS, sc_path, "org.gnome.Mutter.ScreenCast.Session").await?;
        // cursor-mode 1 = embedded: the tablet sees the pointer.
        let (target, managed_vkms) = if own_monitor {
            (Target::Virtual, None)
        } else if let Some(sz) = virtual_size {
            if remote_input {
                (Target::Virtual, None)
            } else {
                extend_target(&conn, sz).await
            }
        } else if remote_input {
            (Target::Primary, None) // Remote Desktop session: its own (virtual) monitor
        } else {
            (mirror_target(&conn, tablet_size).await?, None)
        };
        let recorded_connector = match &target {
            Target::Connector(c) => Some(c.clone()),
            _ => None,
        };
        let started = async {
            let (stream_path, virtual_size) = record(&sc, target, virtual_size, tablet_size).await?;
            let stream: Proxy<'static> =
                Proxy::new(&conn, SC_BUS, stream_path.clone(), "org.gnome.Mutter.ScreenCast.Stream").await?;
            let mut added = stream.receive_signal("PipeWireStreamAdded").await?;
            let closed = watch_closed(&rd).await?;
            rd.call::<_, _, ()>("Start", &()).await.context("Mutter RemoteDesktop.Start")?;
            let msg = tokio::time::timeout(Duration::from_secs(5), added.next())
                .await
                .context("Mutter did not start the screen stream")?
                .context("screen stream signal ended")?;
            let (node_id,): (u32,) = msg.body().deserialize()?;
            Ok::<_, anyhow::Error>((stream_path, virtual_size, stream, closed, node_id))
        }
        .await;
        let (stream_path, virtual_size, stream, closed, node_id) = match started {
            Ok(v) => v,
            Err(e) => {
                // The virtual display switched on for this session must not stay on (a dead,
                // black monitor) when the session never started.
                if let Some(vkms) = &managed_vkms {
                    let _ = hide_vkms_temporary(&conn, vkms).await;
                }
                return Err(e);
            }
        };

        let size = match virtual_size {
            Some(sz) => sz,
            None => stream_size(&stream).await,
        };
        // The real refresh of the monitor being captured (frames can't come faster than that).
        let refresh_hz = match &recorded_connector {
            Some(c) => current_refresh(&conn, c).await,
            // GNOME's virtual monitor runs at the frame rate the stream asks for (max-framerate
            // in the capture caps); become_only_monitor logs the rate GNOME actually chose.
            // (Extend's virtual monitor too: it isn't fixed at 60 Hz.)
            None if own_monitor || virtual_size.is_some() => Some(WANTED_REFRESH.load(std::sync::atomic::Ordering::Relaxed) as f64),
            None => None,
        };
        info!(node_id, ?size, ?refresh_hz, virtual_monitor = virtual_size.is_some(), remote_input, "GNOME screen stream ready");

        let (tx, rx) = mpsc::unbounded_channel();
        if remote_input {
            tokio::spawn(input_task(rd.clone(), stream_path, size, rx));
        }
        Ok(Arc::new(Self {
            rd,
            node_id,
            size,
            is_virtual: virtual_size.is_some(),
            refresh_hz,
            tx,
            closed,
            managed_vkms,
        }))
    }

    /// Game mode: once GNOME has created this session's virtual monitor (it appears when the
    /// capture connects), switch every other monitor off for now (temporary config, not saved),
    /// so the desktop, its panel and games use exactly the tablet's game resolution. When the
    /// session ends the virtual monitor disappears and GNOME restores the saved layout itself.
    pub async fn become_only_monitor(&self) -> Result<()> {
        let conn = self.rd.connection().clone();
        let dc = Proxy::new(&conn, "org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig", "org.gnome.Mutter.DisplayConfig").await?;
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        loop {
            let msg = dc.call_method("GetCurrentState", &()).await?;
            let (serial, monitors, logical, _props): (u32, Vec<Monitor>, Vec<LogicalMonitor>, HashMap<String, OwnedValue>) =
                msg.body().deserialize()?;
            let kernel = connected_monitors();
            // The virtual monitor is the one GNOME has that no kernel connector backs.
            if let Some((spec, modes, _)) = monitors.iter().find(|(spec, _, _)| !kernel.contains(&spec.0) && !spec.0.strip_prefix("HDMI-")
                .is_some_and(|port| kernel.contains(&format!("HDMI-A-{port}")))) {
                let Some(mode) = modes.iter().find(|m| mode_is_current(m)).or_else(|| modes.first()) else {
                    anyhow::bail!("virtual monitor {} has no mode", spec.0);
                };
                let others_active = logical.iter().any(|l| l.5.iter().any(|s| s.0 != spec.0));
                if others_active {
                    let scale = if mode.5.iter().any(|s| (*s - 1.0).abs() < 0.001) { 1.0 } else { mode.4 };
                    let props: HashMap<&str, Value> = HashMap::new();
                    let lm = vec![(0i32, 0i32, scale, 0u32, true, vec![(spec.0.clone(), mode.0.clone(), props.clone())])];
                    dc.call_method("ApplyMonitorsConfig", &(serial, 1u32, lm, props))
                        .await
                        .context("DisplayConfig.ApplyMonitorsConfig (game display)")?;
                }
                info!(monitor = %spec.0, mode = %mode.0, refresh = mode.3, "Game mode: the tablet's game-resolution monitor is the PC's only screen");
                return Ok(());
            }
            if std::time::Instant::now() > deadline {
                anyhow::bail!("GNOME did not create the virtual monitor");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Resolves when GNOME has ended the session.
    pub async fn closed(&self) {
        let mut rx = self.closed.clone();
        let _ = rx.wait_for(|c| *c).await;
    }

    pub fn input(&self) -> MutterInput {
        MutterInput::new(self.tx.clone(), self.size)
    }

    pub async fn stop(&self) {
        let _ = self.rd.call_noreply("Stop", &()).await;
        if let Some(vkms) = &self.managed_vkms {
            if let Ok(conn) = session_bus().await {
                let _ = hide_vkms_temporary(&conn, vkms).await;
            }
        }
    }
}

/// Start recording: a virtual monitor (`virtual_size`), or the primary monitor. With no monitor
/// to mirror (nothing connected: the tablet is the only screen) a virtual one is made instead.
/// Returns the stream and, for a virtual monitor, its size.
/// What to record.
enum Target {
    /// A new monitor for the tablet.
    Virtual,
    /// GNOME's primary monitor (falls back to a virtual one if there is none).
    Primary,
    /// A plugged-in monitor, by connector (e.g. HDMI-A-1).
    Connector(String),
}

/// Plugged-in screens according to the kernel (connector names like HDMI-A-1).
pub fn connected_monitors() -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir("/sys/class/drm")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains('-'))
        .filter(|e| std::fs::read_to_string(e.path().join("status")).is_ok_and(|s| s.trim() == "connected"))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.split_once('-').map(|(_, conn)| conn.to_string()) // "card1-HDMI-A-1" -> "HDMI-A-1"
        })
        .collect();
    out.sort();
    out
}

type MonitorSpec = (String, String, String, String);
type Mode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
type Monitor = (MonitorSpec, Vec<Mode>, HashMap<String, OwnedValue>);
type LogicalMonitor = (i32, i32, f64, u32, bool, Vec<MonitorSpec>, HashMap<String, OwnedValue>);

/// Physical monitors GNOME knows about (`Meta-*` virtual monitors excluded).
struct GnomeMonitors {
    /// Active monitors (part of a logical monitor), primary first.
    active: Vec<String>,
    /// All known connected monitors (active or disabled in GNOME), sorted.
    known: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum MirrorCheck {
    Virtual,
    Ready(String),
    SettlingDisabled(String),
    Pending,
}

fn classify_gnome_monitors(monitors: &[Monitor], logical: &[LogicalMonitor]) -> GnomeMonitors {
    let is_physical = |c: &str| !c.starts_with("Meta-");
    let mut active: Vec<String> = Vec::new();
    // Primary first, then the rest that are actually in use (part of a logical monitor).
    for primary_first in [true, false] {
        for (_, _, _, _, primary, specs, _) in logical {
            if *primary != primary_first {
                continue;
            }
            for spec in specs {
                if is_physical(&spec.0) && !active.contains(&spec.0) {
                    active.push(spec.0.clone());
                }
            }
        }
    }
    let mut known: Vec<String> = monitors
        .iter()
        .map(|(spec, _, _)| spec.0.as_str())
        .filter(|c| is_physical(c))
        .map(str::to_string)
        .collect();
    known.sort();
    known.dedup();
    GnomeMonitors { active, known }
}

async fn gnome_physical_monitors(conn: &Connection) -> Result<GnomeMonitors> {
    let dc = Proxy::new(conn, "org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig", "org.gnome.Mutter.DisplayConfig").await?;
    let msg = dc.call_method("GetCurrentState", &()).await?;
    let (_serial, monitors, logical, _props): (u32, Vec<Monitor>, Vec<LogicalMonitor>, HashMap<String, OwnedValue>) =
        msg.body().deserialize()?;
    Ok(classify_gnome_monitors(&monitors, &logical))
}

fn pick_mirror_connector(active: &[String], is_vkms: impl Fn(&str) -> bool) -> Option<String> {
    active.iter().find(|c| !is_vkms(c)).or_else(|| active.first()).cloned()
}

/// True when Mirror mode sees both a real monitor and an active `vkms` virtual monitor, so we can
/// temporarily hide the virtual monitor and avoid an invisible extra desktop edge.
fn should_hide_vkms_for_mirror(active: &[String], is_vkms: impl Fn(&str) -> bool) -> bool {
    active.iter().any(|c| !is_vkms(c)) && active.iter().any(|c| is_vkms(c))
}

/// In Extend mode, if GNOME has at least one active real monitor and knows a `vkms` virtual
/// monitor (active or temporarily hidden), reuse that `vkms` monitor instead of creating a
/// third `Meta-0` display.
fn pick_extend_connector(
    active: &[String],
    known: &[String],
    is_vkms: impl Fn(&str) -> bool,
) -> Option<String> {
    let has_real = active.iter().any(|c| !is_vkms(c));
    if !has_real {
        return None;
    }
    known.iter().find(|c| is_vkms(c)).cloned()
}

fn check_mirror_readiness(
    kernel: &[String],
    gnome: &GnomeMonitors,
    is_vkms: impl Fn(&str) -> bool,
) -> MirrorCheck {
    // NVIDIA exposes HDMI-N in Mutter and HDMI-A-N in sysfs. Keep the
    // Mutter spelling for RecordMonitor and only normalize for comparisons.
    let mut mapped = kernel.to_vec();
    for name in &mut mapped {
        if let Some(port) = name.strip_prefix("HDMI-A-") {
            let alias = format!("HDMI-{port}");
            if !gnome.known.contains(name) && gnome.known.contains(&alias) {
                *name = alias;
            }
        }
    }
    mapped.sort();
    let kernel = mapped.as_slice();
    if kernel.is_empty() && gnome.active.is_empty() {
        return MirrorCheck::Virtual;
    }
    let Some(pick) = pick_mirror_connector(&gnome.active, &is_vkms) else {
        return MirrorCheck::Pending;
    };
    if kernel.is_empty() {
        return MirrorCheck::Pending;
    }
    let mut active_sorted = gnome.active.clone();
    active_sorted.sort();
    if active_sorted == kernel {
        return MirrorCheck::Ready(pick);
    }
    if gnome.known == kernel {
        // An inactive `vkms` connector alongside an active real monitor is the clean Mirror state.
        let missing_are_only_vkms = !is_vkms(&pick)
            && kernel
                .iter()
                .filter(|c| !gnome.active.contains(c))
                .all(|c| is_vkms(c));
        return if missing_are_only_vkms {
            MirrorCheck::Ready(pick)
        } else {
            MirrorCheck::SettlingDisabled(pick)
        };
    }
    MirrorCheck::Pending
}

/// Only persist a single-monitor `Virtual-1` mode when no other physical monitor is connected;
/// otherwise GNOME saves every omitted connected monitor as `<disabled>` in `~/.config/monitors.xml`.
fn should_ensure_mode(logical_len: usize, known_physical_connectors: &[&str], connector: &str) -> bool {
    logical_len <= 1
        && known_physical_connectors.len() == 1
        && known_physical_connectors[0] == connector
}

/// Mirror in a local session: the plugged-in monitor, once GNOME has finished probing everything
/// the kernel reports as connected. When a real monitor and a `vkms` display are both active,
/// Mirror temporarily hides the `vkms` display instead of leaving an invisible extra screen.
async fn mirror_target(conn: &Connection, tablet_size: (u32, u32)) -> Result<Target> {
    const DISABLED_SETTLE: Duration = Duration::from_millis(2500);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut disabled_since: Option<std::time::Instant> = None;
    let mut hid_vkms = false;
    loop {
        let kernel = connected_monitors();
        let gnome = gnome_physical_monitors(conn).await.unwrap_or(GnomeMonitors {
            active: Vec::new(),
            known: Vec::new(),
        });
        if !hid_vkms && should_hide_vkms_for_mirror(&gnome.active, is_vkms_connector) {
            if let Some(vkms) = gnome.active.iter().find(|c| is_vkms_connector(c)).cloned() {
                hid_vkms = true;
                if hide_vkms_temporary(conn, &vkms).await.unwrap_or(false) {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
            }
        }
        // Headless fallback after unplugging a real monitor: wake `Virtual-1` if GNOME kept it off.
        if gnome.active.is_empty()
            && !kernel.is_empty()
            && gnome.known == kernel
            && kernel.iter().all(|c| is_vkms_connector(c))
            && may_modeset_vkms()
            && ensure_mode(conn, &kernel[0], tablet_size).await.unwrap_or(false)
        {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            continue;
        }
        match check_mirror_readiness(&kernel, &gnome, is_vkms_connector) {
            MirrorCheck::Virtual => {
                info!("No monitor plugged in: the tablet gets its own screen");
                return Ok(Target::Virtual);
            }
            MirrorCheck::Ready(monitor) => {
                disabled_since = None;
                // Settled: give GNOME a moment more to finish (colour profiles etc.).
                tokio::time::sleep(Duration::from_millis(800)).await;
                if connected_monitors() == kernel {
                    // The kernel's virtual display (vkms) starts at 1024x768: give it the tablet's
                    // size first (then wait for GNOME to settle again). On `nouveau`, skip resizing
                    // an active `Virtual-1` (game mode or not): live KMS modesets fault the GSP channel
                    // (`VK_ERROR_DEVICE_LOST`), whereas GStreamer scales cleanly in software.
                    if gnome.known.len() == 1
                        && is_vkms_connector(&monitor)
                        && may_modeset_vkms()
                        && ensure_mode(conn, &monitor, tablet_size).await.unwrap_or(false)
                    {
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                        continue;
                    }
                    info!(%monitor, "Mirroring the plugged-in monitor");
                    return Ok(Target::Connector(monitor));
                }
            }
            MirrorCheck::SettlingDisabled(monitor) => {
                let since = *disabled_since.get_or_insert_with(std::time::Instant::now);
                if since.elapsed() >= DISABLED_SETTLE && connected_monitors() == kernel {
                    info!(%monitor, known = ?gnome.known, active = ?gnome.active, "Mirroring the active monitor (disabled connected monitors ignored)");
                    return Ok(Target::Connector(monitor));
                }
            }
            MirrorCheck::Pending => {
                disabled_since = None;
            }
        }
        if std::time::Instant::now() > deadline {
            anyhow::bail!("monitors still changing (kernel {kernel:?}, GNOME {:?})", gnome.active);
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// Connector of the kernel's virtual display driver (`vkms`, see fedora-setup/slatelink-vkms.sh):
/// a monitor GNOME treats as plugged in (it survives the lock screen, kernel-timed refresh), but
/// nobody can see it except through the tablet.
pub fn is_vkms_connector(connector: &str) -> bool {
    let suffix = format!("-{connector}");
    std::fs::read_dir("/sys/class/drm").into_iter().flatten().flatten().any(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.ends_with(&suffix) {
            return false;
        }
        let card = name.split('-').next().unwrap_or_default().to_string();
        // The device is /sys/devices/faux/vkms (its driver may be called "faux_driver").
        let named_vkms = |link: &str| {
            std::fs::canonicalize(format!("/sys/class/drm/{card}/{link}"))
                .ok()
                .and_then(|p| p.file_name().map(|f| f.to_string_lossy() == "vkms"))
                .unwrap_or(false)
        };
        named_vkms("device") || named_vkms("device/driver")
    })
}

async fn extend_target(conn: &Connection, tablet_size: (u32, u32)) -> (Target, Option<String>) {
    let Ok(gnome) = gnome_physical_monitors(conn).await else {
        return (Target::Virtual, None);
    };
    let Some(vkms) = pick_extend_connector(&gnome.active, &gnome.known, is_vkms_connector) else {
        return (Target::Virtual, None);
    };
    if !may_modeset_vkms() {
        // nouveau: use it only as it already is (enabling/resizing it would modeset).
        if gnome.active.contains(&vkms) {
            info!(monitor = %vkms, "Extending onto the existing virtual display as it is (nouveau: no modeset)");
            return (Target::Connector(vkms), None);
        }
        return (Target::Virtual, None);
    }
    info!(monitor = %vkms, active = ?gnome.active, known = ?gnome.known, "Extending onto existing virtual display instead of creating a third monitor");
    if let Err(err) = enable_vkms_temporary(conn, &vkms, tablet_size).await {
        debug!(?err, monitor = %vkms, "Could not temporarily configure virtual display for Extend");
        if !gnome.active.contains(&vkms) {
            return (Target::Virtual, None);
        }
    }
    (Target::Connector(vkms.clone()), Some(vkms))
}

fn mode_is_current(m: &Mode) -> bool {
    m.6.get("is-current").and_then(|v| bool::try_from(v.clone()).ok()).unwrap_or(false)
}

/// Refresh rate SlateLink wants from a display it sets up (the stream's frame rate; 120 in game
/// mode). Set once at startup.
static GAME_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Game mode (quality traded for latency): see [`coalesce`].
pub fn set_game_mode(on: bool) {
    GAME_MODE.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// On `nouveau`, `Virtual-1` keeps its current resolution and the video stream is scaled in
/// software (`apply_mutter_stream`): a live `vkms` modeset faults the GPU there and GNOME goes
/// black. (Game mode or not: every path that resizes or enables it checks this.)
fn should_resize_vkms(_game_mode: bool, nouveau: bool) -> bool {
    !nouveau
}

fn may_modeset_vkms() -> bool {
    should_resize_vkms(GAME_MODE.load(std::sync::atomic::Ordering::Relaxed), crate::capture::compositor_uses_nouveau())
}

static WANTED_REFRESH: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(60);

pub fn set_wanted_refresh(hz: u32) {
    WANTED_REFRESH.store(hz.clamp(30, 240), std::sync::atomic::Ordering::Relaxed);
}

fn find_mode_for_size(modes: &[Mode], size: (u32, u32)) -> Option<&Mode> {
    let want = WANTED_REFRESH.load(std::sync::atomic::Ordering::Relaxed) as f64;
    modes
        .iter()
        .filter(|m| m.1 as u32 == size.0 && m.2 as u32 == size.1)
        .min_by(|a, b| (a.3 - want).abs().total_cmp(&(b.3 - want).abs()))
}

/// Current refresh rate of `connector` in GNOME's layout.
async fn current_refresh(conn: &Connection, connector: &str) -> Option<f64> {
    let dc = Proxy::new(conn, "org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig", "org.gnome.Mutter.DisplayConfig").await.ok()?;
    let msg = dc.call_method("GetCurrentState", &()).await.ok()?;
    let (_serial, monitors, _logical, _props): (u32, Vec<Monitor>, Vec<LogicalMonitor>, HashMap<String, OwnedValue>) =
        msg.body().deserialize().ok()?;
    let (_, modes, _) = monitors.iter().find(|(spec, _, _)| spec.0 == connector)?;
    modes.iter().find(|m| mode_is_current(m)).map(|m| m.3)
}

#[derive(Debug, Clone, PartialEq)]
struct LayoutEntry {
    x: i32,
    y: i32,
    scale: f64,
    transform: u32,
    primary: bool,
    monitors: Vec<(String, String)>,
}

fn build_mirror_layout_without_vkms(entries: &[LayoutEntry], vkms_connector: &str) -> Option<Vec<LayoutEntry>> {
    let mut kept: Vec<LayoutEntry> = entries
        .iter()
        .filter_map(|e| {
            let mons: Vec<(String, String)> = e
                .monitors
                .iter()
                .filter(|(c, _)| c != vkms_connector)
                .cloned()
                .collect();
            if mons.is_empty() {
                None
            } else {
                Some(LayoutEntry { monitors: mons, ..e.clone() })
            }
        })
        .collect();
    if kept.is_empty() || kept.iter().map(|e| e.monitors.len()).sum::<usize>() == entries.iter().map(|e| e.monitors.len()).sum::<usize>() {
        return None;
    }
    let min_x = kept.iter().map(|e| e.x).min().unwrap_or(0);
    let min_y = kept.iter().map(|e| e.y).min().unwrap_or(0);
    for e in &mut kept {
        e.x -= min_x;
        e.y -= min_y;
    }
    if !kept.iter().any(|e| e.primary) {
        kept[0].primary = true;
    }
    Some(kept)
}

fn to_dbus_logical(entries: Vec<LayoutEntry>) -> Vec<(i32, i32, f64, u32, bool, Vec<(String, String, HashMap<&'static str, Value<'static>>)>)> {
    entries
        .into_iter()
        .map(|e| {
            let mons = e
                .monitors
                .into_iter()
                .map(|(c, m)| (c, m, HashMap::new()))
                .collect();
            (e.x, e.y, e.scale, e.transform, e.primary, mons)
        })
        .collect()
}

fn current_layout_entries(monitors: &[Monitor], logical: &[LogicalMonitor]) -> Option<(Vec<LayoutEntry>, i32)> {
    let mut entries = Vec::with_capacity(logical.len());
    let mut right_edge = 0i32;
    for (x, y, scale, transform, primary, specs, _) in logical {
        let mut mons = Vec::with_capacity(specs.len());
        let mut max_w = 0i32;
        for spec in specs {
            let (_, modes, _) = monitors.iter().find(|(s, _, _)| s.0 == spec.0)?;
            let cur = modes.iter().find(|m| mode_is_current(m))?;
            let raw_w = if (*transform & 1) != 0 { cur.2 } else { cur.1 };
            max_w = max_w.max(((raw_w as f64) / *scale).round() as i32);
            mons.push((spec.0.clone(), cur.0.clone()));
        }
        right_edge = right_edge.max(*x + max_w);
        entries.push(LayoutEntry {
            x: *x,
            y: *y,
            scale: *scale,
            transform: *transform,
            primary: *primary,
            monitors: mons,
        });
    }
    Some((entries, right_edge))
}

/// Temporarily (`method = 1`, without modifying `monitors.xml`) disable `vkms_connector` when
/// at least one other active monitor remains.
async fn hide_vkms_temporary(conn: &Connection, vkms_connector: &str) -> Result<bool> {
    let dc = Proxy::new(conn, "org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig", "org.gnome.Mutter.DisplayConfig").await?;
    let msg = dc.call_method("GetCurrentState", &()).await?;
    let (serial, monitors, logical, _props): (u32, Vec<Monitor>, Vec<LogicalMonitor>, HashMap<String, OwnedValue>) =
        msg.body().deserialize()?;
    let Some((entries, _)) = current_layout_entries(&monitors, &logical) else {
        return Ok(false);
    };
    let Some(updated) = build_mirror_layout_without_vkms(&entries, vkms_connector) else {
        return Ok(false);
    };
    let props: HashMap<&str, Value> = HashMap::new();
    dc.call_method("ApplyMonitorsConfig", &(serial, 1u32, to_dbus_logical(updated), props))
        .await
        .context("DisplayConfig.ApplyMonitorsConfig (hide vkms)")?;
    info!(connector = vkms_connector, "Temporarily hid virtual display so Mirror keeps only the real monitor");
    Ok(true)
}

/// Temporarily (`method = 1`, without modifying `monitors.xml`) enable/size `connector` to `size`
/// alongside active real monitors, leaving every other monitor's mode and position untouched.
async fn enable_vkms_temporary(conn: &Connection, connector: &str, size: (u32, u32)) -> Result<()> {
    let dc = Proxy::new(conn, "org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig", "org.gnome.Mutter.DisplayConfig").await?;
    let msg = dc.call_method("GetCurrentState", &()).await?;
    let (serial, monitors, logical, _props): (u32, Vec<Monitor>, Vec<LogicalMonitor>, HashMap<String, OwnedValue>) =
        msg.body().deserialize()?;
    let Some((_, vkms_modes, _)) = monitors.iter().find(|(spec, _, _)| spec.0 == connector) else {
        anyhow::bail!("virtual monitor {connector} not in DisplayConfig");
    };
    let Some(want) = find_mode_for_size(vkms_modes, size) else {
        anyhow::bail!("virtual monitor {connector} lacks mode {size:?}");
    };
    let Some((mut entries, _)) = current_layout_entries(&monitors, &logical) else {
        return Ok(());
    };
    let already_active = entries.iter().any(|e| e.monitors.iter().any(|(c, _)| c == connector));
    if already_active && mode_is_current(want) {
        return Ok(());
    }
    let scale = if want.5.iter().any(|s| (*s - 1.0).abs() < 0.001) { 1.0 } else { want.4 };
    if already_active {
        for e in &mut entries {
            for (c, mode_id) in &mut e.monitors {
                if c == connector {
                    *mode_id = want.0.clone();
                    if !want.5.iter().any(|s| (*s - e.scale).abs() < 0.001) {
                        e.scale = scale;
                    }
                }
            }
        }
    } else {
        let non_vkms = build_mirror_layout_without_vkms(&entries, connector).unwrap_or(entries);
        // Recompute right edge from all existing non-vkms entries.
        let right_edge = non_vkms
            .iter()
            .filter_map(|e| {
                let (c, mode_id) = e.monitors.first()?;
                let (_, modes, _) = monitors.iter().find(|(s, _, _)| &s.0 == c)?;
                let m = modes.iter().find(|m| &m.0 == mode_id)?;
                let raw_w = if (e.transform & 1) != 0 { m.2 } else { m.1 };
                Some(e.x + ((raw_w as f64) / e.scale).round() as i32)
            })
            .max()
            .unwrap_or(0);
        entries = non_vkms;
        entries.push(LayoutEntry {
            x: right_edge,
            y: 0,
            scale,
            transform: 0,
            primary: false,
            monitors: vec![(connector.to_string(), want.0.clone())],
        });
    }
    let props: HashMap<&str, Value> = HashMap::new();
    dc.call_method("ApplyMonitorsConfig", &(serial, 1u32, to_dbus_logical(entries), props))
        .await
        .context("DisplayConfig.ApplyMonitorsConfig (enable vkms)")?;
    tokio::time::sleep(Duration::from_millis(600)).await;
    info!(connector, mode = %want.0, "Temporarily enabled virtual display for Extend mode");
    Ok(())
}

/// Set `connector` (when it's GNOME's only monitor) to `size` at about 60 Hz, persistently
/// (GNOME remembers it). Returns true if it changed anything.
async fn ensure_mode(conn: &Connection, connector: &str, size: (u32, u32)) -> Result<bool> {
    let dc = Proxy::new(conn, "org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig", "org.gnome.Mutter.DisplayConfig").await?;
    let msg = dc.call_method("GetCurrentState", &()).await?;
    let (serial, monitors, logical, _props): (u32, Vec<Monitor>, Vec<LogicalMonitor>, HashMap<String, OwnedValue>) =
        msg.body().deserialize()?;
    let known_physical: Vec<&str> = monitors
        .iter()
        .map(|(spec, _, _)| spec.0.as_str())
        .filter(|c| !c.starts_with("Meta-"))
        .collect();
    if !should_ensure_mode(logical.len(), &known_physical, connector) {
        info!(connector, known = ?known_physical, "Other monitors are connected or in use: leaving the virtual display's mode alone");
        return Ok(false);
    }
    let Some((_, modes, _)) = monitors.iter().find(|(spec, _, _)| spec.0 == connector) else {
        return Ok(false);
    };
    let Some(want) = find_mode_for_size(modes, size) else {
        warn!(connector, ?size, "The virtual display has no mode of the tablet's size");
        return Ok(false);
    };
    if !logical.is_empty() && mode_is_current(want) {
        return Ok(false);
    }
    let current_scale = logical.first().map(|l| l.2).unwrap_or(1.0);
    let scale = if want.5.iter().any(|s| (s - current_scale).abs() < 0.001) { current_scale } else { want.4 };
    let props: HashMap<&str, Value> = HashMap::new();
    let lm = vec![(0i32, 0i32, scale, 0u32, true, vec![(connector.to_string(), want.0.clone(), props.clone())])];
    dc.call_method("ApplyMonitorsConfig", &(serial, 2u32, lm, props)).await.context("DisplayConfig.ApplyMonitorsConfig")?;
    info!(connector, mode = %want.0, scale, "Virtual display set to the tablet's size");
    Ok(true)
}

async fn record(
    sc: &Proxy<'static>,
    target: Target,
    virtual_size: Option<(u32, u32)>,
    tablet_size: (u32, u32),
) -> Result<(OwnedObjectPath, Option<(u32, u32)>)> {
    let cursor = || vardict(&[("cursor-mode", Value::from(1u32))]);
    match target {
        Target::Virtual => {}
        Target::Connector(c) => {
            let path = sc.call("RecordMonitor", &(c.as_str(), cursor())).await.context("Mutter ScreenCast.RecordMonitor")?;
            return Ok((path, None));
        }
        Target::Primary => match sc.call::<_, _, OwnedObjectPath>("RecordMonitor", &("", cursor())).await {
            Ok(path) => return Ok((path, None)),
            Err(err) => info!(?err, "No monitor to mirror; giving the tablet its own screen instead"),
        },
    }
    let path = sc.call("RecordVirtual", &(virtual_props(),)).await.context("Mutter ScreenCast.RecordVirtual")?;
    Ok((path, Some(virtual_size.unwrap_or(tablet_size))))
}

async fn stream_size(stream: &Proxy<'static>) -> (u32, u32) {
    let params: HashMap<String, OwnedValue> = stream.get_property("Parameters").await.unwrap_or_default();
    params
        .get("size")
        .and_then(|v| <(i32, i32)>::try_from(v.clone()).ok())
        .map(|(w, h)| (w.max(2) as u32, h.max(2) as u32))
        .unwrap_or((1920, 1080))
}

/// Merge `ev` with directly following motion of the same kind still queued in `rx`. The first
/// event that can't be merged is left in `pending` (so nothing is lost or reordered).
/// Relative moves are summed (lossless) always; skipping intermediate absolute / touch points
/// (`drop_points`) changes the drawn path, so only game mode does it.
fn coalesce(mut ev: Ev, rx: &mut mpsc::UnboundedReceiver<Ev>, pending: &mut Option<Ev>, drop_points: bool) -> Ev {
    loop {
        let Ok(next) = rx.try_recv() else { return ev };
        ev = match (ev, next) {
            (Ev::Abs(..), Ev::Abs(x, y)) if drop_points => Ev::Abs(x, y),
            (Ev::Rel(ax, ay), Ev::Rel(bx, by)) => Ev::Rel(ax + bx, ay + by),
            (Ev::TouchMotion(s1, ..), Ev::TouchMotion(s2, x, y)) if drop_points && s1 == s2 => Ev::TouchMotion(s2, x, y),
            (ev, other) => {
                *pending = Some(other);
                return ev;
            }
        };
    }
}

async fn input_task(
    rd: Proxy<'static>,
    stream: OwnedObjectPath,
    size: (u32, u32),
    mut rx: mpsc::UnboundedReceiver<Ev>,
) {
    let stream = stream.as_str().to_string();
    let (w, h) = (size.0 as f64, size.1 as f64);
    let mut failures = 0u32;
    let mut pending: Option<Ev> = None;
    loop {
        let ev = match pending.take() {
            Some(ev) => ev,
            None => match rx.recv().await {
                Some(ev) => ev,
                None => break,
            },
        };
        // Coalesce motion already queued behind a slow D-Bus round: only the newest absolute
        // position / touch point matters, relative moves add up. Buttons, keys and touch
        // down/up are never merged or reordered.
        let ev = coalesce(ev, &mut rx, &mut pending, GAME_MODE.load(std::sync::atomic::Ordering::Relaxed));
        let res = match ev {
            Ev::Key(code, down) => rd.call_noreply("NotifyKeyboardKeycode", &(code, down)).await,
            Ev::Button(b, down) => rd.call_noreply("NotifyPointerButton", &(b, down)).await,
            Ev::Rel(dx, dy) => rd.call_noreply("NotifyPointerMotionRelative", &(dx, dy)).await,
            Ev::Abs(x, y) => {
                rd.call_noreply("NotifyPointerMotionAbsolute", &(stream.as_str(), x * w, y * h)).await
            }
            Ev::Axis(dx, dy, flags) => rd.call_noreply("NotifyPointerAxis", &(dx, dy, flags)).await,
            Ev::AxisDiscrete(axis, steps) => {
                rd.call_noreply("NotifyPointerAxisDiscrete", &(axis, steps)).await
            }
            Ev::TouchDown(slot, x, y) => {
                rd.call_noreply("NotifyTouchDown", &(stream.as_str(), slot, x * w, y * h)).await
            }
            Ev::TouchMotion(slot, x, y) => {
                rd.call_noreply("NotifyTouchMotion", &(stream.as_str(), slot, x * w, y * h)).await
            }
            Ev::TouchUp(slot) => rd.call_noreply("NotifyTouchUp", &(slot,)).await,
        };
        if let Err(err) = res {
            failures += 1;
            if failures <= 3 {
                warn!(?err, "GNOME remote input call failed");
            }
        }
    }
    debug!("GNOME remote input task ended");
}

/// One finger in touchpad mode.
#[derive(Clone, Copy)]
struct PadFinger {
    x: f64,
    y: f64,
}

/// Turns SlateLink input packets into Mutter remote-desktop calls.
pub struct MutterInput {
    tx: mpsc::UnboundedSender<Ev>,
    size: (u32, u32),
    // pen
    pen_button: Option<i32>,
    // touchscreen
    touching: [bool; MAX_TOUCH_SLOTS as usize],
    // touchpad emulation
    pad: [Option<PadFinger>; MAX_TOUCH_SLOTS as usize],
    pad_prev_count: usize,
    pad_started: Option<Instant>,
    pad_max_fingers: usize,
    pad_travel: f64,
    pad_scrolling: bool,
    // keyboard / mouse
    keys_held: crate::uinput_extra::HeldKeys,
    mouse_buttons: u8,
    wheel_acc: (i32, i32),
}

const MOUSE_MAP: [(u8, i32); 5] = [
    (MOUSE_BTN_LEFT, BTN_LEFT),
    (MOUSE_BTN_RIGHT, BTN_RIGHT),
    (MOUSE_BTN_MIDDLE, BTN_MIDDLE),
    (MOUSE_BTN_BACK, BTN_SIDE),
    (MOUSE_BTN_FORWARD, BTN_EXTRA),
];

fn norm(v: u16) -> f64 {
    v as f64 / 65535.0
}

impl MutterInput {
    fn new(tx: mpsc::UnboundedSender<Ev>, size: (u32, u32)) -> Self {
        Self {
            tx,
            size,
            pen_button: None,
            touching: [false; MAX_TOUCH_SLOTS as usize],
            pad: [None; MAX_TOUCH_SLOTS as usize],
            pad_prev_count: 0,
            pad_started: None,
            pad_max_fingers: 0,
            pad_travel: 0.0,
            pad_scrolling: false,
            keys_held: Default::default(),
            mouse_buttons: 0,
            wheel_acc: (0, 0),
        }
    }

    fn send(&self, ev: Ev) {
        let _ = self.tx.send(ev);
    }

    /// Pen = absolute pointer: hover moves it, the tip clicks (right click with the side button).
    pub fn pen(&mut self, p: &PenPacket) {
        let near = p.flags.in_range || p.flags.tip_contact;
        if near {
            self.send(Ev::Abs(norm(p.x), norm(p.y)));
        }
        match (p.flags.tip_contact, self.pen_button) {
            (true, None) => {
                let b = if p.flags.barrel_primary { BTN_RIGHT } else { BTN_LEFT };
                self.pen_button = Some(b);
                self.send(Ev::Button(b, true));
            }
            (false, Some(b)) => {
                self.pen_button = None;
                self.send(Ev::Button(b, false));
            }
            _ => {}
        }
    }

    pub fn touch(&mut self, t: &TouchPacket) {
        if t.touchpad {
            self.touchpad(t);
            return;
        }
        if t.cancel_all {
            self.lift_touches();
            return;
        }
        let slot = t.slot as usize;
        let (x, y) = (norm(t.x), norm(t.y));
        match (t.contact, self.touching[slot]) {
            (true, false) => {
                self.touching[slot] = true;
                self.send(Ev::TouchDown(slot as u32, x, y));
            }
            (true, true) => self.send(Ev::TouchMotion(slot as u32, x, y)),
            (false, true) => {
                self.touching[slot] = false;
                self.send(Ev::TouchUp(slot as u32));
            }
            (false, false) => {}
        }
    }

    fn lift_touches(&mut self) {
        for slot in 0..self.touching.len() {
            if std::mem::take(&mut self.touching[slot]) {
                self.send(Ev::TouchUp(slot as u32));
            }
        }
    }

    /// Minimal laptop-touchpad behaviour: 1 finger moves the pointer, 2 fingers scroll
    /// (natural, with kinetic finish), quick taps click (1 = left, 2 = right, 3 = middle).
    fn touchpad(&mut self, t: &TouchPacket) {
        if t.cancel_all {
            self.pad = [None; MAX_TOUCH_SLOTS as usize];
            self.pad_end(false);
            return;
        }
        let slot = t.slot as usize;
        let (x, y) = (norm(t.x), norm(t.y));
        let prev = self.pad[slot];
        self.pad[slot] = t.contact.then_some(PadFinger { x, y });
        let count = self.pad.iter().flatten().count();
        if self.pad_started.is_none() && count > 0 {
            self.pad_started = Some(Instant::now());
            self.pad_max_fingers = 0;
            self.pad_travel = 0.0;
        }
        self.pad_max_fingers = self.pad_max_fingers.max(count);
        if let (Some(p), true) = (prev, t.contact) {
            let (dx, dy) = (x - p.x, y - p.y);
            self.pad_travel += dx.abs() + dy.abs();
            let (w, h) = (self.size.0 as f64, self.size.1 as f64);
            // Same finger count as the last event: a real move, not fingers landing/lifting.
            if count == self.pad_prev_count {
                match count {
                    1 => self.send(Ev::Rel(dx * w * 1.2, dy * h * 1.2)),
                    2 => {
                        // Each of the two fingers reports; half the move each.
                        self.pad_scrolling = true;
                        self.send(Ev::Axis(-dx * w * 0.5, -dy * h * 0.5, AXIS_SOURCE_FINGER));
                    }
                    _ => {}
                }
            }
        }
        if t.frame_end || !t.contact {
            if count == 0 {
                self.pad_end(true);
            }
            self.pad_prev_count = count;
        }
    }

    fn pad_end(&mut self, allow_tap: bool) {
        if std::mem::take(&mut self.pad_scrolling) {
            self.send(Ev::Axis(0.0, 0.0, AXIS_FINISH | AXIS_SOURCE_FINGER));
        }
        if let Some(start) = self.pad_started.take() {
            if allow_tap && start.elapsed() < Duration::from_millis(220) && self.pad_travel < 0.02 {
                let button = match self.pad_max_fingers {
                    1 => Some(BTN_LEFT),
                    2 => Some(BTN_RIGHT),
                    3 => Some(BTN_MIDDLE),
                    _ => None,
                };
                if let Some(b) = button {
                    self.send(Ev::Button(b, true));
                    self.send(Ev::Button(b, false));
                }
            }
        }
        self.pad_prev_count = 0;
    }

    pub fn key(&mut self, k: &KeyPacket) {
        match k.state {
            KEY_STATE_RELEASE_ALL => self.release_keys(),
            KEY_STATE_DOWN | KEY_STATE_UP => {
                if k.code == 0 {
                    return;
                }
                let down = k.state == KEY_STATE_DOWN;
                // A repeated DOWN is the tablet's refresh of a held key; a stray UP is ignored.
                let changed = if down { self.keys_held.press(k.code) } else { self.keys_held.release(k.code) };
                if changed {
                    self.send(Ev::Key(k.code as u32, down));
                }
            }
            _ => {}
        }
    }

    fn release_keys(&mut self) {
        for code in self.keys_held.take_all() {
            self.send(Ev::Key(code as u32, false));
        }
    }

    pub fn key_held(&self, code: u16) -> bool {
        self.keys_held.contains(code)
    }

    pub fn any_key_held(&self) -> bool {
        !self.keys_held.is_empty()
    }

    pub fn mouse_buttons(&self) -> u8 {
        self.mouse_buttons
    }

    /// Release keys whose key-up was lost (see [`crate::uinput_extra::HeldKeys`]). Returns how many.
    pub fn expire_keys(&mut self) -> usize {
        let codes = self.keys_held.take_stale();
        for &code in &codes {
            self.send(Ev::Key(code as u32, false));
        }
        codes.len()
    }

    pub fn mouse(&mut self, m: &MousePacket) {
        if m.dx != 0 || m.dy != 0 {
            self.send(Ev::Rel(m.dx as f64, m.dy as f64));
        }
        let changed = self.mouse_buttons ^ m.buttons;
        for (bit, code) in MOUSE_MAP {
            if changed & bit != 0 {
                self.send(Ev::Button(code, m.buttons & bit != 0));
            }
        }
        self.mouse_buttons = m.buttons;
        // Hi-res wheel (120 = one notch, positive = up/right) -> discrete steps (positive = down/right).
        self.wheel_acc.0 += m.wheel_v as i32;
        self.wheel_acc.1 += m.wheel_h as i32;
        let v = self.wheel_acc.0 / 120;
        let hz = self.wheel_acc.1 / 120;
        if v != 0 {
            self.wheel_acc.0 -= v * 120;
            self.send(Ev::AxisDiscrete(0, -v));
        }
        if hz != 0 {
            self.wheel_acc.1 -= hz * 120;
            self.send(Ev::AxisDiscrete(1, hz));
        }
    }

    /// Link stalled: lift the pen click and fingers.
    pub fn on_watchdog(&mut self) {
        self.release_pen();
        self.release_touches();
    }

    /// Let go of a pen button held as a mouse button (its lift was lost).
    pub fn release_pen(&mut self) {
        if let Some(b) = self.pen_button.take() {
            self.send(Ev::Button(b, false));
        }
    }

    /// Lift fingers on the screen and on the touchpad.
    pub fn release_touches(&mut self) {
        self.lift_touches();
        if self.pad.iter().any(Option::is_some) {
            self.pad = [None; MAX_TOUCH_SLOTS as usize];
            self.pad_end(false);
        }
    }

    pub fn release_all(&mut self) {
        self.on_watchdog();
        self.release_keys();
        self.release_buttons();
    }

    pub fn release_buttons(&mut self) {
        let held = std::mem::take(&mut self.mouse_buttons);
        for (bit, code) in MOUSE_MAP {
            if held & bit != 0 {
                self.send(Ev::Button(code, false));
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Display policy when no tablet session runs (the agent calls `slatelink-host --display-policy
// idle` at login, when a session ends and on monitor hot-plug). A monitor a person can see is
// always the primary one: every real monitor on, the kernel virtual display (vkms) off. With no
// real monitor the virtual display is the only screen (lock screen and the tablet need one).
// Saved persistently, so GNOME restores exactly this at the next boot even before the agent runs.
// ---------------------------------------------------------------------------------------------

/// One monitor GNOME knows, as the idle policy sees it.
#[derive(Debug, Clone)]
struct PolicyMonitor {
    connector: String,
    vkms: bool,
    /// Preferred mode id, its logical width and scale (for turning it on).
    preferred: Option<(String, i32, f64)>,
    /// Logical width in the current layout (when active).
    current_width: Option<i32>,
}

/// The layout for "no tablet session", or None when the current one already is it.
fn idle_layout(mons: &[PolicyMonitor], current: &[LayoutEntry]) -> Option<Vec<LayoutEntry>> {
    let is_vkms = |c: &str| mons.iter().any(|m| m.connector == c && m.vkms);
    let active = |c: &str| current.iter().any(|e| e.monitors.iter().any(|(mc, _)| mc == c));
    let real: Vec<&PolicyMonitor> = mons.iter().filter(|m| !m.vkms).collect();

    if real.is_empty() {
        // Only the virtual display (or nothing): it must be on, alone, primary.
        let v = mons.iter().find(|m| m.vkms)?;
        if active(&v.connector) && current.len() == 1 && current[0].primary {
            return None;
        }
        let (mode, _, scale) = v.preferred.clone()?;
        let mode = current
            .iter()
            .flat_map(|e| e.monitors.iter())
            .find(|(c, _)| *c == v.connector)
            .map(|(_, m)| m.clone())
            .unwrap_or(mode);
        return Some(vec![LayoutEntry { x: 0, y: 0, scale, transform: 0, primary: true, monitors: vec![(v.connector.clone(), mode)] }]);
    }

    let mut changed = false;
    // Keep the current real monitors where they are; drop the virtual display.
    let mut kept: Vec<LayoutEntry> = Vec::new();
    for e in current {
        let mons_kept: Vec<(String, String)> = e.monitors.iter().filter(|(c, _)| !is_vkms(c)).cloned().collect();
        if mons_kept.len() != e.monitors.len() {
            changed = true;
        }
        if !mons_kept.is_empty() {
            kept.push(LayoutEntry { monitors: mons_kept, ..e.clone() });
        }
    }
    // Turn on real monitors that are connected but off, to the right of the others.
    let width_of = |c: &str| mons.iter().find(|m| m.connector == c).and_then(|m| m.current_width.or(m.preferred.as_ref().map(|p| p.1))).unwrap_or(0);
    let mut right = kept
        .iter()
        .map(|e| e.x + e.monitors.iter().map(|(c, _)| width_of(c)).max().unwrap_or(0))
        .max()
        .unwrap_or(0);
    for m in &real {
        if active(&m.connector) {
            continue;
        }
        let Some((mode, w, scale)) = m.preferred.clone() else { continue };
        kept.push(LayoutEntry { x: right, y: 0, scale, transform: 0, primary: false, monitors: vec![(m.connector.clone(), mode)] });
        right += w;
        changed = true;
    }
    if kept.is_empty() {
        return None;
    }
    if !kept.iter().any(|e| e.primary) {
        kept[0].primary = true;
        changed = true;
    }
    if !changed {
        return None;
    }
    let min_x = kept.iter().map(|e| e.x).min().unwrap_or(0);
    let min_y = kept.iter().map(|e| e.y).min().unwrap_or(0);
    for e in &mut kept {
        e.x -= min_x;
        e.y -= min_y;
    }
    Some(kept)
}

/// Apply the idle policy (see above). Returns true if GNOME's layout was changed.
pub async fn apply_idle_display_policy() -> Result<bool> {
    let conn = session_bus().await?;
    let dc = Proxy::new(&conn, "org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig", "org.gnome.Mutter.DisplayConfig").await?;
    let msg = dc.call_method("GetCurrentState", &()).await.context("DisplayConfig.GetCurrentState (is this GNOME?)")?;
    let (serial, monitors, logical, _props): (u32, Vec<Monitor>, Vec<LogicalMonitor>, HashMap<String, OwnedValue>) =
        msg.body().deserialize()?;
    let current = current_layout_entries(&monitors, &logical).map(|(e, _)| e).unwrap_or_default();
    let scale_of = |c: &str| logical.iter().find(|l| l.5.iter().any(|s| s.0 == c)).map(|l| l.2);
    let mons: Vec<PolicyMonitor> = monitors
        .iter()
        .filter(|(spec, _, _)| !spec.0.starts_with("Meta-")) // SlateLink's own session monitors
        .map(|(spec, modes, _)| {
            let preferred = modes
                .iter()
                .find(|m| m.6.get("is-preferred").and_then(|v| bool::try_from(v.clone()).ok()).unwrap_or(false))
                .or_else(|| modes.first())
                .map(|m| (m.0.clone(), ((m.1 as f64) / m.4.max(1.0)).round() as i32, m.4.max(1.0)));
            let current_width = modes.iter().find(|m| mode_is_current(m)).and_then(|m| {
                scale_of(&spec.0).map(|s| ((m.1 as f64) / s).round() as i32)
            });
            PolicyMonitor { connector: spec.0.clone(), vkms: is_vkms_connector(&spec.0), preferred, current_width }
        })
        .collect();
    let Some(layout) = idle_layout(&mons, &current) else {
        info!(monitors = ?mons.iter().map(|m| &m.connector).collect::<Vec<_>>(), "Display layout already right (no tablet session)");
        return Ok(false);
    };
    let summary: Vec<String> = layout
        .iter()
        .map(|e| format!("{}{}", e.monitors.iter().map(|(c, m)| format!("{c}={m}")).collect::<Vec<_>>().join("+"), if e.primary { " (primary)" } else { "" }))
        .collect();
    let props: HashMap<&str, Value> = HashMap::new();
    dc.call_method("ApplyMonitorsConfig", &(serial, 2u32, to_dbus_logical(layout), props))
        .await
        .context("DisplayConfig.ApplyMonitorsConfig (idle policy)")?;
    info!(layout = ?summary, "No tablet session: real monitors on, virtual display off, a real monitor primary (saved)");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_motion_is_coalesced_without_reordering_other_events() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        for ev in [Ev::Abs(0.2, 0.2), Ev::Abs(0.3, 0.3), Ev::Button(0x110, true), Ev::Rel(1.0, 2.0), Ev::Rel(3.0, 4.0)] {
            tx.send(ev).unwrap();
        }
        let mut pending = None;
        let first = rx.try_recv().unwrap();
        let ev = coalesce(first, &mut rx, &mut pending, true);
        assert!(matches!(ev, Ev::Abs(x, _) if (x - 0.3).abs() < 1e-9));
        assert!(matches!(pending, Some(Ev::Button(0x110, true)))); // kept, in order
        let ev = coalesce(rx.try_recv().unwrap(), &mut rx, &mut pending, true);
        assert!(matches!(ev, Ev::Rel(x, y) if x == 4.0 && y == 6.0));
    }

    #[test]
    fn display_mode_follows_the_wanted_refresh() {
        let m = |w: i32, h: i32, hz: f64| -> Mode {
            (format!("{w}x{h}@{hz}"), w, h, hz, 1.0, vec![1.0], HashMap::new())
        };
        let modes = vec![m(1280, 800, 59.9), m(1280, 800, 119.9), m(1920, 1200, 60.0)];
        set_wanted_refresh(120);
        assert_eq!(find_mode_for_size(&modes, (1280, 800)).unwrap().3, 119.9);
        set_wanted_refresh(60);
        assert_eq!(find_mode_for_size(&modes, (1280, 800)).unwrap().3, 59.9);
        assert!(find_mode_for_size(&modes, (2560, 1600)).is_none());
    }

    fn pm(c: &str, vkms: bool, w: i32, cur: Option<i32>) -> PolicyMonitor {
        PolicyMonitor { connector: c.into(), vkms, preferred: Some((format!("{c}-pref"), w, 1.0)), current_width: cur }
    }
    fn le(x: i32, primary: bool, c: &str) -> LayoutEntry {
        LayoutEntry { x, y: 0, scale: 1.0, transform: 0, primary, monitors: vec![(c.into(), format!("{c}-mode"))] }
    }

    #[test]
    fn idle_policy_makes_the_real_monitor_primary_and_drops_the_virtual_one() {
        // The reported boot: vkms primary, the real monitor a wallpaper-only secondary.
        let mons = [pm("Virtual-1", true, 2560, Some(2560)), pm("DP-1", false, 1920, Some(1920))];
        let cur = [le(0, true, "Virtual-1"), le(2560, false, "DP-1")];
        let l = idle_layout(&mons, &cur).expect("must change");
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].monitors[0].0, "DP-1");
        assert!(l[0].primary && l[0].x == 0);
        // Already right: no change (doesn't fight GNOME every time).
        assert!(idle_layout(&mons, &l).is_none());
    }

    #[test]
    fn idle_policy_turns_on_a_disabled_real_monitor() {
        // GNOME saved DP-1 as <disabled>, only the virtual display active.
        let mons = [pm("Virtual-1", true, 2560, Some(2560)), pm("DP-1", false, 1920, None)];
        let l = idle_layout(&mons, &[le(0, true, "Virtual-1")]).expect("must change");
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].monitors[0], ("DP-1".to_string(), "DP-1-pref".to_string()));
        assert!(l[0].primary);
    }

    #[test]
    fn idle_policy_keeps_two_real_monitors_and_their_primary() {
        let mons = [pm("DP-1", false, 1920, Some(1920)), pm("HDMI-A-1", false, 2560, None), pm("Virtual-1", true, 2560, Some(2560))];
        let cur = [le(0, false, "Virtual-1"), le(2560, true, "DP-1")];
        let l = idle_layout(&mons, &cur).expect("must change");
        let names: Vec<_> = l.iter().map(|e| e.monitors[0].0.as_str()).collect();
        assert_eq!(names, ["DP-1", "HDMI-A-1"]);
        assert!(l[0].primary && !l[1].primary);
        assert_eq!((l[0].x, l[1].x), (0, 1920));
    }

    #[test]
    fn idle_policy_without_a_real_monitor_keeps_the_virtual_display_on() {
        let mons = [pm("Virtual-1", true, 2560, None)];
        let l = idle_layout(&mons, &[]).expect("must turn it on");
        assert_eq!(l[0].monitors[0].0, "Virtual-1");
        assert!(l[0].primary);
        assert!(idle_layout(&mons, &l).is_none());
        assert!(idle_layout(&[], &[]).is_none()); // no monitors at all: nothing to do
    }


    #[test]
    fn mirror_readiness_handles_disabled_connected_monitors() {
        let hdmi = GnomeMonitors {
            active: vec!["HDMI-1".into()],
            known: vec!["HDMI-1".into(), "Virtual-1".into()],
        };
        assert_eq!(check_mirror_readiness(&["HDMI-A-1".into(), "Virtual-1".into()],
            &hdmi, |c| c == "Virtual-1"), MirrorCheck::Ready("HDMI-1".into()));
        let vkms = |c: &str| c == "Virtual-1";
        let empty = GnomeMonitors { active: vec![], known: vec![] };
        assert_eq!(check_mirror_readiness(&[], &empty, vkms), MirrorCheck::Virtual);

        let probing = GnomeMonitors {
            active: vec!["Virtual-1".into()],
            known: vec!["Virtual-1".into()],
        };
        assert_eq!(
            check_mirror_readiness(&["DP-1".into(), "Virtual-1".into()], &probing, vkms),
            MirrorCheck::Pending,
        );

        let dp1_disabled = GnomeMonitors {
            active: vec!["Virtual-1".into()],
            known: vec!["DP-1".into(), "Virtual-1".into()],
        };
        assert_eq!(
            check_mirror_readiness(&["DP-1".into(), "Virtual-1".into()], &dp1_disabled, vkms),
            MirrorCheck::SettlingDisabled("Virtual-1".into()),
        );

        let both_active_vkms_first = GnomeMonitors {
            active: vec!["Virtual-1".into(), "DP-1".into()],
            known: vec!["DP-1".into(), "Virtual-1".into()],
        };
        assert_eq!(
            check_mirror_readiness(&["DP-1".into(), "Virtual-1".into()], &both_active_vkms_first, vkms),
            MirrorCheck::Ready("DP-1".into()),
        );

        let vkms_hidden_in_mirror = GnomeMonitors {
            active: vec!["DP-1".into()],
            known: vec!["DP-1".into(), "Virtual-1".into()],
        };
        assert_eq!(
            check_mirror_readiness(&["DP-1".into(), "Virtual-1".into()], &vkms_hidden_in_mirror, vkms),
            MirrorCheck::Ready("DP-1".into()),
        );
    }

    #[test]
    fn extend_reuses_known_vkms_whenever_real_monitor_is_active() {
        let vkms = |c: &str| c == "Virtual-1";
        assert_eq!(
            pick_extend_connector(&["DP-1".into(), "Virtual-1".into()], &["DP-1".into(), "Virtual-1".into()], vkms),
            Some("Virtual-1".into()),
        );
        // Also when Mirror temporarily hid Virtual-1 (`active = [DP-1]`, `known = [DP-1, Virtual-1]`).
        assert_eq!(
            pick_extend_connector(&["DP-1".into()], &["DP-1".into(), "Virtual-1".into()], vkms),
            Some("Virtual-1".into()),
        );
        // No vkms connected or headless: fall back to RecordVirtual.
        assert_eq!(pick_extend_connector(&["DP-1".into()], &["DP-1".into()], vkms), None);
        assert_eq!(pick_extend_connector(&["Virtual-1".into()], &["Virtual-1".into()], vkms), None);
        assert_eq!(pick_extend_connector(&[], &[], vkms), None);
    }

    #[test]
    fn hide_vkms_layout_keeps_real_monitor_primary_at_origin() {
        assert!(should_hide_vkms_for_mirror(&["DP-1".into(), "Virtual-1".into()], |c| c == "Virtual-1"));
        assert!(!should_hide_vkms_for_mirror(&["Virtual-1".into()], |c| c == "Virtual-1"));

        let layout = vec![
            LayoutEntry {
                x: 0,
                y: 0,
                scale: 1.0,
                transform: 0,
                primary: true,
                monitors: vec![("Virtual-1".into(), "2560x1600@60".into())],
            },
            LayoutEntry {
                x: 2560,
                y: 0,
                scale: 1.0,
                transform: 0,
                primary: false,
                monitors: vec![("DP-1".into(), "1920x1080@60".into())],
            },
        ];
        let trimmed = build_mirror_layout_without_vkms(&layout, "Virtual-1").unwrap();
        assert_eq!(
            trimmed,
            vec![LayoutEntry {
                x: 0,
                y: 0,
                scale: 1.0,
                transform: 0,
                primary: true,
                monitors: vec![("DP-1".into(), "1920x1080@60".into())],
            }],
        );
        // Refuses to drop the only active monitor (headless safety).
        assert_eq!(build_mirror_layout_without_vkms(&trimmed, "DP-1"), None);
    }

    #[test]
    fn ensure_mode_refuses_to_persist_when_other_monitor_is_connected() {
        assert!(should_ensure_mode(0, &["Virtual-1"], "Virtual-1"));
        assert!(should_ensure_mode(1, &["Virtual-1"], "Virtual-1"));
        assert!(!should_ensure_mode(1, &["Virtual-1", "DP-1"], "Virtual-1"));
        assert!(!should_ensure_mode(2, &["Virtual-1", "DP-1"], "Virtual-1"));
    }

    #[test]
    fn vkms_is_never_resized_on_nouveau() {
        assert!(should_resize_vkms(false, false));
        assert!(!should_resize_vkms(false, true));
        assert!(should_resize_vkms(true, false));
        assert!(!should_resize_vkms(true, true));
    }
}

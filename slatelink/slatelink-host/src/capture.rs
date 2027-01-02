//! Hyprland PipeWire DMA-BUF capture, headless monitor placement/mirroring,
//! tablet output mapping, and hardware HEVC encoding pipeline.

use std::os::unix::io::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;

use anyhow::{Context, Result};
use ashpd::desktop::{
    screencast::{
        CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
    },
    PersistMode, Session,
};
use clap::ValueEnum;
use tokio::process::Command;
use tokio::sync::watch;
use tracing::{info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EncoderBackend {
    /// Pick the encoder that matches the GPU Hyprland renders on.
    Auto,
    /// Intel VA-API (vah265enc).
    Vaapi,
    /// NVIDIA NVENC (nvh265enc).
    Nvenc,
    /// CPU (x265enc): works without any GPU encoder, e.g. when Secure Boot keeps the NVIDIA
    /// driver from loading. Uses more CPU; the stream is capped at 1600x1000 @ 60.
    Software,
}

/// The GStreamer element each encoder needs (probed with a real two-frame encode).
pub fn encoder_element(e: EncoderBackend) -> Option<&'static str> {
    match e {
        EncoderBackend::Nvenc => Some("nvh265enc"),
        EncoderBackend::Vaapi => Some("vah265enc"),
        EncoderBackend::Software => Some("x265enc"),
        EncoderBackend::Auto => None,
    }
}

/// [`gst_element_available`], remembered for this login (`$XDG_RUNTIME_DIR`) as long as the
/// loaded kernel modules don't change (a driver loaded/unloaded = probe again). Saves the
/// ~0.1-0.6 s test encode on every SlateLink start.
pub fn gst_element_available_cached(element: &str) -> bool {
    use std::hash::{Hash, Hasher};
    let modules = std::fs::read_to_string("/proc/modules").unwrap_or_default();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    modules.lines().map(|l| l.split(' ').next().unwrap_or("")).collect::<Vec<_>>().hash(&mut h);
    let key = format!("{:016x} {element}", h.finish());
    let path = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("slatelink-encoder-probe");
    let cached = std::fs::read_to_string(&path).unwrap_or_default();
    for line in cached.lines() {
        if let Some(v) = line.strip_prefix(&key) {
            return v.trim() == "1";
        }
    }
    let ok = gst_element_available(element);
    let mut out: String = cached.lines().filter(|l| l.split(' ').nth(1) != Some(element)).map(|l| format!("{l}\n")).collect();
    out.push_str(&format!("{key} {}\n", u8::from(ok)));
    let _ = std::fs::write(&path, out);
    ok
}

/// Does this encoder actually work right now? Encodes two tiny test frames. Checking that the
/// element exists isn't enough: GStreamer caches its element list, so NVENC is still listed after
/// Secure Boot kept the NVIDIA driver from loading (seen on Fedora with nouveau).
pub fn gst_element_available(element: &str) -> bool {
    let mut cmd = std::process::Command::new("timeout");
    cmd.args(["8", "gst-launch-1.0", "-q", "videotestsrc", "num-buffers=2", "!", "video/x-raw,width=320,height=240", "!", "videoconvert", "!"]);
    if element == "vah265enc" {
        cmd.args(["vapostproc", "!"]);
    }
    cmd.args([element, "!", "fakesink"]);
    if std::env::var("LIBVA_DRIVER_NAME").as_deref() == Ok("nvidia") {
        cmd.env("LIBVA_DRIVER_NAME", "iHD"); // same as the real pipeline (see run_video_pipeline)
    }
    let ok = cmd
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    tracing::debug!(element, ok, "Encoder probe");
    ok
}

/// Pick a working encoder: the requested one if it's usable, otherwise the best available —
/// the GPU the desktop renders on first (no copies between GPUs), then any other hardware
/// encoder, then the CPU. `available` is asked lazily, in that order, until one works.
/// Returns the choice and, if it differs from the request, why.
pub fn choose_encoder(
    requested: EncoderBackend,
    gpu: GpuVendor,
    available: impl Fn(&str) -> bool,
) -> (EncoderBackend, Option<String>) {
    let usable = |e: EncoderBackend| encoder_element(e).is_some_and(&available);
    if requested != EncoderBackend::Auto && usable(requested) {
        return (requested, None);
    }
    let order: &[EncoderBackend] = match gpu {
        GpuVendor::Nvidia => &[EncoderBackend::Nvenc, EncoderBackend::Vaapi, EncoderBackend::Software],
        _ => &[EncoderBackend::Vaapi, EncoderBackend::Nvenc, EncoderBackend::Software],
    };
    let pick = order.iter().copied().find(|e| usable(*e));
    let note = |chosen: &str| {
        let wanted = if requested == EncoderBackend::Auto { "the GPU's encoder".to_string() } else { format!("{requested:?}") };
        format!("{wanted} isn't available (no working driver for it); using {chosen}")
    };
    match pick {
        Some(e) if requested == EncoderBackend::Auto && order.first() == Some(&e) => (e, None),
        Some(e) => (e, Some(note(&format!("{e:?}")))),
        // Nothing usable: keep the old behaviour; the pipeline error will say what's missing.
        None => (resolve_encoder(requested, gpu), Some("no video encoder found (install x265 for GStreamer)".into())),
    }
}

/// GPU that Hyprland (Aquamarine) composites on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVendor {
    Intel,
    Nvidia,
    Other,
}

/// The desktop SlateLink runs on. Hyprland gets the full integration (headless outputs it creates,
/// monitor rules, per-app pen mode); elsewhere (GNOME, KDE...) only standard interfaces are used:
/// the ScreenCast portal (a *virtual* monitor for Extend), libinput devices, PipeWire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Desktop {
    Hyprland,
    Gnome,
    Other,
}

pub fn detect_desktop() -> Desktop {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        return Desktop::Hyprland;
    }
    let current = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_ascii_lowercase();
    if current.split(':').any(|d| d == "gnome") {
        Desktop::Gnome
    } else {
        Desktop::Other
    }
}

pub fn is_hyprland() -> bool {
    detect_desktop() == Desktop::Hyprland
}

fn drm_driver_for(path: &str) -> Option<String> {
    let real = std::fs::canonicalize(path).ok()?;
    let card = real.file_name()?.to_string_lossy().into_owned();
    let drv = std::fs::read_link(format!("/sys/class/drm/{}/device/driver", card)).ok()?;
    Some(drv.file_name()?.to_string_lossy().into_owned())
}

fn drm_card_is_vkms(card: &str) -> bool {
    let dev = std::path::Path::new("/sys/class/drm").join(card).join("device");
    let has_vkms_name = |p: &std::path::Path| {
        std::fs::canonicalize(p)
            .ok()
            .and_then(|r| r.file_name().map(|f| f.to_string_lossy() == "vkms"))
            .unwrap_or(false)
    };
    has_vkms_name(&dev) || has_vkms_name(&dev.join("driver"))
}

fn card_drivers(only_connected: bool, only_boot_vga: bool) -> Vec<String> {
    let mut connected_cards = std::collections::HashSet::new();
    if only_connected {
        if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if let Some((card, _)) = name.split_once('-') {
                    if !drm_card_is_vkms(card)
                        && std::fs::read_to_string(e.path().join("status")).is_ok_and(|s| s.trim() == "connected")
                    {
                        connected_cards.insert(card.to_string());
                    }
                }
            }
        }
    }
    let mut drivers = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with("card") || name.contains('-') || drm_card_is_vkms(&name) {
                continue;
            }
            if only_connected && !connected_cards.contains(&name) {
                continue;
            }
            if only_boot_vga
                && std::fs::read_to_string(e.path().join("device/boot_vga")).ok().as_deref().map(str::trim) != Some("1")
            {
                continue;
            }
            if let Ok(drv) = std::fs::read_link(e.path().join("device/driver")) {
                if let Some(d) = drv.file_name() {
                    drivers.push(d.to_string_lossy().into_owned());
                }
            }
        }
    }
    drivers
}

fn primary_card_drivers() -> Vec<String> {
    if let Ok(list) = std::env::var("AQ_DRM_DEVICES") {
        if let Some(first) = list.split(':').map(str::trim).find(|s| !s.is_empty()) {
            if let Some(drv) = drm_driver_for(first) {
                return vec![drv];
            }
        }
    }
    for (connected, boot_vga) in [(true, false), (false, true), (false, false)] {
        let drivers = card_drivers(connected, boot_vga);
        if !drivers.is_empty() {
            return drivers;
        }
    }
    Vec::new()
}

/// Detect the compositor GPU from `AQ_DRM_DEVICES` (first entry = primary renderer), which
/// Hyprland exports to everything it launches. Falls back to `LIBVA_DRIVER_NAME`, then to the
/// DRM card that actually drives a connected physical display (or `boot_vga`).
pub fn detect_compositor_gpu() -> GpuVendor {
    if let Ok(list) = std::env::var("AQ_DRM_DEVICES") {
        if let Some(first) = list.split(':').map(str::trim).find(|s| !s.is_empty()) {
            match drm_driver_for(first).as_deref() {
                Some("nvidia") => return GpuVendor::Nvidia,
                Some("i915") | Some("xe") => return GpuVendor::Intel,
                Some(_) => return GpuVendor::Other,
                None => {}
            }
        }
    }
    if std::env::var("LIBVA_DRIVER_NAME").as_deref() == Ok("nvidia") {
        return GpuVendor::Nvidia;
    }
    gpu_from_drivers(&primary_card_drivers())
}

/// True when the primary display GPU is driven by `nouveau` (e.g. Fortnite/open-driver mode on an
/// NVIDIA desktop, where live `vkms` resolution changes fault the GPU and kill `gnome-shell`).
pub fn compositor_uses_nouveau() -> bool {
    primary_card_drivers().iter().any(|d| d == "nouveau")
}

pub fn gpu_from_drivers(drivers: &[String]) -> GpuVendor {
    if drivers.iter().any(|d| d == "i915" || d == "xe") {
        GpuVendor::Intel
    } else if drivers.iter().any(|d| d == "nvidia") {
        GpuVendor::Nvidia
    } else if drivers.is_empty() {
        GpuVendor::Intel
    } else {
        GpuVendor::Other
    }
}

/// `Auto` -> NVENC when Hyprland runs on the NVIDIA GPU, otherwise Intel VA-API.
pub fn resolve_encoder(requested: EncoderBackend, gpu: GpuVendor) -> EncoderBackend {
    match requested {
        EncoderBackend::Auto if gpu == GpuVendor::Nvidia => EncoderBackend::Nvenc,
        EncoderBackend::Auto => EncoderBackend::Vaapi,
        other => other,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MonitorPosition {
    Auto,
    Right,
    Left,
    Above,
    Below,
}

#[derive(Debug, Clone)]
pub struct CaptureConfig {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub bitrate_kbps: u32,
    pub video_port: u16,
    pub target_host: String,
    pub transport_usb: bool,
    pub encoder: EncoderBackend,
    /// GPU Hyprland composites on (decides how frames reach the encoder).
    pub compositor_gpu: GpuVendor,
    pub hyprland_output: String,
    pub create_headless: bool,
    pub monitor_position: MonitorPosition,
    pub monitor_scale: f32,
    pub mirror_of: Option<String>,
    pub tablet_output: Option<String>,
    pub aspect_borders: bool,
    pub pen_only: bool,
    pub node_id_override: Option<u32>,
    pub reset_portal_token: bool,
    pub desktop: Desktop,
    /// GNOME stream on an NVIDIA desktop: frames stay on the GPU (DMA-BUF -> GL -> NVENC). No
    /// read-back, which would stall the compositor every frame (choppy games), and no CPU copies.
    pub gpu_zero_copy: bool,
    /// Game mode: trade picture quality for latency (fastest encoder settings, tight burst
    /// caps, short backlogs). Off = full quality at a steady low latency.
    pub game_mode: bool,
}

impl CaptureConfig {
    /// Extend on a desktop other than Hyprland: the ScreenCast portal creates the virtual monitor
    /// itself (GNOME/Mutter: a real extra monitor that exists while the stream runs).
    pub fn portal_virtual_monitor(&self) -> bool {
        self.desktop != Desktop::Hyprland
            && self.create_headless
            && !self.pen_only
            && self.mirror_of.as_deref().is_none_or(str::is_empty)
    }
}

#[derive(Debug, Clone)]
pub struct PipeWireTarget {
    pub fd: Option<RawFd>,
    pub node_id: u32,
    pub pipewire_serial: Option<u64>,
}

struct PortalLease {
    _proxy: Screencast,
    _session: Session<Screencast>,
    pw_fd: OwnedFd,
    node_id: u32,
    pipewire_serial: Option<u64>,
    /// Picture size the portal negotiated for this stream.
    size: Option<(i32, i32)>,
}

#[derive(Debug, Clone)]
struct MonitorGeometry {
    name: String,
    x: i32,
    y: i32,
    logical_w: i32,
    logical_h: i32,
}

/// Ensures headless `SLATELINK-1` output is cleanly removed on shutdown or error.
pub struct HyprlandOutputGuard {
    output_name: Option<String>,
    was_mirrored: bool,
    /// The hyprctl command that set SlateLink's own monitor rule (None when the user's rule is
    /// used); re-run after a Hyprland config reload, which drops runtime rules.
    applied_rule: Option<Vec<String>>,
}

/// Run hyprctl with a time limit: a frozen compositor never answers, and waiting for it would
/// also hold up the stream's shutdown and its watchdogs.
pub(crate) async fn hyprctl<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> std::io::Result<std::process::Output> {
    let run = Command::new("hyprctl").args(args).kill_on_drop(true).output();
    match tokio::time::timeout(std::time::Duration::from_secs(3), run).await {
        Ok(result) => result,
        Err(_) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "hyprctl did not answer within 3 s")),
    }
}

async fn hyprctl_ok(args: &[String]) -> bool {
    match hyprctl(args).await {
        Ok(out) => out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "ok",
        Err(_) => false,
    }
}

fn parse_primary_monitor_geometry(plain_monitors: &str) -> Option<MonitorGeometry> {
    // Parse `hyprctl monitors` text output without requiring an extra JSON crate:
    //   Monitor eDP-1 (ID 0):
    //       3072x1920@165.00200 at 352x0
    //       ...
    //       scale: 1.3333334
    let mut name: Option<String> = None;
    let mut px_w = 0i32;
    let mut px_h = 0i32;
    let mut pos_x = 0i32;
    let mut pos_y = 0i32;
    let mut scale = 1.0f32;
    let mut got_geom = false;

    for raw_line in plain_monitors.lines() {
        let line = raw_line.trim();
        if line.starts_with("Monitor ") {
            if let Some(n) = name.take() {
                if got_geom && n != "SLATELINK-1" {
                    return Some(MonitorGeometry {
                        name: n,
                        x: pos_x,
                        y: pos_y,
                        logical_w: ((px_w as f32) / scale.max(0.1)).round() as i32,
                        logical_h: ((px_h as f32) / scale.max(0.1)).round() as i32,
                    });
                }
            }
            name = line
                .strip_prefix("Monitor ")
                .and_then(|rest| rest.split_whitespace().next())
                .map(|s| s.to_owned());
            got_geom = false;
            scale = 1.0;
        } else if name.is_some() && line.contains(" at ") && line.contains('x') {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 && parts[1] == "at" {
                if let Some((res_part, _hz)) = parts[0].split_once('@') {
                    if let Some((w_s, h_s)) = res_part.split_once('x') {
                        if let (Ok(w), Ok(h)) = (w_s.parse::<i32>(), h_s.parse::<i32>()) {
                            if let Some((x_s, y_s)) = parts[2].split_once('x') {
                                if let (Ok(x), Ok(y)) = (x_s.parse::<i32>(), y_s.parse::<i32>()) {
                                    px_w = w;
                                    px_h = h;
                                    pos_x = x;
                                    pos_y = y;
                                    got_geom = true;
                                }
                            }
                        }
                    }
                }
            }
        } else if let Some(s_str) = line.strip_prefix("scale:") {
            if let Ok(s) = s_str.trim().parse::<f32>() {
                scale = s;
            }
        }
    }

    if let Some(n) = name {
        if got_geom && n != "SLATELINK-1" {
            return Some(MonitorGeometry {
                name: n,
                x: pos_x,
                y: pos_y,
                logical_w: ((px_w as f32) / scale.max(0.1)).round() as i32,
                logical_h: ((px_h as f32) / scale.max(0.1)).round() as i32,
            });
        }
    }
    None
}

/// First active physical Hyprland monitor (focused preferred, excluding `SLATELINK-1`).
pub async fn primary_hyprland_monitor() -> Option<String> {
    if let Ok(out) = hyprctl(&["monitors", "-j"]).await {
        if out.status.success() {
            if let Ok(items) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                if let Some(arr) = items.as_array() {
                    let focused = arr.iter().find(|m| {
                        m["focused"].as_bool() == Some(true)
                            && m["name"].as_str().is_some_and(|n| n != "SLATELINK-1")
                    });
                    let picked = focused.or_else(|| {
                        arr.iter().find(|m| m["name"].as_str().is_some_and(|n| n != "SLATELINK-1"))
                    });
                    if let Some(name) = picked.and_then(|m| m["name"].as_str()) {
                        return Some(name.to_string());
                    }
                }
            }
        }
    }
    let out = hyprctl(&["monitors"]).await.ok()?;
    out.status
        .success()
        .then(|| parse_primary_monitor_geometry(&String::from_utf8_lossy(&out.stdout)).map(|m| m.name))
        .flatten()
}

async fn resolve_position_str(cfg: &CaptureConfig) -> String {
    if cfg.monitor_position == MonitorPosition::Auto {
        return "auto".to_string();
    }
    let out = match hyprctl(&["monitors"]).await {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => return "auto".to_string(),
    };
    let Some(base) = parse_primary_monitor_geometry(&out) else {
        return "auto".to_string();
    };
    let virt_w = ((cfg.width as f32) / cfg.monitor_scale.max(0.1)).round() as i32;
    let virt_h = ((cfg.height as f32) / cfg.monitor_scale.max(0.1)).round() as i32;

    let (x, y) = match cfg.monitor_position {
        MonitorPosition::Right => (base.x + base.logical_w, base.y),
        MonitorPosition::Left => (base.x - virt_w, base.y),
        MonitorPosition::Above => (base.x, base.y - virt_h),
        MonitorPosition::Below => (base.x, base.y + base.logical_h),
        MonitorPosition::Auto => return "auto".to_string(),
    };
    info!(base_monitor = %base.name, x, y, "Computed headless monitor coordinates");
    format!("{}x{}", x, y)
}

/// Hyprland names of SlateLink's screen-mapped devices (pen digitizer + touchscreen).
pub const MAPPED_DEVICES: [&str; 2] = ["slatelink-s-pen-digitizer", "slatelink-touchscreen"];

/// Bind the pen digitizer and touchscreen to the target Hyprland output (or "all" to span).
pub async fn apply_tablet_output_mapping(target_output: &str) {
    if !is_hyprland() {
        return; // GNOME & co. map tablets themselves (Settings -> Wacom Tablet)
    }
    let mapped = if target_output.eq_ignore_ascii_case("all") {
        ""
    } else {
        target_output
    };
    for device in MAPPED_DEVICES {
        let expr = format!("hl.device({{ name = \"{}\", output = \"{}\" }})", device, mapped);
        match hyprctl(&["eval", &expr]).await {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                if out.status.success() && stdout.trim() == "ok" {
                    info!(device, output = %mapped, "Bound device to Hyprland output");
                } else {
                    // Fallback for non-Lua Hyprland setups
                    let _ = hyprctl(&["keyword", &format!("device[{}]:output", device), mapped]).await;
                }
            }
            Err(err) => warn!(?err, "Failed to invoke hyprctl for device output binding"),
        }
    }
}

fn hypr_config_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("hypr"))
}

fn collect_config_files(dir: &std::path::Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if depth > 0 {
                collect_config_files(&path, depth - 1, out);
            }
        } else if path
            .extension()
            .is_some_and(|e| e == "lua" || e == "conf")
        {
            out.push(path);
        }
    }
}

/// True if `text` (a Hyprland config file) has a monitor rule for `output`:
/// Lua `hl.monitor({ output = "NAME", ... })` or hyprlang `monitor = NAME, ...`.
/// Commented-out rules and rules embedded in strings (e.g. a keybind's shell command) don't count.
pub fn config_has_monitor_rule(text: &str, output: &str) -> bool {
    let dq = format!("\"{}\"", output);
    let sq = format!("'{}'", output);
    let mut from = 0;
    while let Some(pos) = text[from..].find("hl.monitor(") {
        let start = from + pos;
        from = start + "hl.monitor(".len();
        let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
        let prefix = &text[line_start..start];
        if prefix.contains("--") || prefix.contains('"') || prefix.contains('\'') {
            continue; // commented out, or inside a string
        }
        // The rule's text up to its closing parenthesis.
        let mut depth = 0i32;
        let mut end = text.len();
        for (i, ch) in text[start + "hl.monitor".len()..].char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = start + "hl.monitor".len() + i;
                        break;
                    }
                }
                _ => {}
            }
        }
        let body = &text[start..end];
        if body.lines().any(|l| {
            let code = l.split("--").next().unwrap_or("");
            code.contains("output") && (code.contains(&dq) || code.contains(&sq))
        }) {
            return true;
        }
    }
    text.lines().any(|l| {
        let compact: String = l.split('#').next().unwrap_or("").chars().filter(|c| !c.is_whitespace()).collect();
        compact.starts_with(&format!("monitor={},", output))
    })
}

/// Does the user's Hyprland config (hand-written, HyprMod, ...) define a rule for `output`?
pub fn user_has_monitor_rule(output: &str) -> bool {
    let Some(dir) = hypr_config_dir() else { return false };
    let mut files = Vec::new();
    collect_config_files(&dir, 3, &mut files);
    files.iter().any(|f| {
        std::fs::read_to_string(f)
            .map(|t| config_has_monitor_rule(&t, output))
            .unwrap_or(false)
    })
}

/// Current pixel mode of a Hyprland output: (width, height, refresh Hz), rotation applied.
pub fn parse_output_mode(monitors_json: &str, output: &str) -> Option<(u32, u32, f64)> {
    let items: serde_json::Value = serde_json::from_str(monitors_json).ok()?;
    let m = items.as_array()?.iter().find(|m| m["name"].as_str() == Some(output))?;
    let (mut w, mut h) = (m["width"].as_u64()? as u32, m["height"].as_u64()? as u32);
    if m["transform"].as_i64().unwrap_or(0) % 2 == 1 {
        std::mem::swap(&mut w, &mut h);
    }
    Some((w, h, m["refreshRate"].as_f64().unwrap_or(60.0)))
}

async fn query_output_mode(output: &str) -> Option<(u32, u32, f64)> {
    let out = hyprctl(&["monitors", "-j"]).await.ok()?;
    if !out.status.success() {
        return None;
    }
    parse_output_mode(&String::from_utf8_lossy(&out.stdout), output)
}

/// Stream geometry for the virtual display: follows whatever mode it currently has.
/// Frame rate is capped at 120 (the Tab S9 panel's maximum).
fn stream_geometry(mode: (u32, u32, f64)) -> (u32, u32, u32) {
    // Even dimensions: NV12/HEVC need them.
    let (w, h, hz) = mode;
    ((w.max(2)) & !1, (h.max(2)) & !1, (hz.round() as u32).clamp(30, 120))
}

impl HyprlandOutputGuard {
    pub async fn create(cfg: &CaptureConfig) -> Result<Self> {
        if cfg.desktop != Desktop::Hyprland {
            // No hyprctl here: the portal makes the virtual monitor (Extend) or captures an
            // existing one (Mirror); nothing to clean up afterwards.
            return Ok(Self { output_name: None, was_mirrored: false, applied_rule: None });
        }
        if !cfg.create_headless || cfg.pen_only {
            // Mirror / pen-only: make sure no virtual monitor is left over from an earlier
            // extend session (crash, force-kill, SUPER+ALT+T), otherwise the desktop silently
            // keeps extending onto it.
            if let Ok(out) = hyprctl(&["monitors", "all"]).await {
                let listing = String::from_utf8_lossy(&out.stdout);
                let needle = format!("Monitor {} ", cfg.hyprland_output);
                if listing.lines().any(|l| l.starts_with(&needle)) {
                    info!(output = %cfg.hyprland_output, "Removing leftover virtual monitor (mirror/pen-only mode)");
                    let _ = hyprctl(&["output", "remove", &cfg.hyprland_output]).await;
                }
            }
            return Ok(Self {
                output_name: None,
                was_mirrored: false,
                applied_rule: None,
            });
        }
        info!(output = %cfg.hyprland_output, "Creating headless Hyprland output for Galaxy Tab S9");
        let status = hyprctl(&["output", "create", "headless", &cfg.hyprland_output])
            .await
            .context("Failed to invoke hyprctl to create headless output")?
            .status;
        if !status.success() {
            warn!(output = %cfg.hyprland_output, %status, "hyprctl output create returned non-zero (output may already exist)");
        }

        let mirrors = cfg.mirror_of.as_deref().is_some_and(|m| !m.is_empty());
        if !mirrors && user_has_monitor_rule(&cfg.hyprland_output) {
            // Hyprland already applied the user's own rule (HyprMod / hyprland config) when the
            // output appeared. Don't override it: resolution, refresh, position, scale, rotation
            // and colour settings are all theirs; the stream adapts to whatever they choose.
            info!(
                output = %cfg.hyprland_output,
                "Using your Hyprland monitor rule for the virtual display (SlateLink's size/position/scale settings not applied)"
            );
            return Ok(Self {
                output_name: Some(cfg.hyprland_output.clone()),
                was_mirrored: false,
                applied_rule: None,
            });
        }

        let mode = format!("{}x{}@{}", cfg.width, cfg.height, cfg.refresh_hz);
        let pos = resolve_position_str(cfg).await;
        let mirror_part = cfg
            .mirror_of
            .as_deref()
            .filter(|m| !m.is_empty())
            .map(|m| format!(", mirror = \"{}\"", m))
            .unwrap_or_default();

        let lua_expr = format!(
            "hl.monitor({{ output = \"{}\", mode = \"{}\", position = \"{}\", scale = {:.2}{} }})",
            cfg.hyprland_output, mode, pos, cfg.monitor_scale, mirror_part
        );
        let eval_args = vec!["eval".to_string(), lua_expr];
        let mut applied_rule = Some(eval_args.clone());
        if !hyprctl_ok(&eval_args).await {
            let mirror_suffix = cfg
                .mirror_of
                .as_deref()
                .filter(|m| !m.is_empty())
                .map(|m| format!(",mirror,{}", m))
                .unwrap_or_default();
            let monitor_rule = format!(
                "{},{},{},{:.2}{}",
                cfg.hyprland_output, mode, pos, cfg.monitor_scale, mirror_suffix
            );
            let kw_args = vec!["keyword".to_string(), "monitor".to_string(), monitor_rule];
            anyhow::ensure!(
                hyprctl_ok(&kw_args).await,
                "Failed to configure Hyprland monitor '{}' (hyprctl eval and keyword both refused)",
                cfg.hyprland_output
            );
            applied_rule = Some(kw_args);
        }

        Ok(Self {
            output_name: Some(cfg.hyprland_output.clone()),
            was_mirrored: cfg.mirror_of.as_deref().is_some_and(|m| !m.is_empty()),
            applied_rule,
        })
    }

    /// After a Hyprland config reload: put SlateLink's monitor rule back (it was dropped).
    /// If the user has meanwhile added their own rule for the output, theirs wins from now on.
    pub async fn reapply_after_reload(&mut self) {
        let Some(name) = self.output_name.clone() else { return };
        if user_has_monitor_rule(&name) {
            if self.applied_rule.take().is_some() {
                info!(output = %name, "Your Hyprland monitor rule now controls the virtual display");
            }
            return;
        }
        if let Some(args) = &self.applied_rule {
            if hyprctl_ok(args).await {
                info!(output = %name, "Re-applied the virtual display settings after a Hyprland config reload");
            } else {
                warn!(output = %name, "Could not re-apply the virtual display settings after a config reload");
            }
        }
    }

    pub async fn cleanup(&mut self) {
        if let Some(name) = self.output_name.take() {
            info!(output = %name, "Removing headless Hyprland output");
            if self.was_mirrored {
                let expr = format!(
                    "hl.monitor({{ output = \"{}\", mirror = \"none\" }})",
                    name
                );
                let _ = hyprctl(&["eval", &expr]).await;
            }
            let _ = hyprctl(&["output", "remove", &name]).await;
        }
    }
}

impl Drop for HyprlandOutputGuard {
    fn drop(&mut self) {
        if let Some(name) = self.output_name.take() {
            if self.was_mirrored {
                let expr = format!(
                    "hl.monitor({{ output = \"{}\", mirror = \"none\" }})",
                    name
                );
                let _ = std::process::Command::new("timeout")
                    .args(["2", "hyprctl", "eval", &expr])
                    .status();
            }
            let _ = std::process::Command::new("timeout")
                .args(["2", "hyprctl", "output", "remove", &name])
                .status();
        }
    }
}

fn token_cache_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("slatelink"))
}

fn portal_token_path(profile_key: &str) -> Option<PathBuf> {
    let sanitized: String = profile_key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    Some(token_cache_dir()?.join(format!("screencast-token-{}", sanitized)))
}

fn load_restore_token(profile_key: &str) -> Option<String> {
    let path = portal_token_path(profile_key)?;
    let token = std::fs::read_to_string(path).ok()?;
    let trimmed = token.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn save_restore_token(profile_key: &str, token: &str) {
    if let Some(path) = portal_token_path(profile_key) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, token);
    }
}

async fn acquire_portal_lease(
    profile_key: &str,
    reset_token: bool,
    source: SourceType,
) -> Result<PortalLease> {
    if reset_token {
        if let Some(dir) = token_cache_dir() {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    if entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("screencast-token")
                    {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
    }

    let saved_token = if reset_token {
        None
    } else {
        load_restore_token(profile_key)
    };

    let proxy = Screencast::new()
        .await
        .context("Failed to connect to org.freedesktop.portal.ScreenCast")?;
    let session = proxy
        .create_session(Default::default())
        .await
        .context("Failed to create ScreenCast portal session")?;

    let mut select_opts = SelectSourcesOptions::default()
        .set_cursor_mode(CursorMode::EMBEDDED)
        .set_sources(source)
        .set_multiple(false)
        .set_persist_mode(PersistMode::ExplicitlyRevoked);
    if let Some(ref token) = saved_token {
        select_opts = select_opts.set_restore_token(Some(token.as_str()));
    }

    proxy
        .select_sources(&session, select_opts)
        .await
        .context("Failed to select ScreenCast sources")?;

    info!(profile_key, virtual_monitor = (source == SourceType::VIRTUAL), "Requesting ScreenCast stream from xdg-desktop-portal...");
    let streams = proxy
        .start(&session, None, Default::default())
        .await
        .context("Failed to start ScreenCast portal request")?
        .response()
        .context("ScreenCast portal request was cancelled or denied")?;

    if let Some(token) = streams.restore_token() {
        save_restore_token(profile_key, token);
    }

    let stream = streams
        .streams()
        .first()
        .context("ScreenCast portal returned zero video streams")?;
    let node_id = stream.pipe_wire_node_id();
    let pipewire_serial = stream.pipewire_serial();

    let pw_fd = proxy
        .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
        .await
        .context("Failed to open PipeWire remote FD from ScreenCast portal")?;

    info!(
        node_id,
        ?pipewire_serial,
        size = ?stream.size(),
        "Acquired PipeWire ScreenCast stream"
    );

    Ok(PortalLease {
        _proxy: proxy,
        _session: session,
        pw_fd,
        node_id,
        pipewire_serial,
        size: stream.size(),
    })
}

/// [`acquire_portal_lease`], but a portal that never answers can't hold up the host: shutdown ends
/// the wait (`None`), and so does a time limit when permission was already given (no picker to
/// wait for; if the portal asks again anyway, there is a minute to answer it).
async fn acquire_portal_lease_or_stop(
    profile_key: &str,
    reset_token: bool,
    source: SourceType,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<Option<PortalLease>> {
    let permitted = !reset_token && load_restore_token(profile_key).is_some();
    tokio::select! {
        lease = acquire_portal_lease(profile_key, reset_token, source) => lease.map(Some),
        _ = shutdown.changed() => Ok(None),
        _ = tokio::time::sleep(std::time::Duration::from_secs(60)), if permitted => {
            anyhow::bail!("The desktop's screen-sharing service (xdg-desktop-portal) did not answer within 60 s")
        }
    }
}

/// Re-create the virtual display so screen capture sees its new shape. Hyprland's capture service
/// (xdph) only reads a display's size/rotation when the display appears, so after a resolution or
/// rotation change it keeps capturing the old shape (portrait squeezed into landscape). The
/// workspaces that were on the display are moved back afterwards, and focus is restored.
async fn recreate_virtual_output(name: &str, want: (u32, u32)) {
    let query = |args: &'static [&'static str]| async move {
        let out = hyprctl(args).await.ok()?;
        serde_json::from_slice::<serde_json::Value>(&out.stdout).ok()
    };
    let workspaces: Vec<String> = query(&["workspaces", "-j"]).await
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter(|w| w["monitor"].as_str() == Some(name))
        .filter_map(|w| w["id"].as_i64())
        .filter(|id| *id > 0) // special (scratchpad) workspaces follow the focused monitor anyway
        .map(|id| id.to_string())
        .collect();
    let monitors = query(&["monitors", "-j"]).await.and_then(|v| v.as_array().cloned()).unwrap_or_default();
    let shown_here = monitors.iter()
        .find(|m| m["name"].as_str() == Some(name))
        .and_then(|m| m["activeWorkspace"]["id"].as_i64());
    let focused = query(&["activeworkspace", "-j"]).await.and_then(|v| v["id"].as_i64());
    info!(output = %name, ?workspaces, "Re-creating the virtual display for its new shape");

    let _ = hyprctl(&["output", "remove", name]).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let _ = hyprctl(&["output", "create", "headless", name]).await;
    // Hyprland applies the monitor rule (the user's, or SlateLink's) as the display appears.
    for _ in 0..20 {
        if let Some(m) = query_output_mode(name).await {
            if stream_geometry(m).0 == want.0 && stream_geometry(m).1 == want.1 {
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let dispatch = |expr: String| async move {
        let _ = hyprctl(&["dispatch", &expr]).await;
    };
    for ws in &workspaces {
        dispatch(format!("hl.dsp.workspace.move({{ workspace = \"{ws}\", monitor = \"{name}\" }})")).await;
    }
    if let Some(ws) = shown_here {
        dispatch(format!("hl.dsp.focus({{ workspace = {ws} }})")).await;
    }
    if let Some(ws) = focused {
        dispatch(format!("hl.dsp.focus({{ workspace = {ws} }})")).await;
    }
}

/// Build the `gst-launch-1.0` argument list for PipeWire -> hardware HEVC -> TCP/UDP sink.
/// Arguments for the `gst-launch-1.0` child, which can't take keyframe requests: keyframes
/// stay at once per second so a lost packet never freezes the picture for long.
pub fn build_gst_args(cfg: &CaptureConfig, target: &PipeWireTarget) -> Vec<String> {
    build_gst_args_for(cfg, target, false)
}

/// [keyframe_on_request]: the in-process pipeline, which forces an IDR whenever the tablet
/// asks, so periodic keyframes are only a 2 s safety net (recovery if a request is lost).
pub fn build_gst_args_for(cfg: &CaptureConfig, target: &PipeWireTarget, keyframe_on_request: bool) -> Vec<String> {
    let mut args = vec!["-e".to_string(), "pipewiresrc".to_string()];
    if let Some(fd) = target.fd {
        args.push(format!("fd={}", fd));
    }
    if let Some(serial) = target.pipewire_serial {
        args.push(format!("target-object={}", serial));
    } else {
        args.push(format!("path={}", target.node_id));
    }
    let fps = cfg.refresh_hz.clamp(30, 240);
    args.push("name=sl_src".to_string());
    args.push("do-timestamp=true".to_string());
    let virtual_caps = cfg.portal_virtual_monitor().then(|| {
        // The portal's virtual monitor takes the size the stream asks for: ask for the tablet's.
        // GNOME makes its virtual monitor's refresh match the stream's maximum frame rate
        // (default 60 Hz): ask for the full rate.
        let rate = if cfg.desktop == Desktop::Gnome { format!(",max-framerate={fps}/1") } else { String::new() };
        if cfg.gpu_zero_copy {
            // Prefer zero-copy DMA-BUF, but allow SystemMemory (MemFd) fallback when Mutter/NVIDIA
            // rejects DMA-BUF modifiers during PipeWire negotiation ("no more input formats").
            format!(
                "video/x-raw(memory:DMABuf),width={},height={}{};video/x-raw,width={},height={}{}",
                cfg.width, cfg.height, rate, cfg.width, cfg.height, rate
            )
        } else {
            format!("video/x-raw,width={},height={}{}", cfg.width, cfg.height, rate)
        }
    });
    // Re-send the last frame only when the screen is really idle: 1.5 frame intervals. At or
    // below one interval (e.g. 16 ms against GNOME's 16.68 ms at 59.95 Hz) the keepalive fires
    // just before each real frame, and `videorate drop-only` below then keeps the stale repeat
    // and drops the fresh frame (seen live: up to ~30% of real frames dropped, +1 frame lag).
    args.push(format!("keepalive-time={}", 1500_u32.div_ceil(fps)));
    if let Some(caps) = virtual_caps {
        args.extend(["!".into(), caps]);
    } else if cfg.gpu_zero_copy {
        // On a physical display Mutter already follows vblank. A second interval
        // check can skip a refresh on small scheduling jitter. Negotiate variable
        // timing and leave the upper bound to videorate below.
        // Keep SystemMemory as fallback after DMA-BUF so Mutter/PipeWire fallback to MemFd works.
        let caps = if cfg.desktop == Desktop::Gnome {
            "video/x-raw(memory:DMABuf),max-framerate=0/1;video/x-raw,max-framerate=0/1"
        } else {
            "video/x-raw(memory:DMABuf);video/x-raw"
        };
        args.extend(["!".into(), caps.into()]);
    }
    // Cap the screencast at `fps` without holding frames back: drop-only mode passes each frame
    // through immediately (measured 0.4 ms) and just discards extras from faster panels (165 Hz).
    // The fixed-rate mode we used before held every frame until the next one arrived (+1 frame,
    // ~11 ms). The 10 % headroom keeps capture jitter from dropping legitimate frames.
    // capssetter then declares the nominal rate so CBR rate control budgets per frame correctly.
    args.extend([
        "!".into(),
        "videorate".into(),
        "drop-only=true".into(),
        format!("max-rate={}", fps + fps / 10),
        "!".into(),
        "capssetter".into(),
        "join=true".into(),
        "replace=false".into(),
        format!("caps=video/x-raw,framerate={}/1", fps),
        "!".into(),
        "queue".into(),
        "max-size-buffers=1".into(),
        "max-size-bytes=0".into(),
        "max-size-time=0".into(),
        "leaky=downstream".into(),
        "name=sl_queue".into(),
    ]);

    // In-process: packet-loss/reconnect requests trigger an immediate IDR frame via
    // GstForceKeyUnit, so periodic IDR bursts only need to be a 2 s safety net. The child
    // process can't take requests, so it keeps one keyframe per second.
    let gop = if keyframe_on_request { fps * 2 } else { fps };
    // Rate-control buffer = the most bits one frame (a keyframe) may take. Game mode and Wi-Fi:
    // 3 frames' worth. With 2, every keyframe came out visibly blocky (35.5 dB against 40.9 dB in
    // the same 6 Mbit/s NVENC p1 stream) to save 3 packets; more makes bursts that saturate
    // 2.4 GHz Wi-Fi. USB normal: 8 frames.
    let vbv_frames = if cfg.transport_usb && !cfg.game_mode { 8 } else { 3 };
    let vbv_kbits = (cfg.bitrate_kbps * vbv_frames / fps).max(1);
    let game = cfg.game_mode;
    // Intel iHD: measured on this Raptor Lake iGPU, only TU 7 (fastest) sustains 2560x1600 at
    // high frame rates; slower presets cap out around 60-100 fps. Override for experiments.
    let target_usage = std::env::var("SLATELINK_VA_TARGET_USAGE")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|v| (1..=7).contains(v))
        .unwrap_or(7);
    let nvenc_args = |args: &mut Vec<String>, upload: &[&str]| {
        for part in upload {
            args.push("!".into());
            args.push((*part).into());
        }
        args.extend([
            "!".into(),
            "nvh265enc".into(),
            "aud=true".into(),
            "zerolatency=true".into(),
        ]);
        if game {
            // Fastest (measured 1.3 ms per 2560x1600 frame on the RTX 4060).
            args.extend(["preset=p1".into(), "tune=ultra-low-latency".into()]);
        } else {
            // Balanced quality (4.3 ms per frame, well inside 8.3 ms at 120 Hz); adaptive
            // quantization spends bits where the eye notices (text edges, gradients).
            args.extend(["preset=p4".into(), "tune=low-latency".into(), "spatial-aq=true".into()]);
        }
        args.extend([
            "rc-mode=cbr".into(),
            "repeat-sequence-header=true".into(),
            format!("bitrate={}", cfg.bitrate_kbps),
            format!("gop-size={}", gop),
            "bframes=0".into(),
            format!("vbv-buffer-size={}", vbv_kbits),
            "name=sl_enc".into(),
        ]);
    };
    match cfg.encoder {
        EncoderBackend::Software => {
            // CPU encoder: plain frames in system memory, scaled on the CPU (a pass-through when
            // sizes match). Tuned for latency: no lookahead, no B-frames, one frame thread.
            args.extend([
                "!".into(),
                "videoconvertscale".into(),
                format!("add-borders={}", cfg.aspect_borders),
                "n-threads=4".into(),
                "!".into(),
                format!("video/x-raw,format=I420,width={},height={}", cfg.width, cfg.height),
                "!".into(),
                "x265enc".into(),
                "speed-preset=ultrafast".into(),
                "tune=zerolatency".into(),
                format!("bitrate={}", cfg.bitrate_kbps),
                format!("key-int-max={}", gop),
                // Game mode: slices=4 (each frame encoded in parallel parts, -22 % time at
                // 2560x1600, slightly less efficient) and no SAO filter (faster, a bit softer).
                // Normal mode runs at <= 60 fps on the CPU, so it has time for the full quality.
                format!(
                    "option-string=repeat-headers=1:aud=1:bframes=0:rc-lookahead=0:frame-threads=1:\
                     scenecut=0:{}vbv-maxrate={}:vbv-bufsize={}",
                    if game { "slices=4:sao=0:" } else { "" },
                    cfg.bitrate_kbps,
                    vbv_kbits
                ),
                "name=sl_enc".into(),
            ]);
        }
        EncoderBackend::Vaapi | EncoderBackend::Auto => {
            // (No video-direction: a rotated monitor's capture already arrives upright; following
            // PipeWire's rotation hint would turn it a second time.)
            args.extend(["!".into(), "vapostproc".into()]);
            if cfg.aspect_borders {
                args.push("add-borders=true".into());
            }
            args.extend([
                "!".into(),
                format!(
                    "video/x-raw(memory:VAMemory),format=NV12,width={},height={},colorimetry=bt709",
                    cfg.width, cfg.height
                ),
                "!".into(),
                "vah265enc".into(),
                "aud=true".into(),
                "rate-control=cbr".into(),
                format!("bitrate={}", cfg.bitrate_kbps),
                format!("key-int-max={}", gop),
                "b-frames=0".into(),
                "ref-frames=1".into(),
                format!("cpb-size={}", vbv_kbits), // burst cap, as for NVENC/x265
                format!("target-usage={}", target_usage),
                "name=sl_enc".into(),
            ]);
        }
        EncoderBackend::Nvenc if cfg.compositor_gpu != GpuVendor::Nvidia => {
            // Desktop on Intel, encode on NVIDIA: Intel's video engine imports the screen
            // zero-copy and scales/converts to NV12, then only the small NV12 frame crosses to
            // the RTX for encoding.
            // (No video-direction: a rotated monitor's capture already arrives upright; following
            // PipeWire's rotation hint would turn it a second time.)
            args.extend(["!".into(), "vapostproc".into()]);
            if cfg.aspect_borders {
                args.push("add-borders=true".into());
            }
            args.extend([
                "!".into(),
                format!("video/x-raw,format=NV12,width={},height={},colorimetry=bt709", cfg.width, cfg.height),
            ]);
            nvenc_args(&mut args, &["cudaupload"]);
        }
        EncoderBackend::Nvenc if cfg.gpu_zero_copy => {
            // PipeWire DMA-BUF imports as EGLImage, which nvh265enc rejects ("Not a GL PBO memory")
            // unless converted on the GPU into NV12 GLMemoryPBO first. Keep BT.709 colorimetry.
            nvenc_args(
                &mut args,
                &[
                    "glupload",
                    "glcolorconvert",
                    "video/x-raw(memory:GLMemory),format=NV12,colorimetry=bt709",
                ],
            );
        }
        EncoderBackend::Nvenc => {
            // Desktop on NVIDIA: NVENC takes RGB directly and converts on the GPU. The CPU
            // scaler is a pass-through when sizes already match (Extend mode); it only does work
            // in Mirror mode when the panel resolution differs from the tablet's.
            args.extend([
                "!".into(),
                "videoconvertscale".into(),
                format!("add-borders={}", cfg.aspect_borders),
                "n-threads=4".into(),
                "!".into(),
                format!(
                    "video/x-raw,format=(string){{BGRx,BGRA,RGBx,RGBA}},width={},height={}",
                    cfg.width, cfg.height
                ),
            ]);
            nvenc_args(&mut args, &["cudaupload"]);
        }
    }

    // No h265parse: every encoder already emits whole access units with AUD and in-band
    // VPS/SPS/PPS on keyframes (aud / repeat-headers), and rtph265pay re-sends the parameter sets
    // itself; a parser only re-scanned every frame.
    args.extend([
        "!".into(),
        "video/x-h265,stream-format=byte-stream,alignment=au".into(),
        "!".into(),
    ]);

    if cfg.transport_usb {
        // RTP over TCP (RFC 4571 length framing): the RTP marker bit flags the last packet of
        // each frame, so the tablet decodes a frame the instant it arrives. A raw Annex-B byte
        // stream has no end-of-frame signal and cost one full frame of waiting.
        args.extend([
            "rtph265pay".into(),
            "config-interval=-1".into(),
            "mtu=60000".into(),
            "!".into(),
            "rtpstreampay".into(),
            "!".into(),
            "tcpserversink".into(),
            "host=127.0.0.1".into(),
            format!("port={}", cfg.video_port),
            "sync=false".into(),
            // The tablet resyncs on its own (waits for the next keyframe after any gap), so
            // the server never needs to search for keyframes in the RTP stream.
            "sync-method=latest".into(),
            "recover-policy=latest".into(),
            // Bound the backlog by time, not buffers (these are RTP packets: one keyframe is many
            // of them). Skipping ahead means a short freeze until the next keyframe, so normal
            // mode tolerates a longer USB hiccup (150 / 300 ms) than game mode (40 / 100 ms).
            "unit-format=time".into(),
            format!("units-soft-max={}", if game { 40_000_000 } else { 150_000_000 }),
            format!("units-max={}", if game { 100_000_000 } else { 300_000_000 }),
        ]);
    } else {
        args.extend([
            "rtph265pay".into(),
            "config-interval=1".into(),
            // 1400: fits a 1500-byte Wi-Fi/Ethernet frame with room for tunnels; ~15 % fewer
            // packets per frame than 1200.
            "mtu=1400".into(),
            "!".into(),
            "udpsink".into(),
            "name=sl_udpsink".into(),
            format!("host={}", cfg.target_host),
            format!("port={}", cfg.video_port),
            "sync=false".into(),
            "async=false".into(),
            // Bound queued stale video on Wi-Fi: Linux doubles SO_SNDBUF, so 64 KB asks for 128 KB
            // (~110 ms at 9 Mbit/s). A 512 KB request became a 1 MB (~930 ms) queue that caused
            // packets to age past VIDEO_MAX_AGE before the tablet's NACK could reach the host.
            format!("buffer-size={}", if cfg.game_mode { 49_152 } else { 65_536 }),
            "qos-dscp=34".into(), // AF41 (AC_VI): keeps audio/input EF (AC_VO) higher priority
        ]);
    }

    args
}

// Sample once per second. Back off quickly on persistent loss, then probe capacity
// slowly. The configured bitrate is always the ceiling, including after a restart.
struct WifiBudget {
    ceiling: u32,
    rate: u32,
    quiet: u8,
    previous: crate::retransmit::RetransmitStats,
}

impl WifiBudget {
    fn new(rate: u32, previous: crate::retransmit::RetransmitStats) -> Self {
        Self { ceiling: rate, rate, quiet: 0, previous }
    }

    fn update(&mut self, stats: crate::retransmit::RetransmitStats) -> Option<u32> {
        let prev = std::mem::replace(&mut self.previous, stats);
        let requests = stats.requests.saturating_sub(prev.requests);
        let old = self.rate;
        if stats.send_errors > prev.send_errors || requests >= 12
            || stats.missed_expired.saturating_sub(prev.missed_expired) >= 4 {
            let floor = (self.ceiling / 4).max(1500).min(self.ceiling);
            self.rate = (old * 3 / 4).max(floor);
            self.quiet = 0;
        } else if requests <= 1 && old < self.ceiling {
            self.quiet += 1;
            if self.quiet >= 5 {
                self.rate = (old + self.ceiling / 10).min(self.ceiling);
                self.quiet = 0;
            }
        } else {
            self.quiet = 0;
        }
        (old != self.rate).then_some(self.rate)
    }
}

#[test]
fn wifi_budget_backs_off_then_restores_user_ceiling() {
    let mut stats = crate::retransmit::RetransmitStats::default();
    let mut budget = WifiBudget::new(6000, stats);
    stats.send_errors = 1;
    assert_eq!(budget.update(stats), Some(4500));
    for _ in 0..10 { stats.requests += 20; budget.update(stats); }
    assert_eq!(budget.rate, 1500);
    for _ in 0..4 { assert_eq!(budget.update(stats), None); }
    for _ in 0..50 { budget.update(stats); }
    assert_eq!(budget.rate, 6000);
}

pub async fn run_video_pipeline(
    cfg: CaptureConfig,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    run_video_pipeline_with_control(cfg, shutdown, None, None).await
}

/// Text every encoder-start failure carries, so callers (the GNOME loop's game-monitor
/// fallback) can tell it apart from a screen-session failure.
pub const ENCODER_START_FAILED: &str = "the video encoder failed to start";

/// Hardware-encoder failures right after start (e.g. NVENC out of memory while a game fills
/// the GPU), counted across stream restarts.
static HW_ENCODER_STRIKES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// While set: hardware encoding failed repeatedly, use x265 on the CPU (retried after a while).
static SOFTWARE_FALLBACK_SINCE: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
/// How long the CPU fallback lasts before the next stream start tries the GPU encoder again.
const SOFTWARE_FALLBACK_FOR: std::time::Duration = std::time::Duration::from_secs(120);

/// Text of a hardware encoder / GPU memory failure (NVENC, CUDA, VA-API running out of memory).
fn is_hw_encoder_error_text(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    // Encoder/driver signatures only (a bare "encode" also matched unrelated caps errors).
    ["nv_enc", "nvenc", "cuda", "out of memory", "out_of_memory", "vaapi", "va error", "encoder", "failed to encode"]
        .iter()
        .any(|k| t.contains(k))
}

pub fn is_encoder_start_failure(err: &anyhow::Error) -> bool {
    format!("{err:#}").contains(ENCODER_START_FAILED)
}

/// CPU encoding settings for this stream: no GPU zero-copy, and normal mode at 60 fps (a full-
/// resolution frame takes ~11 ms on the CPU); game mode keeps its rate at its lower resolution.
fn use_software_encoder(cfg: &mut CaptureConfig) {
    cfg.encoder = EncoderBackend::Software;
    cfg.gpu_zero_copy = false;
    if !cfg.game_mode {
        cfg.refresh_hz = cfg.refresh_hz.min(60);
    }
}

/// Start of a stream: apply an active CPU fallback, or end an expired one (try the GPU again).
fn apply_encoder_fallback(cfg: &mut CaptureConfig) {
    if cfg.encoder == EncoderBackend::Software {
        return;
    }
    let mut since = SOFTWARE_FALLBACK_SINCE.lock().unwrap_or_else(|e| e.into_inner());
    match *since {
        Some(t) if t.elapsed() < SOFTWARE_FALLBACK_FOR => {
            info!("Hardware video encoder failed recently; encoding on the CPU for now");
            use_software_encoder(cfg);
        }
        Some(_) => {
            info!("Trying the hardware video encoder again");
            *since = None;
        }
        None => {}
    }
}

/// A pipeline ended: if a hardware encoder failed right after start, count it; on the second
/// failure in a row switch this stream to the CPU encoder (returns true: restart with it).
fn note_encoder_failure(cfg: &mut CaptureConfig, err: &anyhow::Error, ran: std::time::Duration) -> bool {
    use std::sync::atomic::Ordering;
    if cfg.encoder == EncoderBackend::Software {
        return false;
    }
    if ran > std::time::Duration::from_secs(5) {
        HW_ENCODER_STRIKES.store(0, Ordering::Relaxed);
        return false;
    }
    if !is_hw_encoder_error_text(&format!("{err:#}")) {
        return false;
    }
    let strikes = HW_ENCODER_STRIKES.fetch_add(1, Ordering::Relaxed) + 1;
    if strikes < 2 || !gst_element_available_cached("x265enc") {
        return false;
    }
    HW_ENCODER_STRIKES.store(0, Ordering::Relaxed);
    *SOFTWARE_FALLBACK_SINCE.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
    warn!(
        encoder = ?cfg.encoder,
        "Hardware video encoder keeps failing to start (GPU memory full?); encoding on the CPU for {} s",
        SOFTWARE_FALLBACK_FOR.as_secs()
    );
    use_software_encoder(cfg);
    true
}

/// Restarts done because the screen stopped updating while in use (reset when it updates).
static DEAD_SCREEN_RESTARTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub async fn run_video_pipeline_with_control(
    mut cfg: CaptureConfig,
    mut shutdown: watch::Receiver<bool>,
    mut keyframe_rx: Option<watch::Receiver<u64>>,
    retransmit: Option<std::sync::Arc<crate::retransmit::RtpRetransmit>>,
) -> Result<()> {
    apply_encoder_fallback(&mut cfg);
    let mut output_guard = HyprlandOutputGuard::create(&cfg).await?;
    let mut reloads = crate::hypr_ipc::config_reloads();
    // Extend mode: the stream follows the virtual display's actual mode, so it can be changed
    // natively (HyprMod, hyprland config, `hyprctl`) at any time, even while streaming.
    let follow_output = cfg.desktop == Desktop::Hyprland && cfg.create_headless && !cfg.pen_only;
    if follow_output {
        let mut mode = None;
        for _ in 0..20 {
            mode = query_output_mode(&cfg.hyprland_output).await;
            if mode.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        if let Some(m) = mode {
            let (w, h, fps) = stream_geometry(m);
            info!(width = w, height = h, fps, "Virtual display mode (stream follows it)");
            cfg.width = w;
            cfg.height = h;
            cfg.refresh_hz = fps;
        }
    }

    if cfg.pen_only {
        info!("Running in pen-only mode (video streaming disabled)");
        let _ = shutdown.changed().await;
        return Ok(());
    }

    let token_profile = if cfg.create_headless {
        if let Some(ref m) = cfg.mirror_of {
            format!("mirror-{}", m)
        } else {
            format!("headless-{}", cfg.hyprland_output)
        }
    } else {
        cfg.tablet_output
            .as_deref()
            .unwrap_or("main-display")
            .to_string()
    };

    let (mut lease, mut target) = if let Some(node_id) = cfg.node_id_override {
        info!(node_id, "Using explicit PipeWire node ID override");
        (
            None,
            PipeWireTarget {
                fd: None,
                node_id,
                pipewire_serial: None,
            },
        )
    } else {
        let source = if cfg.portal_virtual_monitor() { SourceType::VIRTUAL } else { SourceType::MONITOR };
        let Some(lease) =
            acquire_portal_lease_or_stop(&token_profile, cfg.reset_portal_token, source, &mut shutdown).await?
        else {
            output_guard.cleanup().await;
            return Ok(());
        };
        if cfg.desktop != Desktop::Hyprland && !cfg.portal_virtual_monitor() {
            // Mirror: stream the monitor at its own size when it fits the tablet (no scaling at
            // all; the tablet scales on its GPU for free). Larger screens are scaled down.
            if let Some((w, h)) = lease.size {
                let (w, h) = ((w.max(2) as u32) & !1, (h.max(2) as u32) & !1);
                if w * h <= cfg.width * cfg.height {
                    info!(width = w, height = h, "Streaming the monitor at its native size");
                    cfg.width = w;
                    cfg.height = h;
                }
            }
        }
        let target = PipeWireTarget {
            fd: Some(3),
            node_id: lease.node_id,
            pipewire_serial: lease.pipewire_serial,
        };
        (Some(lease), target)
    };

    let mut gst_args = build_gst_args(&cfg, &target);
    info!(cmd = %format!("gst-launch-1.0 {}", gst_args.join(" ")), "Launching PipeWire hardware capture pipeline");

    enum ActivePipeline {
        InProcess {
            pipeline: crate::gst_video::InProcessPipeline,
            exit_rx: tokio::sync::oneshot::Receiver<Result<()>>,
        },
        Subprocess(tokio::process::Child),
    }

    async fn wait_keyframe(rx: &mut Option<watch::Receiver<u64>>) {
        match rx.as_mut() {
            Some(r) => {
                let _ = r.changed().await;
            }
            None => std::future::pending::<()>().await,
        }
    }

    if let Some(rx) = keyframe_rx.as_mut() {
        let _ = rx.borrow_and_update();
    }

    let mut restarts: u32 = 0;
    // On Wi-Fi, cap forced IDRs to at most one per 400 ms so repeated packet drops cannot trigger
    // back-to-back keyframe storms that saturate the link; USB keeps fast 120 ms recovery.
    let keyframe_min_gap = if cfg.transport_usb {
        std::time::Duration::from_millis(120)
    } else {
        std::time::Duration::from_millis(400)
    };
    let mut last_forced_idr: Option<std::time::Instant> = None;
    let result: Result<()> = loop {
        let raw_fd = lease.as_ref().map(|portal| portal.pw_fd.as_raw_fd());
        let mut active = None;
        if crate::gst_video::InProcessPipeline::is_supported(&cfg) {
            // In-process pipeline shares `lease.pw_fd` directly (`pipewiresrc` keeps `fd` open
            // across stops; `lease` owns it). Falls back cleanly to `gst-launch-1.0` if
            // GStreamer shared libraries cannot load or initialize.
            let mut inproc_target = target.clone();
            inproc_target.fd = raw_fd;
            let inproc_args = build_gst_args_for(&cfg, &inproc_target, true);
            if let Some(rt) = retransmit.as_ref() {
                rt.clear(); // a fresh stream starts a fresh RTP sequence space
            }
            match crate::gst_video::InProcessPipeline::launch_with_retransmit(
                &inproc_args,
                retransmit.clone(),
            ) {
                Ok(mut p) => {
                    if let Some(exit_rx) = p.take_exit_rx() {
                        info!("Running GStreamer video pipeline in-process (keyframe-on-request enabled)");
                        active = Some(ActivePipeline::InProcess { pipeline: p, exit_rx });
                    }
                }
                Err(err) => {
                    if note_encoder_failure(&mut cfg, &err, std::time::Duration::ZERO) {
                        gst_args = build_gst_args(&cfg, &target);
                        continue; // retry right away with the CPU encoder
                    }
                    if cfg.encoder != EncoderBackend::Software && is_hw_encoder_error_text(&format!("{err:#}")) {
                        // The child would hit the same encoder error: end this run (the caller
                        // restarts it; the next failure switches to the CPU encoder).
                        break Err(err.context(ENCODER_START_FAILED));
                    }
                    warn!(?err, "In-process GStreamer unavailable; falling back to gst-launch-1.0 child");
                }
            }
        }

        let mut active = match active {
            Some(a) => a,
            None => {
                let mut std_cmd = std::process::Command::new("gst-launch-1.0");
                std_cmd.args(&gst_args);
                if std::env::var("LIBVA_DRIVER_NAME").as_deref() == Ok("nvidia") {
                    // Session is set up for NVIDIA (decode-only VA driver); Intel VA-API needs iHD,
                    // while AMD/other VA-API should fall back to libva's default driver selection.
                    if cfg.compositor_gpu == GpuVendor::Intel {
                        std_cmd.env("LIBVA_DRIVER_NAME", "iHD");
                    } else {
                        std_cmd.env_remove("LIBVA_DRIVER_NAME");
                    }
                }
                if let Some(raw_fd) = raw_fd {
                    // Safety: only async-signal-safe dup2/fcntl are invoked between fork and exec.
                    unsafe {
                        std_cmd.pre_exec(move || {
                            if raw_fd != 3 && libc::dup2(raw_fd, 3) < 0 {
                                return Err(std::io::Error::last_os_error());
                            }
                            if libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                                return Err(std::io::Error::last_os_error());
                            }
                            Ok(())
                        });
                    }
                }

                std_cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
                let mut child = match Command::from(std_cmd).kill_on_drop(true).spawn() {
                    Ok(c) => c,
                    Err(err) => break Err(anyhow::Error::new(err).context(
                        "Failed to start gst-launch-1.0 — install the GStreamer command-line tools and the good/bad plugin sets (with VA-API or NVIDIA codecs for a GPU encoder)",
                    )),
                };
                if let Some(out) = child.stdout.take() {
                    crate::childlog::forward(out, "gst-video");
                }
                if let Some(err) = child.stderr.take() {
                    crate::childlog::forward(err, "gst-video");
                }
                ActivePipeline::Subprocess(child)
            }
        };

        let mut shape_changed = false;
        let started = std::time::Instant::now();
        let mut mode_poll = tokio::time::interval(std::time::Duration::from_secs(1));
        mode_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Stall watchdog (in-process pipeline): frames normally arrive at least every keepalive
        // (<= 50 ms) even on a still screen, so none for 3 s means the capture stream stalled
        // without an error (e.g. GNOME reconfigured its monitors under it): restart it.
        let mut stall_check = tokio::time::interval(std::time::Duration::from_secs(1));
        stall_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut wifi = retransmit.as_ref().filter(|_| !cfg.transport_usb)
            .map(|rt| WifiBudget::new(cfg.bitrate_kbps, rt.detailed_stats()));
        let mut stall_frames = 0u64;
        let mut stall_since = std::time::Instant::now();
        // Dead-screen check: keepalive repeats keep frames flowing even when the compositor has
        // stopped drawing (e.g. its GPU context was killed), so also watch for *new* frames
        // while the tablet is being used (an idle desktop legitimately sends none).
        let mut real_last = 0u64;
        let mut real_since = std::time::Instant::now();

        enum Ended {
            Shutdown,
            ModeChanged,
            Exited(anyhow::Result<()>),
        }
        let ended = loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    info!("Stopping GStreamer video pipeline on shutdown");
                    match active {
                        ActivePipeline::InProcess { pipeline, .. } => pipeline.stop(),
                        ActivePipeline::Subprocess(mut child) => {
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                        }
                    }
                    break Ended::Shutdown;
                }
                _ = wait_keyframe(&mut keyframe_rx) => {
                    // Coalesce repeated requests using the transport-specific cooldown.
                    let now = std::time::Instant::now();
                    if last_forced_idr.is_none_or(|t| now.duration_since(t) >= keyframe_min_gap) {
                        if let ActivePipeline::InProcess { ref pipeline, .. } = active {
                            pipeline.request_keyframe();
                            last_forced_idr = Some(now);
                        }
                    }
                }
                exit = async {
                    match &mut active {
                        ActivePipeline::InProcess { exit_rx, .. } => {
                            match exit_rx.await {
                                Ok(r) => r,
                                Err(_) => Err(anyhow::anyhow!("GStreamer bus watcher closed")),
                            }
                        }
                        ActivePipeline::Subprocess(child) => match child.wait().await {
                            Ok(st) if st.success() => Ok(()),
                            Ok(st) => Err(anyhow::anyhow!("gst-launch-1.0 exited with {st}")),
                            Err(err) => Err(anyhow::Error::new(err)),
                        },
                    }
                } => break Ended::Exited(exit),
                _ = stall_check.tick() => {
                    if let ActivePipeline::InProcess { ref pipeline, .. } = active {
                        if let (Some(budget), Some(rt)) = (&mut wifi, &retransmit) {
                            if let Some(rate) = budget.update(rt.detailed_stats()) {
                                let limit_fps = rate <= budget.ceiling / 2;
                                pipeline.limit_frame_rate(limit_fps);
                                if cfg.encoder == EncoderBackend::Nvenc {
                                    pipeline.set_bitrate(rate);
                                }
                                info!(rate, limit_fps, "Adjusted wireless stream budget");
                            }
                        }
                        let n = pipeline.frames_seen();
                        if n != stall_frames {
                            stall_frames = n;
                            stall_since = std::time::Instant::now();
                        } else if stall_since.elapsed() >= std::time::Duration::from_secs(3)
                            && started.elapsed() >= std::time::Duration::from_secs(5)
                        {
                            warn!(frames = n, "No video frames for 3 s; restarting the capture stream");
                            if let ActivePipeline::InProcess { pipeline, .. } = active {
                                pipeline.stop();
                            }
                            break Ended::Exited(Err(anyhow::anyhow!("The screen capture stalled (no frames for 3 s)")));
                        }
                        let r = pipeline.real_frames();
                        if r != real_last {
                            real_last = r;
                            real_since = std::time::Instant::now();
                            // Drawing again after the "desktop stopped drawing" error was shown:
                            // take that message off the tablet.
                            if DEAD_SCREEN_RESTARTS.swap(0, std::sync::atomic::Ordering::Relaxed) > 1 {
                                info!("The PC's desktop is drawing again");
                                crate::state::set("streaming", "");
                            }
                        } else if real_since.elapsed() >= std::time::Duration::from_secs(12)
                            && started.elapsed() >= std::time::Duration::from_secs(15)
                            && crate::transport::input_recent(std::time::Duration::from_secs(3))
                        {
                            // One restart (a stuck screencast recovers); if the screen still
                            // doesn't change, GNOME itself stopped drawing: say so on the
                            // tablet instead of restarting in a loop.
                            if DEAD_SCREEN_RESTARTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                                warn!("The screen stopped updating while in use; restarting the capture stream");
                                if let ActivePipeline::InProcess { pipeline, .. } = active {
                                    pipeline.stop();
                                }
                                break Ended::Exited(Err(anyhow::anyhow!("The screen stopped updating while in use")));
                            }
                            warn!("The PC's desktop isn't drawing any more (graphics problem); it needs GNOME or the PC restarted");
                            crate::state::set(
                                "error",
                                "The PC's desktop stopped drawing (graphics driver problem). Restart the PC.",
                            );
                            real_since = std::time::Instant::now() + std::time::Duration::from_secs(55); // re-check in a minute
                        }
                    }
                }
                Ok(()) = reloads.recv() => {
                    // Let Hyprland finish applying the new config first.
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    output_guard.reapply_after_reload().await;
                }
                _ = mode_poll.tick(), if follow_output => {
                    let Some(m) = query_output_mode(&cfg.hyprland_output).await else { continue };
                    let (w, h, fps) = stream_geometry(m);
                    if (w, h, fps) != (cfg.width, cfg.height, cfg.refresh_hz) {
                        info!(width = w, height = h, fps, "Virtual display mode changed; restarting stream to match");
                        // Only a new size/rotation needs a fresh capture (and so a re-created
                        // display); a refresh-rate change just restarts the encoder.
                        shape_changed = (w, h) != (cfg.width, cfg.height);
                        cfg.width = w;
                        cfg.height = h;
                        cfg.refresh_hz = fps;
                        gst_args = build_gst_args(&cfg, &target);
                        match active {
                            ActivePipeline::InProcess { pipeline, .. } => pipeline.stop(),
                            ActivePipeline::Subprocess(mut child) => {
                                let _ = child.kill().await;
                                let _ = child.wait().await;
                            }
                        }
                        break Ended::ModeChanged;
                    }
                }
            }
        };
        let exit = match ended {
            Ended::Shutdown => break Ok(()),
            Ended::ModeChanged => {
                // The screen-capture stream keeps the size it was negotiated with, so after a
                // resolution / rotation change it would hand over a wrongly shaped picture
                // (portrait squeezed into landscape). Start a fresh capture at the new size.
                if lease.is_some() && shape_changed {
                    drop(lease.take());
                    recreate_virtual_output(&cfg.hyprland_output, (cfg.width, cfg.height)).await;
                    match acquire_portal_lease_or_stop(&token_profile, false, SourceType::MONITOR, &mut shutdown).await {
                        Ok(None) => break Ok(()),
                        Ok(Some(new_lease)) => {
                            if let Some((w, h)) = new_lease.size {
                                if (w as u32, h as u32) != (cfg.width, cfg.height) {
                                    warn!(want = ?(cfg.width, cfg.height), got = ?(w, h), "Screen capture size differs from the virtual display");
                                }
                            }
                            target = PipeWireTarget {
                                fd: Some(3),
                                node_id: new_lease.node_id,
                                pipewire_serial: new_lease.pipewire_serial,
                            };
                            lease = Some(new_lease);
                            gst_args = build_gst_args(&cfg, &target);
                        }
                        Err(err) => break Err(err.context("Could not restart the screen capture after a display change")),
                    }
                }
                continue; // planned restart, not a failure
            }
            Ended::Exited(status) => status,
        };
        if let Err(err) = &exit {
            if note_encoder_failure(&mut cfg, err, started.elapsed()) {
                gst_args = build_gst_args(&cfg, &target);
                if cfg.node_id_override.is_some() && lease.is_none() {
                    // GNOME's stream can't be reopened: a fresh session picks up the fallback.
                    break Err(anyhow::anyhow!("{err:#}").context(ENCODER_START_FAILED));
                }
                continue;
            }
        }
        let exit = match exit {
            Err(err) if started.elapsed() < std::time::Duration::from_secs(5)
                && cfg.encoder != EncoderBackend::Software
                && is_hw_encoder_error_text(&format!("{err:#}")) =>
            {
                Err(err.context(ENCODER_START_FAILED))
            }
            other => other,
        };

        // A stream handed over by GNOME (node id) can't be reopened once it's gone: end this
        // run so a fresh GNOME session is made (the tablet restarts it within seconds).
        if cfg.node_id_override.is_some() && lease.is_none() {
            break Err(anyhow::anyhow!("The screen stream ended ({:?}); starting a fresh one", exit));
        }
        // A pipeline that ran for a while and then died (GPU reset, PipeWire hiccup, monitor
        // re-layout) is restarted instead of silently ending the stream.
        if started.elapsed() > std::time::Duration::from_secs(10) {
            restarts = 0;
        }
        restarts += 1;
        if restarts > 5 {
            break Err(anyhow::anyhow!(
                "Video pipeline keeps failing (last exit: {:?}); giving up",
                exit
            ));
        }
        warn!(?exit, restarts, "Video pipeline exited unexpectedly; restarting in 1 s");
        if follow_output {
            // The display may have been reconfigured under us; restart with its current mode.
            if let Some(m) = query_output_mode(&cfg.hyprland_output).await {
                let (w, h, fps) = stream_geometry(m);
                cfg.width = w;
                cfg.height = h;
                cfg.refresh_hz = fps;
                gst_args = build_gst_args(&cfg, &target);
            }
        }
        tokio::select! {
            _ = shutdown.changed() => break Ok(()),
            _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
        }
    };

    drop(lease);
    output_guard.cleanup().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_monitor_geometry_works_on_desktop_without_edp() {
        let plain = "\
Monitor SLATELINK-1 (ID 0):
\t2560x1600@90.00000 at 1920x0
\tscale: 1.00

Monitor DP-1 (ID 1):
\t1920x1080@180.00000 at 0x0
\tscale: 1.00
";
        let mon = parse_primary_monitor_geometry(plain).expect("should pick DP-1");
        assert_eq!(mon.name, "DP-1");
        assert_eq!((mon.x, mon.y, mon.logical_w, mon.logical_h), (0, 0, 1920, 1080));
    }

    fn gnome_nvenc_cfg(virtual_monitor: bool) -> CaptureConfig {
        CaptureConfig {
            width: 1920,
            height: 1200,
            refresh_hz: 60,
            bitrate_kbps: 9000,
            video_port: 7420,
            target_host: "192.168.100.15".into(),
            transport_usb: false,
            encoder: EncoderBackend::Nvenc,
            compositor_gpu: GpuVendor::Nvidia,
            hyprland_output: "SLATELINK-1".into(),
            create_headless: virtual_monitor,
            monitor_position: MonitorPosition::Auto,
            monitor_scale: 1.0,
            mirror_of: None,
            tablet_output: None,
            aspect_borders: true,
            pen_only: false,
            node_id_override: Some(75),
            reset_portal_token: false,
            desktop: Desktop::Gnome,
            gpu_zero_copy: true,
            game_mode: false,
        }
    }

    #[test]
    fn gnome_gpu_zero_copy_keeps_dmabuf_first_with_system_memory_fallback() {
        let target = PipeWireTarget { fd: None, node_id: 75, pipewire_serial: None };

        let mirror_args = build_gst_args_for(&gnome_nvenc_cfg(false), &target, true);
        assert!(
            mirror_args.iter().any(|a| a == "video/x-raw(memory:DMABuf),max-framerate=0/1;video/x-raw,max-framerate=0/1"),
            "expected DMABuf-preferred caps with SystemMemory fallback, got: {mirror_args:?}"
        );

        let virtual_args = build_gst_args_for(&gnome_nvenc_cfg(true), &target, true);
        assert!(
            virtual_args.iter().any(|a| a == "video/x-raw(memory:DMABuf),width=1920,height=1200,max-framerate=60/1;video/x-raw,width=1920,height=1200,max-framerate=60/1"),
            "expected virtual DMABuf-preferred caps with SystemMemory fallback, got: {virtual_args:?}"
        );
    }
}

//! Live Hyprland state via the official IPC event socket (`.socket2.sock`):
//! - class of the focused window (for per-app pen mode), pushed instantly on `activewindow>>`
//! - monitor layout (for absolute pointer mapping), refreshed on monitor/config events.
//! Event-driven, plus a 2 s re-query of the monitor layout for changes that emit no event.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock, RwLock};

use tokio::sync::broadcast;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tracing::{debug, info, warn};

#[derive(Debug, Clone, PartialEq)]
pub struct MonitorRect {
    pub name: String,
    /// Logical (scaled) layout coordinates, as Hyprland places the cursor.
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Debug, Default, Clone)]
pub struct HyprState {
    pub active_class: String,
    pub monitors: Vec<MonitorRect>,
}

impl HyprState {
    /// Bounding box of all monitors (min x, min y, width, height).
    pub fn layout_box(&self) -> Option<(f64, f64, f64, f64)> {
        let first = self.monitors.first()?;
        let (mut x0, mut y0) = (first.x, first.y);
        let (mut x1, mut y1) = (first.x + first.w, first.y + first.h);
        for m in &self.monitors[1..] {
            x0 = x0.min(m.x);
            y0 = y0.min(m.y);
            x1 = x1.max(m.x + m.w);
            y1 = y1.max(m.y + m.h);
        }
        (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
    }

    /// Rect a tablet should map onto: a named monitor, or the whole layout for "all"/unknown.
    pub fn target_rect(&self, output: Option<&str>) -> Option<(f64, f64, f64, f64)> {
        match output {
            Some(name) if !name.eq_ignore_ascii_case("all") && !name.is_empty() => self
                .monitors
                .iter()
                .find(|m| m.name == name)
                .map(|m| (m.x, m.y, m.w, m.h))
                .or_else(|| self.layout_box()),
            _ => self.layout_box(),
        }
    }
}

pub type SharedHyprState = Arc<RwLock<HyprState>>;

static RELOADS: OnceLock<broadcast::Sender<()>> = OnceLock::new();

/// Fires every time Hyprland reloads its config (HyprMod saves, `hyprctl reload`, editing the
/// config file). A reload drops runtime rules set with `hyprctl eval`, so whoever set one
/// (virtual monitor mode, pen/touch output mapping) re-applies it on this signal.
/// One shared event-socket listener, started on first use.
pub fn config_reloads() -> broadcast::Receiver<()> {
    RELOADS
        .get_or_init(|| {
            let (tx, _) = broadcast::channel(8);
            let sender = tx.clone();
            tokio::spawn(async move {
                loop {
                    if let Some(path) = socket2_path() {
                        if let Ok(stream) = UnixStream::connect(&path).await {
                            let mut lines = BufReader::new(stream).lines();
                            while let Ok(Some(line)) = lines.next_line().await {
                                if line.starts_with("configreloaded>>") {
                                    debug!("Hyprland config reloaded");
                                    let _ = sender.send(());
                                }
                            }
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
            });
            tx
        })
        .subscribe()
}

/// Parse `hyprctl monitors -j` into logical rects (accounts for scale and 90/270 rotation).
pub fn parse_monitors_json(json: &str) -> Vec<MonitorRect> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|m| !m["disabled"].as_bool().unwrap_or(false))
        .filter_map(|m| {
            let scale = m["scale"].as_f64().unwrap_or(1.0).max(0.1);
            let (mut w, mut h) = (m["width"].as_f64()?, m["height"].as_f64()?);
            if m["transform"].as_i64().unwrap_or(0) % 2 == 1 {
                std::mem::swap(&mut w, &mut h);
            }
            Some(MonitorRect {
                name: m["name"].as_str()?.to_owned(),
                x: m["x"].as_f64()?,
                y: m["y"].as_f64()?,
                w: (w / scale).round(),
                h: (h / scale).round(),
            })
        })
        .collect()
}

/// JSON answer to a Hyprland request ("monitors", "activewindow"). Asks the request socket
/// directly (what hyprctl itself does) so the 2 s polls don't fork a process each time; falls
/// back to running hyprctl if the socket can't answer.
pub async fn query_json(what: &str) -> Option<String> {
    if let Some(r) = socket_request(&format!("j/{what}")).await {
        let t = r.trim_start();
        if t.starts_with('[') || t.starts_with('{') {
            return Some(r);
        }
    }
    let out = Command::new("hyprctl").args([what, "-j"]).output().await.ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn socket_request(cmd: &str) -> Option<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::{timeout, Duration};
    let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    let runtime = std::env::var("XDG_RUNTIME_DIR").ok()?;
    let path = PathBuf::from(runtime).join("hypr").join(sig).join(".socket.sock");
    let mut s = timeout(Duration::from_secs(1), UnixStream::connect(&path)).await.ok()?.ok()?;
    s.write_all(cmd.as_bytes()).await.ok()?;
    let mut buf = Vec::with_capacity(4096);
    timeout(Duration::from_secs(2), s.read_to_end(&mut buf)).await.ok()?.ok()?;
    String::from_utf8(buf).ok()
}

async fn refresh_monitors(state: &SharedHyprState) {
    if let Some(json) = query_json("monitors").await {
        let monitors = parse_monitors_json(&json);
        debug!(?monitors, "Refreshed Hyprland monitor layout");
        if let Ok(mut s) = state.write() {
            s.monitors = monitors;
        }
    }
}

async fn refresh_active_class(state: &SharedHyprState) {
    if let Some(json) = query_json("activewindow").await {
        let class = serde_json::from_str::<serde_json::Value>(&json)
            .ok()
            .and_then(|v| v["class"].as_str().map(str::to_owned))
            .unwrap_or_default();
        if let Ok(mut s) = state.write() {
            s.active_class = class;
        }
    }
}

fn socket2_path() -> Option<PathBuf> {
    let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    let runtime = std::env::var("XDG_RUNTIME_DIR").ok()?;
    let p = PathBuf::from(runtime).join("hypr").join(sig).join(".socket2.sock");
    p.exists().then_some(p)
}

/// Start tracking. Returns immediately with the initial state filled in; a background task
/// keeps it current until the process exits. Without Hyprland IPC it stays at its initial value.
pub async fn spawn_tracker() -> SharedHyprState {
    let state: SharedHyprState = Arc::new(RwLock::new(HyprState::default()));
    refresh_monitors(&state).await;
    refresh_active_class(&state).await;

    let Some(path) = socket2_path() else {
        warn!("Hyprland event socket not found; per-app pen mode and live layout updates disabled");
        return state;
    };
    // Some changes (e.g. a monitor moved with `hyprctl eval` / HyprMod live apply) emit no
    // event; a cheap periodic re-query keeps the layout right anyway.
    let periodic = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            refresh_monitors(&periodic).await;
        }
    });
    let bg = state.clone();
    tokio::spawn(async move {
        loop {
            match UnixStream::connect(&path).await {
                Ok(stream) => {
                    info!("Listening to Hyprland events for focused app / monitor layout");
                    let mut lines = BufReader::new(stream).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let Some((event, data)) = line.split_once(">>") else { continue };
                        match event {
                            "activewindow" => {
                                let class = data.split(',').next().unwrap_or("").to_owned();
                                if let Ok(mut s) = bg.write() {
                                    s.active_class = class;
                                }
                            }
                            "monitoradded" | "monitoraddedv2" | "monitorremoved"
                            | "monitorremovedv2" | "configreloaded" => refresh_monitors(&bg).await,
                            _ => {}
                        }
                    }
                    warn!("Hyprland event socket closed; reconnecting");
                }
                Err(err) => debug!(?err, "Hyprland event socket connect failed"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            refresh_monitors(&bg).await;
        }
    });
    state
}

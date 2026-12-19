//! This device's active monitors in its own logical layout coordinates (the space the cursor
//! moves in, and the one the input-capture portal's zones use).

use std::collections::HashMap;

use anyhow::{Context, Result};
use zbus::{Connection, OwnedVariant as OwnedValue};

use super::layout::Rect;
use crate::capture::{detect_desktop, Desktop};

type MonitorSpec = (String, String, String, String);
type Mode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
type Monitor = (MonitorSpec, Vec<Mode>, HashMap<String, OwnedValue>);
type LogicalMonitor = (i32, i32, f64, u32, bool, Vec<MonitorSpec>, HashMap<String, OwnedValue>);

pub async fn local_monitors() -> Result<Vec<Rect>> {
    match detect_desktop() {
        Desktop::Hyprland => hyprland_monitors().await,
        _ => gnome_monitors().await,
    }
}

async fn hyprland_monitors() -> Result<Vec<Rect>> {
    let json = crate::hypr_ipc::query_json("monitors").await.context("asking Hyprland for its monitors")?;
    let rects = crate::hypr_ipc::parse_monitors_json(&json);
    Ok(rects.into_iter().map(|m| Rect::new(m.x, m.y, m.w, m.h)).collect())
}

fn mode_is_current(m: &Mode) -> bool {
    m.6.get("is-current").and_then(|v| bool::try_from(v.clone()).ok()).unwrap_or(false)
}

/// One session-bus connection for every poll (opening one per call costs an auth handshake).
static SESSION_BUS: tokio::sync::OnceCell<Connection> = tokio::sync::OnceCell::const_new();

async fn gnome_monitors() -> Result<Vec<Rect>> {
    let conn = SESSION_BUS
        .get_or_try_init(|| async {
            zbus::connection::Builder::session()
                .method_timeout(std::time::Duration::from_secs(5))
                .build()
                .await
        })
        .await?;
    let msg = conn
        .call_method(
            Some("org.gnome.Mutter.DisplayConfig"),
            "/org/gnome/Mutter/DisplayConfig",
            Some("org.gnome.Mutter.DisplayConfig"),
            "GetCurrentState",
            &(),
        )
        .await
        .context("GNOME DisplayConfig.GetCurrentState")?;
    let (_serial, monitors, logical, props): (u32, Vec<Monitor>, Vec<LogicalMonitor>, HashMap<String, OwnedValue>) =
        msg.body().deserialize()?;
    // 1 = logical (sizes divided by scale), 2 = physical (sizes in device pixels).
    let layout_mode = props.get("layout-mode").and_then(|v| u32::try_from(v.clone()).ok()).unwrap_or(1);
    Ok(gnome_rects(&monitors, &logical, layout_mode))
}

fn gnome_rects(monitors: &[Monitor], logical: &[LogicalMonitor], layout_mode: u32) -> Vec<Rect> {
    let mut out = Vec::new();
    for (x, y, scale, transform, _primary, specs, _) in logical {
        // A logical monitor's size is its (first) monitor's current mode, rotated, scaled.
        let Some((w, h)) = specs.iter().find_map(|spec| {
            let (_, modes, _) = monitors.iter().find(|(s, _, _)| s.0 == spec.0)?;
            let cur = modes.iter().find(|m| mode_is_current(m))?;
            Some(if transform & 1 != 0 { (cur.2, cur.1) } else { (cur.1, cur.2) })
        }) else {
            continue;
        };
        let div = if layout_mode == 2 { 1.0 } else { scale.max(0.1) };
        out.push(Rect::new(*x as f64, *y as f64, (w as f64 / div).round(), (h as f64 / div).round()));
    }
    out
}

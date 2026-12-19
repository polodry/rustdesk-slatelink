//! Sharing side: capture this device's mouse and keyboard once the pointer pushes against an
//! edge that borders another device, through the desktop's input-capture portal (GNOME and
//! Hyprland both implement it). Captured events arrive over libei; nothing reaches local apps
//! until the capture is released.

use std::num::NonZeroU32;
use std::os::unix::net::UnixStream;

use anyhow::{anyhow, Context, Result};
use ashpd::desktop::input_capture::{
    ActivatedBarrier, Barrier, Capabilities, CreateSessionOptions, InputCapture, ReleaseOptions, StartOptions,
};
use ashpd::desktop::PersistMode;
use futures_util::StreamExt;
use reis::ei;
use reis::event::{DeviceCapability, EiEvent};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::layout::Rect;

/// One pointer barrier: portal id (non-zero) and x1,y1,x2,y2 in local logical coordinates.
pub type BarrierSpec = (u32, (i32, i32, i32, i32));

#[derive(Debug)]
pub enum CaptureCmd {
    /// The barriers to arm (empty: nothing to capture, the session is closed).
    SetBarriers(Vec<BarrierSpec>),
    /// Give input back to this device, optionally placing the cursor (local coordinates).
    /// `activation`: the capture this is meant for (None = whichever is current); a release
    /// meant for an earlier capture is ignored instead of ending a newer one.
    Release { pos: Option<(f64, f64)>, activation: Option<u32> },
    /// Input keeps arriving although we released: close and re-open the session, which
    /// ungrabs for sure.
    Reset,
}

#[derive(Debug)]
pub enum CaptureEvent {
    /// Armed: barriers set and capture enabled. `failed` = barrier ids the compositor refused.
    Ready { zones: Vec<Rect>, failed: Vec<u32> },
    /// The portal can't be used (reason for the control center).
    Unavailable(String),
    /// The pointer hit barrier `barrier` at `pos` (local coordinates): input is now ours.
    Activated { pos: Option<(f64, f64)>, barrier: Option<u32>, activation: Option<u32> },
    /// Capture ended (released by us, or by the compositor).
    Deactivated,
    /// Relative pointer motion, logical px (already accelerated by the compositor).
    Motion { dx: f64, dy: f64 },
    Button { code: u16, down: bool },
    Key { code: u16, down: bool },
    /// Hi-res wheel units (120 per notch); positive v = up, positive h = right.
    Scroll { v: i32, h: i32 },
    /// New portal permission token to save (GNOME remembers the grant with it).
    RestoreToken(String),
}

enum Exit {
    /// Barriers or screens changed: start a new session right away.
    Rebuild,
    /// The compositor disabled the session: start a new one (backing off if it keeps happening).
    Disabled,
    /// The user refused the permission prompt: don't ask again until the barriers change.
    Refused,
    /// The screens are changing (or don't match the barriers yet): try again shortly. Arming
    /// barriers mid-change crashes GNOME 51.1's shell (its AddBarrier dereferences an unset
    /// error when it momentarily has no logical monitors).
    Unsettled,
    /// Command channel closed: the daemon is shutting down.
    Stop,
}

/// Start the capture task. It stays idle (no portal session) until it gets barriers.
pub fn spawn(restore_token: Option<String>) -> (mpsc::Sender<CaptureCmd>, mpsc::Receiver<CaptureEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (ev_tx, ev_rx) = mpsc::channel(1024);
    // libei's event stream isn't Send: run the portal session on its own single-threaded
    // runtime (one thread; the events it produces go out through the channel).
    std::thread::Builder::new()
        .name("slatelink-capture".into())
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt.block_on(task(cmd_rx, ev_tx, restore_token)),
                Err(e) => warn!("Input capture thread failed to start: {e}"),
            }
        })
        .expect("spawning the capture thread");
    (cmd_tx, ev_rx)
}

/// Wait for new barriers (or shutdown) for up to `wait` (None: until barriers arrive).
/// Returns false on shutdown.
async fn wait_for_barriers(
    cmd_rx: &mut mpsc::Receiver<CaptureCmd>,
    barriers: &mut Vec<BarrierSpec>,
    wait: Option<std::time::Duration>,
) -> bool {
    let deadline = tokio::time::sleep(wait.unwrap_or(std::time::Duration::from_secs(u32::MAX as u64)));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline, if wait.is_some() => return true,
            cmd = cmd_rx.recv() => match cmd {
                Some(CaptureCmd::SetBarriers(b)) => { *barriers = b; return true; }
                Some(CaptureCmd::Release { .. }) | Some(CaptureCmd::Reset) => {}
                None => return false,
            },
        }
    }
}

async fn task(mut cmd_rx: mpsc::Receiver<CaptureCmd>, ev_tx: mpsc::Sender<CaptureEvent>, mut token: Option<String>) {
    let mut barriers: Vec<BarrierSpec> = Vec::new();
    let mut failures = 0u32;
    loop {
        // Nothing borders another device: no session (and no permission prompt) needed.
        while barriers.is_empty() {
            if !wait_for_barriers(&mut cmd_rx, &mut barriers, None).await {
                return;
            }
        }
        let started = std::time::Instant::now();
        let outcome = run_session(&mut barriers, &mut cmd_rx, &ev_tx, &mut token).await;
        let _ = ev_tx.send(CaptureEvent::Deactivated).await;
        match outcome {
            Ok(Exit::Stop) => return,
            Ok(Exit::Refused) => {
                let _ = ev_tx
                    .send(CaptureEvent::Unavailable(
                        "permission to capture input was refused (change the arrangement or turn sharing off and on to ask again)".into(),
                    ))
                    .await;
                if !wait_for_barriers(&mut cmd_rx, &mut barriers, None).await {
                    return;
                }
                failures = 0;
            }
            // New barriers or screens: re-arm at once.
            Ok(Exit::Rebuild) => failures = 0,
            // Screens mid-change: give them a second (new barriers cut the wait short).
            Ok(Exit::Unsettled) => {
                if !wait_for_barriers(&mut cmd_rx, &mut barriers, Some(std::time::Duration::from_secs(1))).await {
                    return;
                }
            }
            // Disabled after running a while: re-arm at once too.
            Ok(Exit::Disabled) if started.elapsed() > std::time::Duration::from_secs(5) => failures = 0,
            // Disabled right after arming (screen locked, capture blocked...), or an error:
            // back off.
            Ok(Exit::Disabled) | Err(_) => {
                if let Err(err) = &outcome {
                    warn!("Input capture unavailable: {err:#}");
                    let _ = ev_tx.send(CaptureEvent::Unavailable(format!("{err:#}"))).await;
                }
                failures += 1;
                let wait = std::time::Duration::from_secs((1u64 << failures.min(6)).min(60));
                if !wait_for_barriers(&mut cmd_rx, &mut barriers, Some(wait)).await {
                    return;
                }
            }
        }
    }
}

async fn run_session(
    barriers: &mut Vec<BarrierSpec>,
    cmd_rx: &mut mpsc::Receiver<CaptureCmd>,
    ev_tx: &mpsc::Sender<CaptureEvent>,
    token: &mut Option<String>,
) -> Result<Exit> {
    let ic = InputCapture::new().await.context("input-capture portal not available")?;
    let caps = Capabilities::KEYBOARD | Capabilities::POINTER;
    // Version 2 (GNOME 47+): explicit start with a restore token, so the grant is remembered.
    let (session, v2) = match ic.create_session2(Default::default()).await {
        Ok(s) => (s, true),
        Err(ashpd::Error::RequiresVersion(_, _)) => {
            (ic.create_session(None, CreateSessionOptions::default().set_capabilities(caps)).await?.0, false)
        }
        Err(e) => return Err(e.into()),
    };
    // From here on the session is closed whatever happens.
    let result = async {
        if v2 {
            let opts = StartOptions::default()
                .set_capabilities(caps)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token.clone());
            let resp = match ic.start(&session, None, opts).await?.response() {
                Ok(r) => r,
                Err(ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)) => return Ok(Exit::Refused),
                Err(e) => return Err(anyhow!(e).context("starting input capture")),
            };
            if let Some(t) = resp.restore_token() {
                if token.as_deref() != Some(t) {
                    *token = Some(t.to_owned());
                    let _ = ev_tx.send(CaptureEvent::RestoreToken(t.to_owned())).await;
                }
            }
        }
        armed(&ic, &session, barriers, cmd_rx, ev_tx).await
    }
    .await;
    let _ = session.close().await;
    result
}

async fn armed(
    ic: &InputCapture,
    session: &ashpd::desktop::Session<InputCapture>,
    barriers: &mut Vec<BarrierSpec>,
    cmd_rx: &mut mpsc::Receiver<CaptureCmd>,
    ev_tx: &mpsc::Sender<CaptureEvent>,
) -> Result<Exit> {
    let fd = ic.connect_to_eis(session, Default::default()).await.context("connecting to libei")?;
    // Only arm barriers on screens that exist and have stopped changing, and only barriers that
    // lie exactly on one of their edges: GNOME 51.1's shell crashes in AddBarrier when it is
    // handed barriers while its monitors are being reconfigured (e.g. game mode swapping the
    // tablet's display), and Hyprland's portal dies on barriers that aren't full screen edges.
    let zones = ic.zones(session, Default::default()).await?.response()?;
    let zone_rects = zone_rects_of(&zones);
    if zone_rects.is_empty() {
        return Ok(Exit::Unsettled);
    }
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    let again = ic.zones(session, Default::default()).await?.response()?;
    if again.zone_set() != zones.zone_set() || zone_rects_of(&again) != zone_rects {
        return Ok(Exit::Unsettled);
    }
    // Our screen sizes come from DisplayConfig (logical size rounded); the portal's zones may
    // round fractional scales differently by a pixel: snap such barriers onto the real edge.
    let list: Vec<Barrier> = barriers
        .iter()
        .filter_map(|(id, line)| snap_to_zone_edge(line, &zone_rects).map(|l| (*id, l)))
        .filter(|(_, line)| on_zone_edge(line, &zone_rects))
        .filter_map(|(id, pos)| NonZeroU32::new(id).map(|id| Barrier::new(id, pos)))
        .collect();
    if list.len() < barriers.len() {
        info!(kept = list.len(), wanted = barriers.len(), ?zone_rects, "Some edges don't match the screens yet; waiting");
    }
    if list.is_empty() {
        return Ok(Exit::Unsettled);
    }
    let resp = ic
        .set_pointer_barriers(session, &list, zones.zone_set(), Default::default())
        .await?
        .response()?;
    let failed: Vec<u32> = resp.failed_barriers().iter().map(|b| b.get()).collect();
    if !failed.is_empty() {
        warn!(?failed, ?zone_rects, "The compositor refused some edge barriers");
    }

    // Listen for everything BEFORE enabling: once enabled, a pointer already pushing against
    // an edge is captured at once, and missing that activation would leave input captured
    // with nowhere to go.
    let mut activated = ic.receive_activated().await?;
    let mut deactivated = ic.receive_deactivated().await?;
    let mut disabled = ic.receive_disabled().await?;
    let mut zones_changed = ic.receive_zones_changed().await?;
    let context = ei::Context::new(UnixStream::from(fd)).context("libei socket")?;
    let (_conn, mut events) = context
        .handshake_tokio("slatelink-kvm", ei::handshake::ContextType::Receiver)
        .await
        .map_err(|e| anyhow!("libei handshake failed: {e:?}"))?;

    ic.enable(session, Default::default()).await?;
    info!(barriers = list.len(), zones = zone_rects.len(), "Input capture armed at the shared screen edges");
    let _ = ev_tx.send(CaptureEvent::Ready { zones: zone_rects, failed }).await;

    let mut activation: Option<u32> = None;
    let mut smooth = (0.0f64, 0.0f64); // touchpad scroll remainder (hi-res units)
    loop {
        tokio::select! {
            Some(a) = activated.next() => {
                activation = a.activation_id();
                let pos = a.cursor_position().map(|(x, y)| (x as f64, y as f64));
                let barrier = match a.barrier_id() {
                    Some(ActivatedBarrier::Barrier(id)) => Some(id.get()),
                    _ => None,
                };
                smooth = (0.0, 0.0);
                let _ = ev_tx.send(CaptureEvent::Activated { pos, barrier, activation }).await;
            }
            Some(d) = deactivated.next() => {
                // A late Deactivated for an earlier activation must not end the current one
                // (the daemon would stop forwarding while the compositor still captures input).
                if matches!((d.activation_id(), activation), (Some(old), Some(cur)) if old != cur) {
                    debug!(old = ?d.activation_id(), current = ?activation, "Ignoring a stale capture deactivation");
                    continue;
                }
                activation = None;
                let _ = ev_tx.send(CaptureEvent::Deactivated).await;
            }
            Some(_) = disabled.next() => {
                info!("Input capture was disabled by the compositor; re-arming");
                let _ = ev_tx.send(CaptureEvent::Deactivated).await;
                return Ok(Exit::Disabled);
            }
            Some(_) = zones_changed.next() => {
                info!("Screens changed; re-arming input capture once they settle");
                let _ = ev_tx.send(CaptureEvent::Deactivated).await;
                return Ok(Exit::Unsettled);
            }
            ev = events.next() => {
                let ev = match ev {
                    None => return Err(anyhow!("libei connection closed")),
                    Some(Err(e)) => return Err(anyhow!("libei error: {e:?}")),
                    Some(Ok(ev)) => ev,
                };
                let out = match ev {
                    EiEvent::SeatAdded(s) => {
                        s.seat.bind_capabilities(
                            DeviceCapability::Pointer
                                | DeviceCapability::PointerAbsolute
                                | DeviceCapability::Keyboard
                                | DeviceCapability::Scroll
                                | DeviceCapability::Button,
                        );
                        let _ = context.flush();
                        None
                    }
                    EiEvent::Disconnected(_) => return Err(anyhow!("libei disconnected")),
                    EiEvent::PointerMotion(m) => Some(CaptureEvent::Motion { dx: m.dx as f64, dy: m.dy as f64 }),
                    EiEvent::Button(b) => Some(CaptureEvent::Button {
                        code: b.button as u16,
                        down: b.state == ei::button::ButtonState::Press,
                    }),
                    EiEvent::KeyboardKey(k) => Some(CaptureEvent::Key {
                        code: k.key as u16,
                        down: k.state == ei::keyboard::KeyState::Press,
                    }),
                    EiEvent::ScrollDiscrete(s) => {
                        smooth = (0.0, 0.0);
                        Some(CaptureEvent::Scroll { v: -s.discrete_dy, h: s.discrete_dx })
                    }
                    EiEvent::ScrollDelta(s) => {
                        // Smooth (touchpad) scrolling in logical px: ~15 px per notch.
                        smooth.0 += -(s.dy as f64) * 8.0;
                        smooth.1 += s.dx as f64 * 8.0;
                        let (v, h) = (smooth.0.trunc() as i32, smooth.1.trunc() as i32);
                        smooth.0 -= v as f64;
                        smooth.1 -= h as f64;
                        (v != 0 || h != 0).then_some(CaptureEvent::Scroll { v, h })
                    }
                    _ => None,
                };
                if let Some(out) = out {
                    if ev_tx.send(out).await.is_err() {
                        return Ok(Exit::Stop);
                    }
                }
            }
            cmd = cmd_rx.recv() => match cmd {
                None => return Ok(Exit::Stop),
                Some(CaptureCmd::SetBarriers(b)) => {
                    if b != *barriers {
                        *barriers = b;
                        let _ = ev_tx.send(CaptureEvent::Deactivated).await;
                        return Ok(Exit::Rebuild);
                    }
                }
                Some(CaptureCmd::Reset) => {
                    info!("Re-opening the input capture session to make sure input is released");
                    let _ = ev_tx.send(CaptureEvent::Deactivated).await;
                    return Ok(Exit::Rebuild);
                }
                Some(CaptureCmd::Release { pos, activation: meant_for }) => {
                    if meant_for.is_some() && meant_for != activation {
                        continue; // for a capture that already ended; don't end the new one
                    }
                    let opts = ReleaseOptions::default().set_activation_id(activation).set_cursor_position(pos);
                    if let Err(e) = ic.release(session, opts).await {
                        // A release that didn't work: re-open the session (that ungrabs).
                        warn!("Releasing input capture failed ({e}); re-opening the session");
                        let _ = ev_tx.send(CaptureEvent::Deactivated).await;
                        return Ok(Exit::Rebuild);
                    }
                    activation = None;
                }
            },
        }
    }
}

fn zone_rects_of(zones: &ashpd::desktop::input_capture::Zones) -> Vec<Rect> {
    zones
        .regions()
        .iter()
        .map(|r| Rect::new(r.x_offset() as f64, r.y_offset() as f64, r.width() as f64, r.height() as f64))
        .collect()
}

/// The whole edge of the zone this barrier is meant for, if it's within 2 px of one.
fn snap_to_zone_edge(line: &(i32, i32, i32, i32), zones: &[Rect]) -> Option<(i32, i32, i32, i32)> {
    let &(x1, y1, x2, y2) = line;
    let near = |a: i32, b: i32| (a - b).abs() <= 2;
    for z in zones {
        let (zx, zy, zw, zh) = (z.x.round() as i32, z.y.round() as i32, z.w.round() as i32, z.h.round() as i32);
        if x1 == x2 {
            for ex in [zx, zx + zw] {
                if near(x1, ex) && near(y1, zy) && near(y2, zy + zh - 1) {
                    return Some((ex, zy, ex, zy + zh - 1));
                }
            }
        } else if y1 == y2 {
            for ey in [zy, zy + zh] {
                if near(y1, ey) && near(x1, zx) && near(x2, zx + zw - 1) {
                    return Some((zx, ey, zx + zw - 1, ey));
                }
            }
        }
    }
    None
}

/// The barrier covers one zone's entire outer edge, and no other zone touches that line.
fn on_zone_edge(line: &(i32, i32, i32, i32), zones: &[Rect]) -> bool {
    let &(x1, y1, x2, y2) = line;
    let full_edge = |z: &Rect| {
        let (zx, zy, zw, zh) = (z.x as i32, z.y as i32, z.w as i32, z.h as i32);
        if x1 == x2 {
            (x1 == zx || x1 == zx + zw) && y1 == zy && y2 == zy + zh - 1
        } else if y1 == y2 {
            (y1 == zy || y1 == zy + zh) && x1 == zx && x2 == zx + zw - 1
        } else {
            false
        }
    };
    let touches = |z: &Rect| {
        let (zx, zy, zw, zh) = (z.x as i32, z.y as i32, z.w as i32, z.h as i32);
        if x1 == x2 {
            (x1 == zx || x1 == zx + zw) && y1 < zy + zh && y2 >= zy
        } else {
            (y1 == zy || y1 == zy + zh) && x1 < zx + zw && x2 >= zx
        }
    };
    zones.iter().filter(|z| full_edge(z)).count() == 1 && zones.iter().filter(|z| touches(z)).count() == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn barrier_must_be_a_whole_unshared_zone_edge() {
        let zones = [Rect::new(0.0, 0.0, 1920.0, 1200.0), Rect::new(1920.0, 0.0, 1280.0, 800.0)];
        assert!(on_zone_edge(&(0, 0, 0, 1199), &zones)); // left edge of the first screen
        assert!(on_zone_edge(&(3200, 0, 3200, 799), &zones)); // right edge of the second
        assert!(on_zone_edge(&(0, 1200, 1919, 1200), &zones)); // bottom of the first
        assert!(!on_zone_edge(&(0, 0, 0, 1000), &zones)); // partial edge
        assert!(!on_zone_edge(&(1920, 0, 1920, 1199), &zones)); // between the two screens
        assert!(!on_zone_edge(&(2560, 0, 2560, 1599), &zones)); // stale geometry
        // A pixel of rounding (fractional scale) snaps onto the real edge; far off doesn't.
        assert_eq!(snap_to_zone_edge(&(3201, 0, 3201, 798), &zones), Some((3200, 0, 3200, 799)));
        assert_eq!(snap_to_zone_edge(&(3300, 0, 3300, 799), &zones), None);
    }
}

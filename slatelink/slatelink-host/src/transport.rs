//! Tablet -> laptop input receiver (pen, touch, keyboard, mouse) over one channel:
//! - USB-C mode: TCP_NODELAY listener on 127.0.0.1:7421 (paired with `adb reverse`)
//! - Wi-Fi mode: UDP socket on 0.0.0.0:7421

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use anyhow::Result;
use bytes::{Buf, BytesMut};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::watch;
use tokio::time::sleep;
use tracing::{debug, info, warn};

use crate::capture::apply_tablet_output_mapping;
use crate::protocol::{
    GamepadPacket, InputMessage, KEY_STATE_DOWN, PenPacket, SequenceGuard, MAX_GAMEPADS, MSG_KEY,
    MSG_KEYFRAME_REQ, MSG_MOUSE, MSG_PEN, MSG_TOUCH, PACKET_MAGIC, PACKET_SIZE,
};
use crate::uinput_extra::{VirtualGamepad, VirtualKeyboard, VirtualMouse, VirtualTouchscreen, KEY_STALE};
use crate::mutter::{MutterInput, MutterSession};
use crate::uinput_pen::{PenButtonConfig, PenRouting, StylusCalibration, VirtualSPen};

/// The tablet app re-sends pen/touch state every ~150 ms while a pen is near or a finger is
/// down, so 600 ms of silence means the link stalled: lift everything instead of leaving a
/// stroke or touch stuck down.
const WATCHDOG_TIMEOUT: Duration = Duration::from_millis(600);
/// How often held devices are checked for having gone silent.
const TICK: Duration = Duration::from_millis(200);

/// The tablet re-sends a controller's state every 100 ms while anything is held / tilted; this
/// long without it means the link stalled: centre the controller rather than keep e.g. the
/// accelerator floored.
const GAMEPAD_STALE: Duration = Duration::from_millis(500);

/// Which tablet input kinds are forwarded to the desktop.
#[derive(Debug, Clone, Copy)]
pub struct InputFeatures {
    pub touch: bool,
    pub keyboard: bool,
    pub mouse: bool,
    pub gamepad: bool,
}

impl Default for InputFeatures {
    fn default() -> Self {
        Self { touch: true, keyboard: true, mouse: true, gamepad: true }
    }
}

/// Virtual controllers, created when a controller first sends input (no phantom pads) and kept
/// across link drops so games don't see the controller vanish; removed when unplugged on the
/// tablet or when the session ends.
#[derive(Default)]
struct Gamepads {
    pads: [Option<(VirtualGamepad, Instant)>; MAX_GAMEPADS as usize],
    /// Creating a virtual pad failed (no /dev/uinput access): controllers are ignored instead
    /// of the error ending the whole input receiver.
    unavailable: bool,
}

impl Gamepads {
    fn handle(&mut self, g: &GamepadPacket) -> Result<()> {
        let slot = &mut self.pads[g.pad as usize];
        if g.disconnect {
            if let Some((mut pad, _)) = slot.take() {
                pad.neutral()?;
                info!(pad = g.pad + 1, "Game controller disconnected on the tablet");
            }
            return Ok(());
        }
        if slot.is_none() {
            if self.unavailable {
                return Ok(());
            }
            match VirtualGamepad::create() {
                Ok(pad) => *slot = Some((pad, Instant::now())),
                Err(e) => {
                    warn!("Game controllers disabled: can't create a virtual pad ({e:#})");
                    self.unavailable = true;
                    return Ok(());
                }
            }
            info!(pad = g.pad + 1, "Game controller connected (virtual Xbox Series pad)");
        }
        if let Some((pad, seen)) = slot.as_mut() {
            *seen = Instant::now();
            pad.update(g)?;
        }
        Ok(())
    }

    /// Centre controllers whose held state stopped being refreshed.
    fn has_active(&self) -> bool {
        self.pads.iter().flatten().any(|(pad, _)| !pad.is_neutral())
    }

    fn expire_stale(&mut self) -> Result<()> {
        for (pad, seen) in self.pads.iter_mut().flatten() {
            if !pad.is_neutral() && seen.elapsed() > GAMEPAD_STALE {
                pad.neutral()?;
            }
        }
        Ok(())
    }

    fn neutral_all(&mut self) -> Result<()> {
        for (pad, _) in self.pads.iter_mut().flatten() {
            pad.neutral()?;
        }
        Ok(())
    }
}

/// Everything needed to build the virtual devices.
#[derive(Debug, Clone)]
pub struct InputSetup {
    pub calibration: StylusCalibration,
    pub buttons: PenButtonConfig,
    pub routing: PenRouting,
    pub features: InputFeatures,
    pub tablet_output: Option<String>,
    /// GNOME session without a seat: input goes through Mutter's remote-desktop API instead of
    /// uinput devices (which that session never reads). Game controllers stay on uinput.
    pub remote: Option<std::sync::Arc<MutterSession>>,
    /// Signals the active video pipeline to emit an immediate keyframe on packet loss/reset.
    pub keyframe_tx: Option<watch::Sender<u64>>,
    /// Short-term video packet cache; NACKs from the tablet are answered from here.
    pub retransmit: Option<std::sync::Arc<crate::retransmit::RtpRetransmit>>,
    /// PC-audio RTP relay/cache; audio NACKs from the tablet are answered from here.
    pub audio_retransmit: Option<std::sync::Arc<crate::retransmit::AudioRelay>>,
}

/// Extract all valid 24-byte frames (any known message type) from a TCP byte buffer without
/// losing partial tails. Resynchronizes if garbage appears before a valid header.
pub fn drain_input_messages(buf: &mut BytesMut) -> Vec<InputMessage> {
    let mut out = Vec::new();
    while buf.len() >= PACKET_SIZE {
        if buf[0] != PACKET_MAGIC[0] || !InputMessage::is_known_type(buf[1]) {
            match buf[1..].iter().position(|&b| b == PACKET_MAGIC[0]) {
                Some(pos) => buf.advance(pos + 1),
                None => {
                    let drop_len = buf.len().saturating_sub(1);
                    buf.advance(drop_len);
                    break;
                }
            }
            continue;
        }
        match InputMessage::decode(&buf[..PACKET_SIZE]) {
            Ok(msg) => {
                buf.advance(PACKET_SIZE);
                out.push(msg);
            }
            Err(err) => {
                debug!(?err, "Discarding invalid input frame; advancing 1 byte to resync");
                buf.advance(1);
            }
        }
    }
    out
}

/// Pen-only view of [`drain_input_messages`] (kept for tests / older callers).
pub fn drain_pen_packets(buf: &mut BytesMut) -> Vec<PenPacket> {
    drain_input_messages(buf)
        .into_iter()
        .filter_map(|m| match m {
            InputMessage::Pen(p) => Some(p),
            _ => None,
        })
        .collect()
}

/// All virtual devices plus per-type sequence guards (UDP may reorder/duplicate).
struct InputSink {
    pen: Option<VirtualSPen>,
    remote: Option<MutterInput>,
    touch: Option<VirtualTouchscreen>,
    touchpad: Option<VirtualTouchscreen>,
    keyboard: Option<VirtualKeyboard>,
    mouse: Option<VirtualMouse>,
    gamepads: Option<Gamepads>,
    features_touch: bool,
    features_keyboard: bool,
    features_mouse: bool,
    keyframe_tx: Option<watch::Sender<u64>>,
    retransmit: Option<std::sync::Arc<crate::retransmit::RtpRetransmit>>,
    audio_retransmit: Option<std::sync::Arc<crate::retransmit::AudioRelay>>,
    guards: [SequenceGuard; 6],
    total: u64,
    inject_us: Vec<u32>,
    /// Last mouse packet, and whether this tablet refreshes held buttons (then a held button
    /// that stops being refreshed is released by the watchdog, like keys).
    last_mouse: Instant,
    mouse_refreshing: bool,
    /// Last pen / touch (screen or touchpad) packet while something may be held; cleared once
    /// that device has been released. The tablet refreshes a held pen or finger every 150 ms,
    /// so each device that goes silent is released on its own, whatever else keeps arriving.
    last_pen: Option<Instant>,
    last_touch: Option<Instant>,
}

/// When the tablet last sent pointer/touch/pen/keyboard input (for telling a dead screen from
/// an idle one: an idle desktop sends no new frames, but one being used does).
static INPUT_EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
static LAST_INPUT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// The portal cannot distinguish the tablet pointer from a local mouse. Publish
// motion before injection so the KVM edge handler can keep that gesture local.
// Only touch the per-user runtime directory, at most ten times per second.
fn note_tablet_pointer() {
    static MARK: std::sync::OnceLock<Option<std::fs::File>> = std::sync::OnceLock::new();
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = LAST_INPUT_MS.load(std::sync::atomic::Ordering::Relaxed);
    let last = LAST.load(std::sync::atomic::Ordering::Relaxed);
    if last != 0 && now.saturating_sub(last) < 100 { return; }
    LAST.store(now, std::sync::atomic::Ordering::Relaxed);
    if let Some(file) = MARK.get_or_init(|| {
        let dir = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
        std::fs::OpenOptions::new().write(true).create(true).truncate(false)
            .open(dir.join("slatelink-tablet-pointer")).ok()
    }) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

pub fn note_input() {
    let epoch = INPUT_EPOCH.get_or_init(Instant::now);
    LAST_INPUT_MS.store(epoch.elapsed().as_millis() as u64 + 1, std::sync::atomic::Ordering::Relaxed);
}

/// Input arrived within `within`.
pub fn input_recent(within: std::time::Duration) -> bool {
    let last = LAST_INPUT_MS.load(std::sync::atomic::Ordering::Relaxed);
    let Some(epoch) = INPUT_EPOCH.get() else { return false };
    last != 0 && (epoch.elapsed().as_millis() as u64 + 1).saturating_sub(last) <= within.as_millis() as u64
}

fn guard_index(kind: u8) -> usize {
    match kind {
        MSG_PEN => 0,
        MSG_TOUCH => 1,
        MSG_KEY => 2,
        MSG_MOUSE => 3,
        MSG_KEYFRAME_REQ => 4,
        _ => 5, // MSG_GAMEPAD
    }
}

impl InputSink {
    async fn create(setup: &InputSetup) -> Result<Self> {
        let remote = setup.remote.as_ref().map(|s| s.input());
        let local = remote.is_none();
        let pen = local
            .then(|| VirtualSPen::create_full(setup.calibration, setup.buttons.clone(), setup.routing.clone()))
            .transpose()?;
        let touch = (local && setup.features.touch).then(VirtualTouchscreen::create).transpose()?;
        // Both exist; the tablet picks per touch (its "Finger touch" setting), switchable live.
        let touchpad = (local && setup.features.touch).then(VirtualTouchscreen::create_touchpad).transpose()?;
        let keyboard = (local && setup.features.keyboard).then(VirtualKeyboard::create).transpose()?;
        let mouse = (local && setup.features.mouse).then(VirtualMouse::create).transpose()?;
        if !local {
            info!("Input goes through GNOME's remote-desktop interface (pen = pointer, no pressure)");
        }
        if let (true, Some(output)) = (local, setup.tablet_output.as_ref()) {
            if crate::capture::is_hyprland() {
                // Give libinput/Hyprland a moment to register the new devices before mapping
                // them (only Hyprland needs the mapping; elsewhere it's a no-op).
                sleep(Duration::from_millis(150)).await;
                apply_tablet_output_mapping(output).await;
            }
        }
        info!(
            touch = touch.is_some(),
            keyboard = keyboard.is_some(),
            mouse = mouse.is_some(),
            gamepad = setup.features.gamepad,
            pen_mode = ?setup.routing.mode,
            "Virtual input devices ready"
        );
        Ok(Self {
            pen,
            remote,
            touch,
            touchpad,
            keyboard,
            mouse,
            gamepads: setup.features.gamepad.then(Gamepads::default),
            features_touch: setup.features.touch,
            features_keyboard: setup.features.keyboard,
            features_mouse: setup.features.mouse,
            keyframe_tx: setup.keyframe_tx.clone(),
            retransmit: setup.retransmit.clone(),
            audio_retransmit: setup.audio_retransmit.clone(),
            guards: Default::default(),
            total: 0,
            inject_us: Vec::with_capacity(512),
            last_mouse: Instant::now(),
            mouse_refreshing: false,
            last_pen: None,
            last_touch: None,
        })
    }

    fn reset_sequences(&mut self) {
        for g in &mut self.guards {
            g.reset();
        }
    }

    fn handle(&mut self, msg: &InputMessage) -> Result<()> {
        // Video NACKs are control traffic: answer them from the packet cache without counting
        // them as input or letting them disturb the input sequence guards.
        match msg {
            InputMessage::Nack { base_seq, bits, .. } => {
                if let Some(rt) = self.retransmit.as_ref() {
                    rt.retransmit(*base_seq, *bits);
                }
                return Ok(());
            }
            InputMessage::AudioNack { base_seq, bits, .. } => {
                if let Some(rt) = self.audio_retransmit.as_ref() {
                    rt.retransmit(*base_seq, *bits);
                }
                return Ok(());
            }
            _ => {}
        }
        // Drops UDP duplicates (state changes are sent twice for reliability) and reordering.
        // Keyframe requests skip it: a repeat is harmless (the video loop coalesces them), and
        // the tablet restarts their numbering on every reconnect, which the guard would drop.
        if msg.kind() != MSG_KEYFRAME_REQ && !self.guards[guard_index(msg.kind())].accept(msg.sequence()) {
            return Ok(());
        }
        let t0 = Instant::now();
        // The tablet's periodic refreshes of held keys / mouse buttons are not user activity
        // (the dead-screen watchdog would take a held Shift on a still screen for a hang).
        match msg {
            InputMessage::Pen(_) => self.last_pen = Some(t0),
            InputMessage::Touch(_) => self.last_touch = Some(t0),
            _ => {}
        }
        let user_input = match msg {
            InputMessage::Pen(_) | InputMessage::Touch(_) => true,
            InputMessage::Key(k) => !(k.state == KEY_STATE_DOWN && self.key_held(k.code)),
            InputMessage::Mouse(m) => {
                let moved = m.dx != 0 || m.dy != 0 || m.wheel_v != 0 || m.wheel_h != 0;
                let current = self.mouse_buttons();
                if !moved && m.buttons != 0 && m.buttons == current {
                    self.mouse_refreshing = true;
                }
                self.last_mouse = t0;
                moved || m.buttons != current
            }
            _ => false,
        };
        if user_input {
            note_input();
            if matches!(msg, InputMessage::Touch(_) | InputMessage::Mouse(_) | InputMessage::Pen(_)) {
                note_tablet_pointer();
            }
        }
        if self.total == 0 {
            info!(kind = %(msg.kind() as char), "Receiving input from Galaxy Tab S9");
        }
        self.total += 1;
        // Avoid calling `seen.elapsed()` on every 240 Hz pen/mouse packet unless a controller is active.
        if self.total & 31 == 0 {
            if let Some(gp) = self.gamepads.as_mut() {
                if gp.has_active() {
                    gp.expire_stale()?;
                }
            }
        }
        if self.total & 7 == 0 {
            self.expire_keys()?;
        }
        let res = match msg {
            InputMessage::Pen(p) => match (self.remote.as_mut(), self.pen.as_mut()) {
                (Some(r), _) => {
                    r.pen(p);
                    Ok(())
                }
                (None, Some(pen)) => pen.emit_packet(p),
                _ => Ok(()),
            },
            InputMessage::Touch(t) if self.remote.is_some() => {
                if self.features_touch {
                    self.remote.as_mut().unwrap().touch(t);
                }
                Ok(())
            }
            InputMessage::Key(k) if self.remote.is_some() => {
                if self.features_keyboard {
                    self.remote.as_mut().unwrap().key(k);
                }
                Ok(())
            }
            InputMessage::Mouse(m) if self.remote.is_some() => {
                if self.features_mouse {
                    self.remote.as_mut().unwrap().mouse(m);
                }
                Ok(())
            }
            InputMessage::Touch(t) => {
                let (target, other) = if t.touchpad {
                    (self.touchpad.as_mut(), self.touch.as_mut())
                } else {
                    (self.touch.as_mut(), self.touchpad.as_mut())
                };
                // Mode switched mid-touch: lift the fingers left on the other device.
                if let Some(o) = other {
                    if o.any_active() {
                        o.release_all()?;
                    }
                }
                match target {
                    Some(ts) => ts.handle(t),
                    None => Ok(()),
                }
            }
            InputMessage::Key(k) => match self.keyboard.as_mut() {
                Some(kb) => kb.handle(k),
                None => Ok(()),
            },
            InputMessage::Mouse(m) => match self.mouse.as_mut() {
                Some(ms) => ms.handle(m),
                None => Ok(()),
            },
            InputMessage::Gamepad(g) => match self.gamepads.as_mut() {
                Some(gp) => gp.handle(g),
                None => Ok(()),
            },
            InputMessage::KeyframeReq { .. } => {
                if let Some(tx) = self.keyframe_tx.as_ref() {
                    tx.send_modify(|n| *n += 1);
                    debug!("Keyframe requested by tablet");
                }
                Ok(())
            }
            InputMessage::Nack { .. } | InputMessage::AudioNack { .. } => Ok(()),
        };
        let us = t0.elapsed().as_micros().min(u32::MAX as u128) as u32;
        self.inject_us.push(us);
        if self.inject_us.len() >= 500 {
            self.inject_us.sort_unstable();
            let sum: u64 = self.inject_us.iter().map(|&v| v as u64).sum();
            let avg = sum as f64 / self.inject_us.len() as f64;
            let p95 = self.inject_us[(self.inject_us.len() - 1) * 95 / 100];
            let max = self.inject_us[self.inject_us.len() - 1];
            info!(
                events = self.total,
                avg_us = format_args!("{avg:.1}"),
                p95_us = p95,
                max_us = max,
                "Input injection latency (host decode -> uinput/Mutter)"
            );
            self.inject_us.clear();
        }
        res
    }

    fn key_held(&self, code: u16) -> bool {
        match (self.remote.as_ref(), self.keyboard.as_ref()) {
            (Some(r), _) => r.key_held(code),
            (None, Some(kb)) => kb.is_held(code),
            _ => false,
        }
    }

    fn mouse_buttons(&self) -> u8 {
        match (self.remote.as_ref(), self.mouse.as_ref()) {
            (Some(r), _) => r.mouse_buttons(),
            (None, Some(ms)) => ms.buttons(),
            _ => 0,
        }
    }

    /// Release keys the tablet stopped refreshing: their key-up was lost on Wi-Fi.
    fn expire_keys(&mut self) -> Result<()> {
        let mut n = 0;
        if let Some(kb) = self.keyboard.as_mut() {
            if kb.any_held() {
                n += kb.expire_stale()?;
            }
        }
        if let Some(r) = self.remote.as_mut() {
            if r.any_key_held() {
                n += r.expire_keys();
            }
        }
        if n > 0 {
            info!(keys = n, "Released keys whose key-up was lost on the network");
        }
        Ok(())
    }

    /// Every [`TICK`], whatever arrives: release each device the tablet stopped refreshing
    /// (its release was lost, or the link stalled). Driven by a fixed interval, so a steady
    /// stream of other packets can't postpone it.
    fn on_tick(&mut self) -> Result<()> {
        let now = Instant::now();
        let stale = |t: Option<Instant>| t.is_some_and(|t| now.duration_since(t) > WATCHDOG_TIMEOUT);
        let (pen_stale, touch_stale) = (stale(self.last_pen), stale(self.last_touch));
        self.expire_keys()?;
        self.expire_mouse_buttons()?;
        if pen_stale {
            self.last_pen = None;
            if let Some(pen) = self.pen.as_mut() {
                pen.release_all()?;
            }
            if let Some(r) = self.remote.as_mut() {
                r.release_pen();
            }
        }
        if touch_stale {
            self.last_touch = None;
            if let Some(ts) = self.touch.as_mut() {
                ts.release_all()?;
            }
            if let Some(tp) = self.touchpad.as_mut() {
                tp.release_all()?;
            }
            if let Some(r) = self.remote.as_mut() {
                r.release_touches();
            }
        }
        if let Some(gp) = self.gamepads.as_mut() {
            if gp.has_active() {
                gp.expire_stale()?;
            }
        }
        Ok(())
    }

    /// A held mouse button the tablet stopped refreshing (app hung with the USB tunnel open,
    /// or its release lost): let go of it.
    fn expire_mouse_buttons(&mut self) -> Result<()> {
        if self.mouse_refreshing && self.mouse_buttons() != 0 && self.last_mouse.elapsed() > KEY_STALE {
            info!("Released mouse buttons the tablet stopped holding");
            if let Some(ms) = self.mouse.as_mut() {
                ms.release_all()?;
            }
            if let Some(r) = self.remote.as_mut() {
                r.release_buttons();
            }
        }
        Ok(())
    }

    /// Link closed or shutting down: lift pen and fingers.
    fn on_watchdog(&mut self) -> Result<()> {
        self.last_pen = None;
        self.last_touch = None;
        self.expire_keys()?;
        self.expire_mouse_buttons()?;
        if let Some(pen) = self.pen.as_mut() {
            pen.release_all()?;
        }
        if let Some(r) = self.remote.as_mut() {
            r.on_watchdog();
        }
        if let Some(ts) = self.touch.as_mut() {
            ts.release_all()?;
        }
        if let Some(tp) = self.touchpad.as_mut() {
            tp.release_all()?;
        }
        if let Some(gp) = self.gamepads.as_mut() {
            gp.expire_stale()?;
        }
        Ok(())
    }

    /// Disconnect / shutdown: release absolutely everything.
    fn release_all(&mut self) -> Result<()> {
        self.on_watchdog()?;
        if let Some(kb) = self.keyboard.as_mut() {
            kb.release_all()?;
        }
        if let Some(ms) = self.mouse.as_mut() {
            ms.release_all()?;
        }
        if let Some(gp) = self.gamepads.as_mut() {
            gp.neutral_all()?;
        }
        if let Some(r) = self.remote.as_mut() {
            r.release_all();
        }
        Ok(())
    }
}

/// TCP keepalive (idle 5 s, then 3 probes 2 s apart) so a dead peer is noticed even when
/// nothing is being sent. Best effort.
fn set_keepalive(stream: &TcpStream) {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    let set = |level: libc::c_int, opt: libc::c_int, v: libc::c_int| unsafe {
        libc::setsockopt(fd, level, opt, &v as *const _ as *const libc::c_void, std::mem::size_of::<libc::c_int>() as libc::socklen_t)
    };
    set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 5);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 2);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 3);
}

pub async fn run_input_receiver_usb(
    port: u16,
    setup: InputSetup,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let listener = TcpListener::bind(addr).await?;
    info!(%addr, "Listening for Tab S9 input over USB-C ADB reverse tunnel");

    let mut sink = InputSink::create(&setup).await?;
    let mut read_buf = BytesMut::with_capacity(8192);

    let mut next: Option<(TcpStream, SocketAddr)> = None;
    loop {
        let (mut stream, peer) = match next.take() {
            Some(c) => c,
            None => tokio::select! {
                _ = shutdown.changed() => {
                    sink.release_all()?;
                    return Ok(());
                }
                accepted = listener.accept() => accepted?,
            },
        };
        let _ = stream.set_nodelay(true); // a connection that already reset must not end input
        set_keepalive(&stream);
        sink.reset_sequences();
        read_buf.clear();
        info!(%peer, "Galaxy Tab S9 input tunnel connected");

        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    sink.release_all()?;
                    return Ok(());
                }
                // The tablet reconnected (app restarted, tunnel re-made) while this connection
                // still looks open (half-open: its end vanished without a FIN): the new one wins.
                accepted = listener.accept() => match accepted {
                    Ok(c) => {
                        warn!("New USB input connection replaces the previous one");
                        sink.release_all()?;
                        next = Some(c);
                        break;
                    }
                    // e.g. out of file descriptors: don't spin on it (this process runs boosted).
                    Err(e) => {
                        warn!("USB input accept failed: {e}");
                        sleep(Duration::from_millis(100)).await;
                    }
                },
                // `read_buf` is cancel-safe: partial bytes remain intact in `read_buf`.
                read_res = stream.read_buf(&mut read_buf) => {
                    match read_res {
                        Ok(0) => {
                            warn!("USB input client closed connection; releasing all inputs");
                            sink.release_all()?;
                            break;
                        }
                        Ok(_) => {
                            for msg in drain_input_messages(&mut read_buf) {
                                sink.handle(&msg)?;
                            }
                        }
                        Err(err) => {
                            warn!(?err, "USB input tunnel error; releasing all inputs");
                            sink.release_all()?;
                            break;
                        }
                    }
                }
                _ = tick.tick() => {
                    sink.on_tick()?;
                }
            }
        }
    }
}

pub async fn run_input_receiver_wifi(
    port: u16,
    setup: InputSetup,
    allowed_peer: Option<std::net::IpAddr>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let addr: SocketAddr = ([0, 0, 0, 0], port).into();
    let socket = UdpSocket::bind(addr).await?;
    info!(%addr, "Listening for Tab S9 input datagrams over Wi-Fi");

    let mut sink = InputSink::create(&setup).await?;
    let mut buf = [0u8; 1500];
    let mut idle_since_input = std::time::Instant::now();
    let mut warned_stranger = false;
    let mut idle_released = false;
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                sink.release_all()?;
                return Ok(());
            }
            recv_res = socket.recv_from(&mut buf) => {
                match recv_res {
                    // A datagram may carry one or several 24-byte frames.
                    Ok((_, peer)) if allowed_peer.is_some_and(|ip| ip != peer.ip()) => {
                        if !warned_stranger {
                            warn!(%peer, "Ignoring input from a device that isn't the tablet");
                            warned_stranger = true;
                        }
                    }
                    Ok((len, _peer)) if len >= PACKET_SIZE && len % PACKET_SIZE == 0 => {
                        idle_since_input = std::time::Instant::now();
                        idle_released = false;
                        for chunk in buf[..len].chunks_exact(PACKET_SIZE) {
                            if let Ok(msg) = InputMessage::decode(chunk) {
                                sink.handle(&msg)?;
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(err) => {
                        warn!(?err, "UDP recv error; releasing all inputs");
                        sink.release_all()?;
                    }
                }
            }
            _ = tick.tick() => {
                sink.on_tick()?;
                // No disconnect signal on UDP: after 30 s of total silence the app is gone,
                // so also release keys/mouse buttons that could otherwise stay stuck.
                if !idle_released && idle_since_input.elapsed() > Duration::from_secs(30) {
                    idle_released = true;
                    sink.release_all()?;
                }
            }
        }
    }
}

#[cfg(test)]
mod watchdog_tests {
    use super::*;

    fn bare_sink() -> InputSink {
        InputSink {
            pen: None,
            remote: None,
            touch: None,
            touchpad: None,
            keyboard: None,
            mouse: None,
            gamepads: None,
            features_touch: false,
            features_keyboard: false,
            features_mouse: false,
            keyframe_tx: None,
            retransmit: None,
            audio_retransmit: None,
            guards: Default::default(),
            total: 0,
            inject_us: Vec::new(),
            last_mouse: Instant::now(),
            mouse_refreshing: false,
            last_pen: None,
            last_touch: None,
        }
    }

    #[test]
    fn silent_device_expires_while_another_stays_active() {
        let mut s = bare_sink();
        let now = Instant::now();
        // The pen went quiet 700 ms ago (its lift was lost); a finger is still being refreshed.
        s.last_pen = now.checked_sub(Duration::from_millis(700));
        s.last_touch = Some(now);
        s.on_tick().unwrap();
        assert!(s.last_pen.is_none(), "silent pen released");
        assert!(s.last_touch.is_some(), "refreshed finger kept");
        // Later the finger goes quiet too.
        s.last_touch = now.checked_sub(Duration::from_millis(700));
        s.on_tick().unwrap();
        assert!(s.last_touch.is_none());
    }

    #[test]
    fn recent_devices_are_kept() {
        let mut s = bare_sink();
        s.last_pen = Some(Instant::now());
        s.last_touch = Instant::now().checked_sub(Duration::from_millis(300));
        s.on_tick().unwrap();
        assert!(s.last_pen.is_some() && s.last_touch.is_some());
    }
}

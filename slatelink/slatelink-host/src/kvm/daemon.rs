//! The device-sharing daemon (`slatelink-kvm`): one per machine.
//!
//! * Discovery: beacons on UDP 7426 so the control center can list other SlateLink machines.
//! * Pairing: SPAKE2 with a 6-digit code (see `crypto`), then every packet is encrypted.
//! * Sharing (this machine's mouse/keyboard): the input-capture portal arms barriers on the
//!   edges that border other devices. Past one, a single shared cursor moves through the
//!   arrangement; the device under it gets absolute positions, keys, buttons and scrolling.
//!   Back on this machine the capture is released with the cursor at the matching point.
//! * Receiving: paired devices drive virtual uinput devices here.
//! * Control: line-delimited JSON on `$XDG_RUNTIME_DIR/slatelink-kvm.sock` (control center).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UdpSocket, UnixListener};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use super::capture::{self, CaptureCmd, CaptureEvent};
use super::config::{KvmConfig, Peer};
use super::crypto::{self, pake_finish, pake_start, Key, Pake, PairKeys, ReplayGuard};
use super::inject::Injector;
use super::layout::{self, anchors_from_positions, place, DeviceMonitors, EdgeSegment, Layout, PlacedDevice, Rect, Side};
use super::monitors::local_monitors;
use super::touchpad::{self, Frame, TouchpadDesc, VirtualTouchpad};
use super::wire::{b64, msg_ref, unb64, Caps, Envelope, Inner, Msg, DISCOVERY_PORT, KVM_PORT, PROTO};

/// A paired device counts as online while it was heard from within this long.
const ONLINE_FOR: Duration = Duration::from_secs(6);
/// Receiving: the controlling device silent this long -> release its keys and buttons (it
/// stays the controller, so its next snapshot re-applies whatever is still held).
const CONTROL_QUIET: Duration = Duration::from_millis(1500);
/// Receiving: silent this long -> it is no longer controlling us at all.
const CONTROL_GONE: Duration = Duration::from_secs(8);
/// Controlling: the device under the cursor silent this long -> take input back.
const PEER_TIMEOUT: Duration = Duration::from_secs(5);
const PAIR_CODE_LIFETIME: Duration = Duration::from_secs(120);
const PAIR_ANSWER_TIMEOUT: Duration = Duration::from_secs(6);
const DISCOVERED_FOR: Duration = Duration::from_secs(8);
const PAIR_TRIES: u32 = 3;
/// How far inside the screen the pointer lands when it is taken back (not led back) from a device.
const HOME_INSET: f64 = 48.0;
/// Receiving: how often we tell the controlling device we're still here.
const ALIVE_EVERY: Duration = Duration::from_millis(500);
const KEY_ESC: u16 = 1;
const CTRL: [u16; 2] = [29, 97];
const ALT: [u16; 2] = [56, 100];
const SHIFT: [u16; 2] = [42, 54];

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    dir.join("slatelink-kvm.sock")
}

#[derive(Default)]
struct PeerRt {
    guard: ReplayGuard,
    /// Its packets are being rejected for clock skew (logged once).
    clock_warned: bool,
    last_seen: Option<Instant>,
    /// Decoded pair key (decoded once, not per packet).
    key: Option<Key>,
    /// The peer's run id as last seen: echoed in our packets so it can reject replays.
    their_boot: u64,
    /// Address a beacon claimed for it (unauthenticated: only probed, never trusted), and how
    /// many times it was probed without an answer.
    probe: Option<IpAddr>,
    probes: u32,
    /// Last Enter/Leave applied (sender run, counter): a late copy of an older one is ignored,
    /// but a lost first copy is still recovered by its duplicate.
    transition: (u64, u64),
    /// Last time we answered it with an immediate Info (when it needs our run id).
    info_reply: Option<Instant>,
    /// What it can do as a receiver (from its Info).
    caps: Caps,
}

struct Discovered {
    name: String,
    addr: IpAddr,
    seen: Instant,
}

/// We asked another device to pair.
struct PairOut {
    addr: IpAddr,
    /// Known once it answers (or from discovery).
    peer_id: Option<String>,
    peer_name: String,
    /// Its SPAKE2 message (fresh after every wrong code).
    their_msg: Option<Vec<u8>>,
    /// After the user typed the code: our keys and the confirmation we keep resending.
    keys: Option<PairKeys>,
    confirm: Option<Envelope>,
    /// `msg_ref` of the confirmation we're waiting on, and since when.
    confirm_ref: String,
    confirm_since: Instant,
    started: Instant,
    last_sent: Instant,
}

/// Another device asked us to pair; we show `code`.
struct PairIn {
    peer_id: String,
    peer_name: String,
    addr: IpAddr,
    code: String,
    /// Our SPAKE2 state for the current try, and the message that goes with it.
    pake: Option<Pake>,
    my_msg: Vec<u8>,
    attempts: u32,
    started: Instant,
    /// Answers to every confirmation seen (keyed by its msg_ref): a retransmitted or late
    /// copy gets the same answer and never uses up another try.
    answers: HashMap<String, Envelope>,
    done: bool,
}

enum Mode {
    Idle,
    /// Our input is captured and drives `peer`; `pos` = shared cursor in world coordinates.
    Controlling { peer: String, pos: (f64, f64), entry_local: (f64, f64), activation: Option<u32> },
}

/// Receiving: who drives our virtual devices.
struct Controller {
    peer: String,
    last: Instant,
    /// Keys/buttons released because it went quiet (its next snapshot restores them).
    quiet: bool,
    alive_sent: Option<Instant>,
}

type Reply = oneshot::Sender<Value>;

struct Daemon {
    cfg: KvmConfig,
    save_tx: std::sync::mpsc::Sender<KvmConfig>,
    sock: Arc<UdpSocket>,
    disc: Arc<UdpSocket>,
    boot: u64,
    counter: u64,
    rt: HashMap<String, PeerRt>,
    discovered: HashMap<String, Discovered>,
    pair_out: Option<PairOut>,
    pair_in: Option<PairIn>,
    pair_message: String,
    local: Vec<Rect>,
    placed: Vec<PlacedDevice>,
    segments: Vec<EdgeSegment>,
    /// Barrier ids are (generation << 8) | (index + 1): activations from an older set of
    /// barriers can't be mistaken for the current ones.
    barrier_gen: u32,
    capture_tx: Option<mpsc::Sender<CaptureCmd>>,
    capture_state: String,
    mode: Mode,
    held_keys: BTreeSet<u16>,
    held_buttons: BTreeSet<u16>,
    injector: Option<Injector>,
    controller: Option<Controller>,
    /// Input arriving while nothing is being controlled: when it started, the last release
    /// attempt, and keys held meanwhile (for the escape shortcut).
    stray_since: Option<Instant>,
    stray_last: Option<Instant>,
    stray_release: Option<Instant>,
    stray_keys: BTreeSet<u16>,
    /// Barrier lines currently armed (None = none): unchanged lines are never re-armed.
    armed: Option<Vec<(i32, i32, i32, i32)>>,
    last_notify: Option<Instant>,
    /// Incoming pairings that ended in too many wrong codes, and until when to ignore requests.
    pair_failures: u32,
    pair_lockout: Option<Instant>,
    /// Id of the latest capture activation (scopes a release of stray input to it).
    last_activation: Option<u32>,
    /// This PC's touchpad (if readable), its grab while forwarding it, and to whom.
    touchpad: Option<(PathBuf, TouchpadDesc)>,
    tp_grab: Option<touchpad::Grab>,
    tp_peer: Option<String>,
    tp_tx: mpsc::Sender<Frame>,
    /// Receiving: the virtual touchpad replaying the controller's.
    virtual_tp: Option<VirtualTouchpad>,
    /// A peer's new address waits for the 2 s tick to be saved: the save fsyncs, and it must
    /// not stall input handling per packet if a peer's address flaps.
    cfg_dirty: bool,
}

/// Writes each config it is sent, skipping ones already superseded. Ends, with everything
/// written, when the sender is dropped.
fn config_saver(rx: std::sync::mpsc::Receiver<KvmConfig>) {
    while let Ok(mut cfg) = rx.recv() {
        while let Ok(newer) = rx.try_recv() {
            cfg = newer;
        }
        if let Err(e) = cfg.save() {
            warn!("Can't save the device-sharing settings (changes are lost on restart): {e:#}");
        }
    }
}

pub async fn run() -> Result<()> {
    let cfg = KvmConfig::load_or_create()?;
    info!(id = %cfg.id, name = %cfg.name, peers = cfg.peers.len(), "SlateLink device sharing starting");

    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, KVM_PORT))
        .await
        .with_context(|| format!("UDP port {KVM_PORT} is in use (another slatelink-kvm running?)"))?;
    let disc = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT)).await?;
    disc.set_broadcast(true)?;
    set_dscp(&sock);

    let sock_path = socket_path();
    let _ = std::fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).with_context(|| format!("binding {}", sock_path.display()))?;
    let _ = std::fs::set_permissions(&sock_path, std::os::unix::fs::PermissionsExt::from_mode(0o600));
    let (req_tx, mut req_rx) = mpsc::channel::<(Value, Reply)>(32);
    tokio::spawn(control_server(listener, req_tx));
    tokio::spawn(super::cliplink::run());

    let mut capture_rx: Option<mpsc::Receiver<CaptureEvent>> = None;
    let (tp_tx, mut tp_rx) = mpsc::channel::<Frame>(512);
    let (save_tx, save_rx) = std::sync::mpsc::channel();
    let saver = std::thread::spawn(move || config_saver(save_rx));
    let mut d = Daemon {
        save_tx,
        rt: cfg
            .peers
            .iter()
            .map(|p| (p.id.clone(), PeerRt { key: p.key(), ..Default::default() }))
            .collect(),
        cfg,
        sock: Arc::new(sock),
        disc: Arc::new(disc),
        boot: u64::from_le_bytes(crypto::random_bytes::<8>()) | 1,
        counter: 0,
        discovered: HashMap::new(),
        pair_out: None,
        pair_in: None,
        pair_message: String::new(),
        local: Vec::new(),
        placed: Vec::new(),
        segments: Vec::new(),
        barrier_gen: 0,
        capture_tx: None,
        capture_state: String::new(),
        mode: Mode::Idle,
        held_keys: BTreeSet::new(),
        held_buttons: BTreeSet::new(),
        injector: None,
        controller: None,
        stray_since: None,
        stray_last: None,
        stray_release: None,
        stray_keys: BTreeSet::new(),
        armed: None,
        last_notify: None,
        pair_failures: 0,
        pair_lockout: None,
        last_activation: None,
        touchpad: touchpad::find_touchpad(),
        tp_grab: None,
        tp_peer: None,
        tp_tx,
        virtual_tp: None,
        cfg_dirty: false,
    };
    if d.cfg.share_input {
        capture_rx = Some(d.start_capture());
    } else {
        d.capture_state = "off (this PC's mouse and keyboard are not shared)".into();
    }

    // Screens: once now, then polled off the event loop (a slow D-Bus call or hyprctl run
    // must never delay forwarding the pointer).
    if let Ok(m) = local_monitors().await {
        d.local = m;
    }
    let (mon_tx, mut mon_rx) = mpsc::channel::<Vec<Rect>>(4);
    tokio::spawn(monitor_poller(d.local.clone(), mon_tx));
    // The virtual devices exist from the start: a compositor takes a moment to pick up a new
    // input device, and the first arrival must not be lost to that.
    match Injector::new(&d.local) {
        Ok(i) => d.injector = Some(i),
        Err(e) => warn!("Can't create the shared mouse/keyboard devices yet: {e:#}"),
    }
    d.relayout().await;

    let mut fast = tokio::time::interval(Duration::from_millis(100));
    fast.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut slow = tokio::time::interval(Duration::from_secs(2));
    slow.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut buf = vec![0u8; 65_536];
    let mut dbuf = vec![0u8; 4096];
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let (sock, disc) = (d.sock.clone(), d.disc.clone());

    loop {
        tokio::select! {
            r = sock.recv_from(&mut buf) => {
                if let Ok((n, from)) = r {
                    d.on_datagram(&buf[..n], from).await;
                }
            }
            r = disc.recv_from(&mut dbuf) => {
                if let Ok((n, from)) = r {
                    d.on_datagram(&dbuf[..n], from).await;
                }
            }
            Some(ev) = async { match capture_rx.as_mut() { Some(rx) => rx.recv().await, None => None } } => {
                // Coalesce motion already queued behind this event (one packet per batch).
                if let (CaptureEvent::Motion { dx, dy }, Some(rx)) = (&ev, capture_rx.as_mut()) {
                    let (mut sx, mut sy) = (*dx, *dy);
                    let mut next = None;
                    while let Ok(e) = rx.try_recv() {
                        match e {
                            CaptureEvent::Motion { dx, dy } => { sx += dx; sy += dy; }
                            other => { next = Some(other); break; }
                        }
                    }
                    d.on_capture(CaptureEvent::Motion { dx: sx, dy: sy }).await;
                    if let Some(e) = next {
                        d.on_capture(e).await;
                    }
                } else {
                    d.on_capture(ev).await;
                }
            }
            Some(m) = mon_rx.recv() => d.on_monitors(m).await,
            Some(f) = tp_rx.recv() => d.on_touchpad_frame(f).await,
            Some((req, reply)) = req_rx.recv() => {
                let out = d.on_request(req, &mut capture_rx).await;
                let _ = reply.send(out);
            }
            _ = fast.tick() => d.on_fast_tick().await,
            _ = slow.tick() => d.on_slow_tick().await,
            _ = term.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    // Leave nothing stuck anywhere.
    if let Mode::Controlling { peer, .. } = std::mem::replace(&mut d.mode, Mode::Idle) {
        d.send(&peer, Msg::Leave).await;
    }
    if let Some(inj) = d.injector.as_mut() {
        let _ = inj.release_all();
    }
    let _ = std::fs::remove_file(socket_path());
    drop(d); // ends the saver once the last change is on disk
    let _ = tokio::task::spawn_blocking(move || saver.join()).await;
    info!("SlateLink device sharing stopped");
    Ok(())
}

/// Poll this PC's screens every 2 s and report changes.
async fn monitor_poller(mut last: Vec<Rect>, tx: mpsc::Sender<Vec<Rect>>) {
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        match local_monitors().await {
            Ok(m) if !m.is_empty() && m != last => {
                last = m.clone();
                if tx.send(m).await.is_err() {
                    return;
                }
            }
            Ok(_) => {}
            Err(e) => debug!("Reading this PC's screens failed: {e:#}"),
        }
    }
}

/// Input packets get the "interactive" Wi-Fi/LAN priority (like the tablet's input).
fn set_dscp(sock: &UdpSocket) {
    use std::os::fd::AsRawFd;
    let tos: libc::c_int = 0xB8; // DSCP EF
    unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_TOS,
            &tos as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

async fn control_server(listener: UnixListener, req_tx: mpsc::Sender<(Value, Reply)>) {
    loop {
        let Ok((stream, _)) = listener.accept().await else { continue };
        let req_tx = req_tx.clone();
        tokio::spawn(async move {
            let (rd, mut wr) = stream.into_split();
            let mut lines = BufReader::new(rd).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut req: Value =
                    serde_json::from_str(&line).unwrap_or_else(|e| json!({ "cmd": "invalid", "error": e.to_string() }));
                // Resolve a typed host name here, not on the event loop.
                if req["cmd"] == "pair" && req.get("id").is_none() {
                    if let Some(host) = req["addr"].as_str().map(str::trim).map(str::to_owned) {
                        req["addr"] = json!(resolve(&host).await.map(|ip| ip.to_string()));
                    }
                }
                let (tx, rx) = oneshot::channel();
                if req_tx.send((req, tx)).await.is_err() {
                    return;
                }
                let resp = rx.await.unwrap_or_else(|_| json!({ "ok": false, "error": "daemon stopping" }));
                let mut out = serde_json::to_vec(&resp).unwrap_or_default();
                out.push(b'\n');
                if wr.write_all(&out).await.is_err() {
                    return;
                }
            }
        });
    }
}

impl Daemon {
    fn start_capture(&mut self) -> mpsc::Receiver<CaptureEvent> {
        let (tx, rx) = capture::spawn(self.cfg.restore_token.clone());
        self.capture_tx = Some(tx);
        self.capture_state = "starting".into();
        self.armed = None; // a new capture task has no barriers yet
        rx
    }

    // ------------------------------------------------------------------ arrangement

    fn online(&self, id: &str) -> bool {
        self.rt.get(id).and_then(|r| r.last_seen).is_some_and(|t| t.elapsed() < ONLINE_FOR)
    }

    fn device_list(&self) -> Vec<DeviceMonitors> {
        let mut v = vec![DeviceMonitors { id: self.cfg.id.clone(), monitors: self.local.clone() }];
        v.extend(self.cfg.peers.iter().map(|p| DeviceMonitors { id: p.id.clone(), monitors: p.monitors.clone() }));
        v
    }

    fn index_of(&self, id: &str) -> Option<usize> {
        self.placed.iter().position(|d| d.id == id)
    }

    fn me(&self) -> Option<&PlacedDevice> {
        self.placed.iter().find(|d| d.id == self.cfg.id)
    }

    /// A local position safely inside one of this PC's screens (for releasing the capture).
    fn inside_local(&self, local: (f64, f64), inset: f64) -> (f64, f64) {
        match self.me() {
            Some(me) => {
                let w = me.to_world(local.0, local.1);
                let c = layout::clamp_inset(me, w.0, w.1, inset);
                me.to_local(c.0, c.1)
            }
            None => local,
        }
    }

    /// Whether this PC will accept incoming mouse/keyboard input from `peer_id`.
    fn accepts_from(&self, peer_id: &str) -> bool {
        self.cfg.accept_input && self.cfg.peer(peer_id).is_some_and(|p| p.allow_input)
    }

    /// Whether mouse/keyboard passthrough to `peer_id` is enabled on both sides.
    fn input_enabled_for(&self, peer_id: &str) -> bool {
        self.cfg.peer(peer_id).is_some_and(|p| p.allow_input)
            && self.rt.get(peer_id).is_none_or(|r| r.caps.accept_input)
    }

    /// Release all injected inputs from whichever peer is currently controlling this PC.
    fn drop_controller(&mut self) {
        if self.controller.take().is_some() {
            if let Some(inj) = self.injector.as_mut() {
                let _ = inj.release_all();
            }
            if let Some(t) = self.virtual_tp.as_mut() {
                let _ = t.reset();
            }
        }
    }

    /// Recompute world placement and the edge barriers; re-arm capture if they changed.
    async fn relayout(&mut self) {
        self.placed = place(&self.device_list(), &self.cfg.layout);
        let raw_segments = layout::edge_segments(&self.placed, &self.cfg.id);
        let had_touching = !raw_segments.is_empty();
        self.segments = raw_segments
            .into_iter()
            .filter_map(|mut s| {
                s.contacts.retain(|c| self.input_enabled_for(&c.peer));
                (!s.contacts.is_empty()).then_some(s)
            })
            .collect();
        if let Some(tx) = self.capture_tx.clone() {
            let lines: Vec<(i32, i32, i32, i32)> =
                if self.cfg.share_input { self.segments.iter().map(|s| s.barrier).collect() } else { Vec::new() };
            // The same lines (only a contact moved, or a peer's screen size changed): the armed
            // barriers stay as they are, and so does any capture in progress.
            let unchanged = self.armed.as_ref() == Some(&lines);
            let specs: Vec<capture::BarrierSpec> = if unchanged {
                Vec::new()
            } else {
                self.barrier_gen = (self.barrier_gen % 0x00FF_FFFF) + 1;
                let gen = self.barrier_gen;
                lines.iter().enumerate().map(|(i, l)| ((gen << 8) | (i as u32 + 1), *l)).collect()
            };
            if !self.cfg.share_input {
                self.capture_state = "off (this PC's mouse and keyboard are not shared)".into();
            } else if lines.is_empty() && had_touching {
                self.capture_state = "paused (mouse and keyboard passthrough disabled)".into();
            } else if lines.is_empty() {
                self.capture_state = "idle: no paired device touches this PC's screens".into();
            } else if !unchanged {
                // New barriers on their way: "ready" again once the capture task arms them.
                self.capture_state = "starting".into();
            }
            if !unchanged {
                self.armed = Some(lines);
                let _ = tx.send(CaptureCmd::SetBarriers(specs)).await;
            }
        }
        let disabled_active = matches!(&self.mode, Mode::Controlling { peer, .. } if !self.input_enabled_for(peer));
        if disabled_active {
            self.take_back(None).await;
            return;
        }
        if let Mode::Controlling { peer, pos, .. } = &mut self.mode {
            // Keep the shared cursor on its device after a change.
            if let Some(d) = self.placed.iter().find(|d| &d.id == peer) {
                *pos = layout::clamp_to_device(d, pos.0, pos.1);
            }
        }
    }

    async fn on_monitors(&mut self, m: Vec<Rect>) {
        info!(monitors = ?m, "This PC's screens");
        self.local = m;
        if let Some(inj) = self.injector.as_mut() {
            inj.set_monitors(&self.local);
        }
        self.relayout().await;
    }

    /// New pairing: put the device right of everything that is already arranged, top-aligned.
    fn place_new_peer(&mut self, id: &str) {
        let mut boxes: BTreeMap<String, Rect> =
            self.placed.iter().filter(|d| d.id != id).map(|d| (d.id.clone(), d.bbox)).collect();
        let right = boxes.values().map(|b| b.right()).fold(f64::MIN, f64::max).max(0.0);
        let me_y = self.me().map(|d| d.bbox.y).unwrap_or(0.0);
        let size = self.cfg.peer(id).and_then(|p| layout::bbox(&p.monitors)).unwrap_or(Rect::new(0.0, 0.0, 1920.0, 1080.0));
        boxes.insert(id.to_owned(), Rect::new(right, me_y, size.w, size.h));
        self.cfg.layout = Layout { version: self.cfg.layout.next_version(now_ms()), anchors: anchors_from_positions(&boxes) };
    }

    // ------------------------------------------------------------------ sending

    async fn send_envelope(&self, env: &Envelope, to: SocketAddr) {
        if let Ok(bytes) = serde_json::to_vec(env) {
            let _ = self.sock.send_to(&bytes, to).await;
        }
    }

    fn peer_addr(&self, id: &str) -> Option<SocketAddr> {
        let ip: IpAddr = self.cfg.peer(id)?.addr.parse().ok()?;
        Some(SocketAddr::new(ip, KVM_PORT))
    }

    fn seal(&mut self, peer_id: &str, msg: Msg) -> Option<Vec<u8>> {
        let rt = self.rt.get(peer_id)?;
        let key = rt.key?;
        self.counter += 1;
        let inner = Inner { t: now_ms(), b: self.boot, s: self.counter, r: rt.their_boot, m: msg };
        let plain = serde_json::to_vec(&inner).ok()?;
        let (nonce, ct) = crypto::seal(&key, &self.cfg.id, &plain).ok()?;
        serde_json::to_vec(&Envelope::Sealed { id: self.cfg.id.clone(), n: b64(&nonce), c: b64(&ct) }).ok()
    }

    /// Encrypt and send to a paired device; state changes go twice (4 ms apart: separate
    /// datagrams, so one loss doesn't drop both; the copy is dropped as a duplicate).
    async fn send(&mut self, peer_id: &str, msg: Msg) {
        let Some(addr) = self.peer_addr(peer_id) else { return };
        self.send_to(peer_id, msg, addr).await;
    }

    async fn send_to(&mut self, peer_id: &str, msg: Msg, addr: SocketAddr) {
        let important = msg.important();
        let Some(bytes) = self.seal(peer_id, msg) else { return };
        let _ = self.sock.send_to(&bytes, addr).await;
        if important {
            let sock = self.sock.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(4)).await;
                let _ = sock.send_to(&bytes, addr).await;
            });
        }
    }

    // ------------------------------------------------------------------ receiving

    async fn on_datagram(&mut self, data: &[u8], from: SocketAddr) {
        let Ok(env) = serde_json::from_slice::<Envelope>(data) else { return };
        let ip = from.ip();
        match env {
            Envelope::Beacon { v, id, name } => {
                if v != PROTO || id == self.cfg.id {
                    return;
                }
                // Unauthenticated: bounded, so a flood can't grow the list (or the panel) forever.
                if id.len() > 64 || (self.discovered.len() >= 32 && !self.discovered.contains_key(&id)) {
                    return;
                }
                let name: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
                // Beacons aren't authenticated: a paired device "at a new address" is only
                // probed. If it really is there, its encrypted answer moves the address.
                if self.cfg.peer(&id).is_some_and(|p| p.addr != ip.to_string()) {
                    if let Some(rt) = self.rt.get_mut(&id) {
                        if rt.probe != Some(ip) {
                            rt.probe = Some(ip);
                            rt.probes = 0; // a fresh address gets its full set of probes
                        }
                    }
                }
                self.discovered.insert(id, Discovered { name, addr: ip, seen: Instant::now() });
            }
            Envelope::PairHello { v, id, name } => self.on_pair_hello(v, id, name, ip).await,
            Envelope::PairReply { id, name, msg } => self.on_pair_reply(id, name, msg, ip),
            Envelope::PairConfirm { id, msg, tag } => self.on_pair_confirm(id, msg, tag, ip).await,
            Envelope::PairResult { id, ok, tag, reason, retry, re } => self.on_pair_result(id, ok, tag, reason, retry, re, ip).await,
            Envelope::Sealed { id, n, c } => self.on_sealed(id, n, c, ip).await,
        }
    }

    async fn on_sealed(&mut self, id: String, n: String, c: String, ip: IpAddr) {
        let Some(key) = self.rt.get(&id).and_then(|r| r.key) else { return };
        let (Some(nonce), Some(ct)) = (unb64(&n), unb64(&c)) else { return };
        let Ok(nonce): Result<[u8; 24], _> = nonce.try_into() else { return };
        let Ok(plain) = crypto::open(&key, &id, &nonce, &ct) else {
            debug!(peer = %id, "Dropped a packet that failed authentication");
            return;
        };
        let Ok(inner) = serde_json::from_slice::<Inner>(&plain) else { return };
        let my_boot = self.boot;
        let rt = self.rt.entry(id.clone()).or_default();
        let now = now_ms();
        if !rt.guard.accept(inner.b, inner.s, inner.t, now) {
            if inner.t.abs_diff(now) > crypto::MAX_AGE_MS && !rt.clock_warned {
                rt.clock_warned = true;
                warn!(peer = %id, skew_s = (inner.t as i64 - now as i64) / 1000,
                    "Ignoring a paired device: its clock differs from this PC's by more than 30 s (enable time sync on both)");
            }
            return; // duplicate (redundant copy), reordered too far, replayed or stale
        }
        rt.clock_warned = false;
        let newest = rt.guard.newest;
        rt.last_seen = Some(Instant::now());
        let restarted = rt.their_boot != inner.b;
        rt.their_boot = inner.b;
        rt.probe = None;
        rt.probes = 0;
        if let Some(p) = self.cfg.peer_mut(&id) {
            if p.addr != ip.to_string() {
                info!(peer = %p.name, %ip, "Paired device has a new address");
                p.addr = ip.to_string();
                self.cfg_dirty = true;
            }
        }
        // The other side restarted (or we just learned its run id): tell it ours right away,
        // so its input is accepted here within a round trip instead of after the next 2 s Info;
        // and if we're driving it, re-announce the pointer (it lost who controls it).
        if restarted {
            if let Some(rt) = self.rt.get_mut(&id) {
                rt.info_reply = Some(Instant::now());
            }
            self.send_info(&id).await;
            // It was driving us and restarted (maybe crashed without a Leave): its old run's
            // keys and buttons must not stay pressed.
            if self.controller.as_ref().is_some_and(|c| c.peer == id) {
                if let Some(inj) = self.injector.as_mut() {
                    let _ = inj.release_all();
                }
                if let Some(t) = self.virtual_tp.as_mut() {
                    let _ = t.reset();
                }
                self.controller = None;
            }
            if let Mode::Controlling { peer, pos, .. } = &self.mode {
                if *peer == id {
                    let (peer, pos) = (peer.clone(), *pos);
                    self.reenter(&peer, pos).await;
                }
            }
        }
        // Input recorded before this daemon started (another run id) is never replayed into it.
        if inner.m.is_input() && inner.r != my_boot {
            // The sender doesn't know our run id yet: tell it (at most every 500 ms).
            let rt = self.rt.entry(id.clone()).or_default();
            if rt.info_reply.is_none_or(|t| t.elapsed() > Duration::from_millis(500)) {
                rt.info_reply = Some(Instant::now());
                self.send_info(&id).await;
            }
            return;
        }
        // A reordered older snapshot or position must not undo a newer one (an old Held would
        // press a key released since; an old Move would make the cursor twitch back).
        // Also late key/button copies: the first copy was lost and a newer one (perhaps the
        // release) already applied; re-applying the old press would stick the key. A lost press
        // is restored by the next Held snapshot (every 100 ms) instead.
        if !newest && matches!(inner.m, Msg::Held { .. } | Msg::Move { .. } | Msg::Info { .. } | Msg::Key { .. } | Msg::Button { .. }) {
            return;
        }
        // A late touchpad frame (its first copy was lost; newer frames already applied): replay
        // only its slot/finger-id changes, never its stale positions (that is a "touch jump")
        // and never its key states (BTN_TOUCH / BTN_TOOL_*): an old press applied after the
        // newer release would leave a ghost finger down.
        let msg = match inner.m {
            Msg::Touchpad { f } if !newest => {
                let f: touchpad::Frame = f.into_iter().filter(|&(t, c, _)| t == 3 && (c == 0x2f || c == 0x39)).collect();
                if f.is_empty() {
                    return;
                }
                Msg::Touchpad { f }
            }
            m => m,
        };
        // Enter/Leave: only if later than the last one applied (a late copy of an older Leave
        // must not end a newer Enter), but a duplicate still recovers a lost first copy.
        if matches!(msg, Msg::Enter { .. } | Msg::Leave) {
            let rt = self.rt.entry(id.clone()).or_default();
            let (tb, ts) = rt.transition;
            if tb == inner.b && inner.s <= ts {
                return;
            }
            rt.transition = (inner.b, inner.s);
        }
        self.on_msg(&id, msg).await;
    }

    /// Tell `peer` again that the pointer is on it (after it restarted).
    async fn reenter(&mut self, peer: &str, pos: (f64, f64)) {
        let Some(i) = self.index_of(peer) else { return };
        let l = self.placed[i].to_local(pos.0, pos.1);
        self.send(peer, Msg::Enter { x: l.0, y: l.1 }).await;
        let keys = self.held_keys.iter().copied().collect();
        let buttons = self.held_buttons.iter().copied().collect();
        self.send(peer, Msg::Held { keys, buttons }).await;
    }

    async fn on_msg(&mut self, from: &str, msg: Msg) {
        match msg {
            Msg::Info { name, monitors, layout, caps } => {
                let mut changed = false;
                let mut relayout = false;
                let prev_caps = self.rt.get(from).map(|r| r.caps).unwrap_or_default();
                let caps_changed = prev_caps != caps;
                let accept_changed = prev_caps.accept_input != caps.accept_input;
                if let Some(rt) = self.rt.get_mut(from) {
                    rt.caps = caps;
                }
                if accept_changed {
                    relayout = true;
                }
                if caps_changed {
                    self.update_grab().await;
                }
                // From the peer: a degenerate rect would break the layout maths.
                let monitors: Vec<_> = monitors.into_iter().filter(|m| m.plausible()).take(16).collect();
                let name: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
                if let Some(p) = self.cfg.peer_mut(from) {
                    if p.name != name {
                        p.name = name;
                        changed = true;
                    }
                    if p.monitors != monitors {
                        p.monitors = monitors;
                        changed = true;
                        relayout = true;
                    }
                }
                if layout.version > self.cfg.layout.version {
                    self.cfg.layout = layout;
                    changed = true;
                    relayout = true;
                }
                if changed {
                    self.save_cfg();
                }
                if relayout {
                    self.relayout().await;
                }
            }
            Msg::Unpaired => {
                info!(peer = %self.name_of(from), "Paired device removed the pairing");
                self.forget_peer(from).await;
            }
            Msg::Alive => {} // last_seen already refreshed
            Msg::Return { x, y } => {
                // The device we drive saw the pointer reach the edge back to us.
                if matches!(&self.mode, Mode::Controlling { peer, .. } if peer == from) {
                    info!(peer = %self.name_of(from), "Pointer came back");
                    self.take_back(Some((x, y))).await;
                }
            }
            Msg::Enter { x, y } => {
                if !self.accepts_from(from) {
                    debug!(from = %self.name_of(from), "Ignoring Enter: mouse/keyboard passthrough is paused");
                    if self.controller.as_ref().is_some_and(|c| c.peer == from) {
                        self.drop_controller();
                    }
                    // Tell the sender immediately so it disarms its barrier and takes its pointer back.
                    self.send_info(from).await;
                    return;
                }
                // Crossed hand-offs: both PCs sent their pointer to each other at the same moment
                // (each saw its edge first). Left alone, both would think they drive the other and
                // the pointer would ping-pong between the edges. The lower id keeps control; the
                // other yields (its Leave is ignored there, as nothing controls that side).
                if let Mode::Controlling { peer, pos, .. } = &self.mode {
                    if peer == from && self.cfg.id.as_str() < from {
                        // We keep control: say so again, in case our own Enter was the one lost
                        // (else both sides would stay "controlling" each other).
                        let (peer, pos) = (peer.clone(), *pos);
                        self.reenter(&peer, pos).await;
                        return;
                    }
                }
                if matches!(&self.mode, Mode::Controlling { peer, .. } if peer == from) {
                    info!(peer = %self.name_of(from), "Both PCs handed the pointer over at once; yielding");
                    self.take_back(None).await;
                }
                if self.injector.is_none() {
                    match Injector::new(&self.local) {
                        Ok(i) => self.injector = Some(i),
                        Err(e) => {
                            warn!("Can't create the shared mouse/keyboard devices: {e:#}");
                            return;
                        }
                    }
                }
                let switching = self.controller.as_ref().is_some_and(|c| c.peer != from);
                if switching {
                    if let Some(inj) = self.injector.as_mut() {
                        let _ = inj.release_all();
                    }
                    if let Some(t) = self.virtual_tp.as_mut() {
                        let _ = t.reset(); // the old controller's fingers
                    }
                }
                if self.controller.is_none() || switching {
                    info!(from = %self.name_of(from), "Pointer arrived from a paired device");
                }
                self.controller = Some(Controller { peer: from.to_owned(), last: Instant::now(), quiet: false, alive_sent: None });
                if let Some(inj) = self.injector.as_mut() {
                    let _ = inj.move_to(x, y);
                }
            }
            other => {
                if !self.accepts_from(from) {
                    if self.controller.as_ref().is_some_and(|c| c.peer == from) {
                        self.drop_controller();
                    }
                    return;
                }
                // Only from the device currently driving us.
                let Some(ctl) = self.controller.as_mut() else { return };
                if ctl.peer != from {
                    return;
                }
                ctl.last = Instant::now();
                ctl.quiet = false;
                let Some(inj) = self.injector.as_mut() else { return };
                let res = match other {
                    Msg::Move { x, y } => inj.move_to(x, y),
                    Msg::Button { code, down } => inj.button(code, down),
                    Msg::Key { code, down } => inj.key(code, down),
                    Msg::Scroll { v, h } => inj.scroll(v, h),
                    Msg::Held { keys, buttons } => inj.reconcile(&keys, &buttons),
                    Msg::Push { dx, dy } => inj.push(dx, dy),
                    Msg::TouchpadDesc { desc } => {
                        if self.virtual_tp.as_ref().is_none_or(|t| *t.desc() != desc) {
                            self.virtual_tp = None; // drop the old one first
                            match VirtualTouchpad::new(&desc) {
                                Ok(t) => self.virtual_tp = Some(t),
                                Err(e) => warn!("Can't create the shared touchpad: {e:#}"),
                            }
                        }
                        Ok(())
                    }
                    Msg::Touchpad { f } => match self.virtual_tp.as_mut() {
                        Some(t) => t.frame(&f),
                        None => Ok(()),
                    },
                    Msg::Leave => {
                        let r = inj.release_all();
                        if let Some(t) = self.virtual_tp.as_mut() {
                            let _ = t.reset();
                        }
                        self.controller = None;
                        r
                    }
                    _ => Ok(()),
                };
                if let Err(e) = res {
                    warn!("Injecting input failed: {e:#}");
                }
            }
        }
    }

    /// Persist the config on the saver thread: the write waits for the disk, which on this task
    /// would hold up forwarded input (long enough for the peer to let go of held keys).
    fn save_cfg(&self) {
        let _ = self.save_tx.send(self.cfg.clone());
    }

    fn name_of(&self, id: &str) -> String {
        self.cfg.peer(id).map(|p| p.name.clone()).unwrap_or_else(|| id.to_owned())
    }

    async fn forget_peer(&mut self, id: &str) {
        if matches!(&self.mode, Mode::Controlling { peer, .. } if peer == id) {
            self.take_back(None).await;
        }
        if self.controller.as_ref().is_some_and(|c| c.peer == id) {
            if let Some(inj) = self.injector.as_mut() {
                let _ = inj.release_all();
            }
            if let Some(t) = self.virtual_tp.as_mut() {
                let _ = t.reset();
            }
            self.controller = None;
        }
        self.cfg.peers.retain(|p| p.id != id);
        self.cfg.layout.anchors.remove(id);
        self.cfg.layout.version = self.cfg.layout.next_version(now_ms());
        self.rt.remove(id);
        self.save_cfg();
        self.relayout().await;
    }

    // ------------------------------------------------------------------ pairing

    async fn on_pair_hello(&mut self, v: u32, id: String, name: String, ip: IpAddr) {
        if v != PROTO || id == self.cfg.id {
            return;
        }
        let name: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
        // Each code allows PAIR_TRIES guesses; after codes are used up by wrong guesses, wait
        // (doubling, up to 5 min) before showing a new one, so the 6 digits can't be brute-forced.
        if self.pair_lockout.is_some_and(|t| Instant::now() < t) {
            debug!(%ip, "Pairing request ignored (too many wrong codes recently)");
            return;
        }
        if let Some(p) = &self.pair_in {
            let active = !p.done && p.started.elapsed() < PAIR_CODE_LIFETIME;
            if active && p.peer_id == id && p.addr == ip {
                // Retransmitted hello: same answer (the code on screen stays the same).
                let reply = Envelope::PairReply { id: self.cfg.id.clone(), name: self.cfg.name.clone(), msg: b64(&p.my_msg) };
                self.send_envelope(&reply, SocketAddr::new(ip, KVM_PORT)).await;
                return;
            }
            if active {
                return; // busy with another pairing: it can retry once that's done
            }
        }
        let code = crypto::pairing_code();
        let (pake, my_msg) = pake_start(&code, &id, &self.cfg.id, false);
        let shown = format!("{} {}", &code[..3], &code[3..]);
        info!(peer = %name, %ip, "Pairing request; showing the code");
        // Pairing requests aren't authenticated: at most one popup per 20 s.
        if self.last_notify.is_none_or(|t| t.elapsed() > Duration::from_secs(20)) {
            self.last_notify = Some(Instant::now());
            notify(
                &format!("Pair with {name}?"),
                &format!("Type this code on {name}: {shown}\n(Ignore this if you didn't start pairing.)"),
            );
        }
        let reply = Envelope::PairReply { id: self.cfg.id.clone(), name: self.cfg.name.clone(), msg: b64(&my_msg) };
        self.pair_in = Some(PairIn {
            peer_id: id,
            peer_name: name,
            addr: ip,
            code,
            pake: Some(pake),
            my_msg,
            attempts: 0,
            started: Instant::now(),
            answers: HashMap::new(),
            done: false,
        });
        self.send_envelope(&reply, SocketAddr::new(ip, KVM_PORT)).await;
    }

    fn on_pair_reply(&mut self, id: String, name: String, msg: String, ip: IpAddr) {
        let Some(out) = self.pair_out.as_mut() else { return };
        if out.addr != ip || out.peer_id.as_ref().is_some_and(|p| p != &id) || out.their_msg.is_some() {
            return;
        }
        let Some(their_msg) = unb64(&msg) else { return };
        let name: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
        out.peer_id = Some(id);
        out.peer_name = name.clone();
        out.their_msg = Some(their_msg);
        self.pair_message = format!("Type the code shown on {name}");
    }

    async fn on_pair_confirm(&mut self, id: String, msg: String, tag: String, ip: IpAddr) {
        let my_id = self.cfg.id.clone();
        let Some(p) = self.pair_in.as_mut() else { return };
        if p.peer_id != id || p.addr != ip {
            return;
        }
        let re = msg_ref(&msg);
        if let Some(answer) = p.answers.get(&re) {
            let answer = answer.clone();
            self.send_envelope(&answer, SocketAddr::new(ip, KVM_PORT)).await; // retransmit/late copy
            return;
        }
        if p.done {
            return;
        }
        // Check the packet before spending this try's exchange on it.
        let (Some(their_msg), Some(tag_bytes)) = (unb64(&msg), unb64(&tag)) else { return };
        let Some(pake) = p.pake.take() else { return };
        let keys = pake_finish(pake, &their_msg, &id, &my_id).ok().filter(|k| k.verify_initiator(&tag_bytes));
        let answer = if let Some(keys) = keys {
            let name = p.peer_name.clone();
            let answer = Envelope::PairResult {
                id: my_id.clone(),
                ok: true,
                tag: Some(b64(&keys.responder_tag())),
                reason: None,
                retry: None,
                re: re.clone(),
            };
            p.done = true;
            p.answers.insert(re, answer.clone());
            self.pair_failures = 0;
            self.pair_lockout = None;
            self.add_peer(&id, &name, ip, &keys.session).await;
            notify("Paired", &format!("{name} can now share its mouse and keyboard with this PC."));
            answer
        } else {
            p.attempts += 1;
            let left = PAIR_TRIES.saturating_sub(p.attempts);
            let answer = if left == 0 {
                p.done = true;
                self.pair_failures = self.pair_failures.saturating_add(1);
                let wait = Duration::from_secs(5u64 << self.pair_failures.min(6).saturating_sub(1)).min(Duration::from_secs(300));
                self.pair_lockout = Some(Instant::now() + wait);
                warn!(%ip, wait_s = wait.as_secs(), "Wrong pairing code too many times; pausing pairing");
                Envelope::PairResult {
                    id: my_id.clone(),
                    ok: false,
                    tag: None,
                    reason: Some("Wrong code too many times; start pairing again".into()),
                    retry: None,
                    re: re.clone(),
                }
            } else {
                // A fresh exchange for the next try (each SPAKE2 run allows one guess).
                let (pake, my_msg) = pake_start(&p.code, &id, &my_id, false);
                p.pake = Some(pake);
                p.my_msg = my_msg.clone();
                Envelope::PairResult {
                    id: my_id.clone(),
                    ok: false,
                    tag: None,
                    reason: Some(format!("Wrong code ({left} {} left)", if left == 1 { "try" } else { "tries" })),
                    retry: Some(b64(&my_msg)),
                    re: re.clone(),
                }
            };
            p.answers.insert(re, answer.clone());
            answer
        };
        self.send_envelope(&answer, SocketAddr::new(ip, KVM_PORT)).await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn on_pair_result(&mut self, id: String, ok: bool, tag: Option<String>, reason: Option<String>, retry: Option<String>, re: String, ip: IpAddr) {
        let Some(out) = self.pair_out.as_mut() else { return };
        // Only the answer to the confirmation we're waiting on (not a late one to an earlier try).
        if out.addr != ip || out.peer_id.as_deref() != Some(id.as_str()) || out.keys.is_none() || re != out.confirm_ref {
            return;
        }
        if ok {
            let keys = out.keys.take().expect("checked");
            let verified = tag.and_then(|t| unb64(&t)).is_some_and(|t| keys.verify_responder(&t));
            if !verified {
                self.pair_message = "Pairing failed: the other device's answer didn't check out".into();
                self.pair_out = None;
                return;
            }
            let name = out.peer_name.clone();
            self.pair_out = None;
            self.add_peer(&id, &name, ip, &keys.session).await;
            self.pair_message = format!("Paired with {name}. Drag it to where it sits, then move the pointer across.");
        } else {
            let reason = reason.unwrap_or_else(|| "refused".into());
            match retry.and_then(|r| unb64(&r)) {
                Some(next) => {
                    out.their_msg = Some(next); // the next try uses the responder's new message
                    out.keys = None;
                    out.confirm = None;
                }
                None => self.pair_out = None,
            }
            self.pair_message = reason;
        }
    }

    async fn add_peer(&mut self, id: &str, name: &str, ip: IpAddr, key: &Key) {
        let existing = self.cfg.peer(id).map(|p| p.monitors.clone());
        self.cfg.peers.retain(|p| p.id != id);
        let mut peer = Peer::new(id.to_owned(), name.to_owned(), ip.to_string(), key);
        peer.monitors = existing.unwrap_or_default();
        self.cfg.peers.push(peer);
        self.rt.insert(id.to_owned(), PeerRt { key: Some(*key), ..Default::default() });
        self.placed = place(&self.device_list(), &self.cfg.layout);
        // Already arranged (re-pairing a known device)? Otherwise give it a sensible spot. The
        // root (smallest id) has no anchor of its own: then this device must be anchored.
        let devices = self.device_list();
        let root = layout::root_id(devices.iter().map(|d| d.id.as_str())).map(str::to_owned);
        let arranged = if root.as_deref() == Some(id) {
            self.cfg.layout.anchors.contains_key(&self.cfg.id)
        } else {
            self.cfg.layout.anchors.contains_key(id)
        };
        if !arranged {
            self.place_new_peer(id);
        }
        self.save_cfg();
        info!(peer = %name, %ip, "Paired");
        self.relayout().await;
        self.send_info(id).await;
    }

    async fn start_pairing(&mut self, addr: IpAddr, peer_id: Option<String>, peer_name: String) {
        self.pair_out = Some(PairOut {
            addr,
            peer_id,
            peer_name: peer_name.clone(),
            their_msg: None,
            keys: None,
            confirm: None,
            confirm_ref: String::new(),
            confirm_since: Instant::now(),
            started: Instant::now(),
            last_sent: Instant::now(),
        });
        self.pair_message = format!("Asking {peer_name}…");
        let hello = Envelope::PairHello { v: PROTO, id: self.cfg.id.clone(), name: self.cfg.name.clone() };
        self.send_envelope(&hello, SocketAddr::new(addr, KVM_PORT)).await;
    }

    async fn submit_code(&mut self, code: &str) -> Result<(), String> {
        let code: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
        if code.len() != 6 {
            return Err("The code has 6 digits".into());
        }
        let my_id = self.cfg.id.clone();
        let out = self.pair_out.as_mut().ok_or("No pairing in progress")?;
        let (Some(peer_id), Some(their_msg)) = (out.peer_id.clone(), out.their_msg.clone()) else {
            return Err("The other device hasn't answered yet".into());
        };
        if out.keys.is_some() {
            return Err("Still checking the last code".into());
        }
        let (pake, my_msg) = pake_start(&code, &my_id, &peer_id, true);
        let keys = pake_finish(pake, &their_msg, &my_id, &peer_id).map_err(|e| e.to_string())?;
        let msg = b64(&my_msg);
        out.confirm_ref = msg_ref(&msg);
        let confirm = Envelope::PairConfirm { id: my_id, msg, tag: b64(&keys.initiator_tag()) };
        out.keys = Some(keys);
        out.confirm = Some(confirm.clone());
        out.confirm_since = Instant::now();
        out.last_sent = Instant::now();
        let addr = out.addr;
        self.pair_message = "Checking the code…".into();
        self.send_envelope(&confirm, SocketAddr::new(addr, KVM_PORT)).await;
        Ok(())
    }

    // ------------------------------------------------------------------ capture (sharing side)

    async fn on_capture(&mut self, ev: CaptureEvent) {
        // Input while we aren't driving anyone (an activation we couldn't act on): give it back
        // at once rather than leave the user's mouse and keyboard captured. If it keeps coming
        // (the release didn't take), or the user presses the escape shortcut, re-open the
        // capture session, which ungrabs for sure.
        if matches!(ev, CaptureEvent::Motion { .. } | CaptureEvent::Key { .. } | CaptureEvent::Button { .. } | CaptureEvent::Scroll { .. })
            && matches!(self.mode, Mode::Idle)
        {
            let now = Instant::now();
            if self.stray_last.is_none_or(|t| t.elapsed() > Duration::from_millis(500)) {
                self.stray_since = Some(now);
                self.stray_keys.clear();
            }
            self.stray_last = Some(now);
            let mut reset = self.stray_since.is_some_and(|t| t.elapsed() > Duration::from_secs(1));
            if let CaptureEvent::Key { code, down } = ev {
                if down {
                    self.stray_keys.insert(code);
                } else {
                    self.stray_keys.remove(&code);
                }
                let held = |set: &[u16]| set.iter().any(|k| self.stray_keys.contains(k));
                reset |= code == KEY_ESC && down && held(&CTRL) && held(&ALT) && held(&SHIFT);
            }
            if reset {
                if let Some(tx) = &self.capture_tx {
                    let _ = tx.send(CaptureCmd::Reset).await;
                }
                self.stray_since = Some(now + Duration::from_secs(2)); // don't reset again at once
            } else if self.stray_release.is_none_or(|t| t.elapsed() > Duration::from_millis(200)) {
                self.stray_release = Some(now);
                debug!("Input arrived while not sharing; releasing the capture");
                self.release_capture(None, self.last_activation).await;
            }
            return;
        }
        match ev {
            CaptureEvent::Ready { failed, .. } => {
                self.capture_state = if failed.is_empty() {
                    "ready".into()
                } else {
                    format!("ready ({} edge(s) refused by the desktop)", failed.len())
                };
                // Peers learn at once that we can hand a forwarded touchpad's pointer back.
                let ids: Vec<String> = self.cfg.peers.iter().map(|p| p.id.clone()).collect();
                for id in ids {
                    self.send_info(&id).await;
                }
            }
            CaptureEvent::Unavailable(why) => self.capture_state = format!("unavailable: {why}"),
            CaptureEvent::RestoreToken(t) => {
                self.cfg.restore_token = Some(t);
                self.save_cfg();
            }
            CaptureEvent::Activated { pos, barrier, activation } => self.on_activated(pos, barrier, activation).await,
            CaptureEvent::Deactivated => {
                self.last_activation = None;
                if let Mode::Controlling { peer, .. } = std::mem::replace(&mut self.mode, Mode::Idle) {
                    self.send(&peer, Msg::Leave).await;
                }
                self.held_keys.clear();
                self.held_buttons.clear();
                self.update_grab().await;
            }
            CaptureEvent::Motion { dx, dy } => self.on_motion(dx, dy).await,
            CaptureEvent::Button { code, down } => {
                let Mode::Controlling { peer, .. } = &self.mode else { return };
                let peer = peer.clone();
                if down {
                    self.held_buttons.insert(code);
                } else {
                    self.held_buttons.remove(&code);
                }
                self.send(&peer, Msg::Button { code, down }).await;
            }
            CaptureEvent::Key { code, down } => {
                let Mode::Controlling { peer, .. } = &self.mode else { return };
                let peer = peer.clone();
                if down {
                    self.held_keys.insert(code);
                } else {
                    self.held_keys.remove(&code);
                }
                // Escape hatch: Ctrl+Alt+Shift+Esc always brings the pointer home.
                let held = |set: &[u16]| set.iter().any(|k| self.held_keys.contains(k));
                if code == KEY_ESC && down && held(&CTRL) && held(&ALT) && held(&SHIFT) {
                    info!("Ctrl+Alt+Shift+Esc: taking the pointer back");
                    self.take_back(None).await;
                    return;
                }
                self.send(&peer, Msg::Key { code, down }).await;
            }
            CaptureEvent::Scroll { v, h } => {
                let Mode::Controlling { peer, .. } = &self.mode else { return };
                let peer = peer.clone();
                self.send(&peer, Msg::Scroll { v, h }).await;
            }
        }
    }

    async fn release_capture(&self, pos: Option<(f64, f64)>, activation: Option<u32>) {
        if let Some(tx) = &self.capture_tx {
            let _ = tx.send(CaptureCmd::Release { pos, activation }).await;
        }
    }

    async fn on_activated(&mut self, pos: Option<(f64, f64)>, barrier: Option<u32>, activation: Option<u32>) {
        self.last_activation = activation;
        let Some(pos) = pos else {
            self.release_capture(None, activation).await;
            return;
        };
        let home = self.inside_local(pos, 1.0);
        if tablet_pointer_active() {
            self.release_capture(Some(home), activation).await;
            return;
        }
        // Which edge: by id (only from the current barrier set), else the nearest one.
        let seg = match barrier {
            Some(b) if b >> 8 != self.barrier_gen => None, // a barrier that no longer exists
            Some(b) => self.segments.get(((b & 0xFF) as usize).wrapping_sub(1)).cloned(),
            None => nearest_segment(&self.segments, pos),
        };
        let Some(seg) = seg else {
            self.release_capture(Some(home), activation).await;
            return;
        };
        let Some(me) = self.index_of(&self.cfg.id) else {
            self.release_capture(Some(home), activation).await;
            return;
        };
        let world = self.placed[me].to_world(pos.0, pos.1);
        let along = match seg.side {
            Side::Left | Side::Right => world.1,
            Side::Top | Side::Bottom => world.0,
        };
        // The barrier spans the whole edge; only the parts touching a device lead anywhere.
        let Some(peer) = seg.peer_at(along).map(str::to_owned) else {
            self.release_capture(Some(home), activation).await;
            return;
        };
        // Being driven by another device right now: our edges never grab its input. But if the
        // pointer (moved by its forwarded touchpad) reached the edge leading back to it, tell
        // it where: it takes its pointer back there.
        if let Some(ctl) = self.controller.as_ref().map(|c| c.peer.clone()) {
            self.release_capture(Some(home), activation).await;
            if ctl == peer {
                if let Some(t) = self.index_of(&ctl) {
                    let (ox, oy) = seg.side.outward();
                    let entry = layout::clamp_to_device(&self.placed[t], world.0 + ox, world.1 + oy);
                    let l = self.placed[t].to_local(entry.0, entry.1);
                    self.send(&ctl, Msg::Return { x: l.0, y: l.1 }).await;
                }
            }
            return;
        }
        if !self.online(&peer) || !self.input_enabled_for(&peer) {
            info!(peer = %self.name_of(&peer), "That device is offline or paused; keeping the pointer here");
            self.release_capture(Some(home), activation).await;
            return;
        }
        let Some(target) = self.index_of(&peer) else {
            self.release_capture(Some(home), activation).await;
            return;
        };
        let (ox, oy) = seg.side.outward();
        let entry = layout::clamp_to_device(&self.placed[target], world.0 + ox, world.1 + oy);
        let local_entry = self.placed[target].to_local(entry.0, entry.1);
        // Still marked as driving another device (its hand-off didn't finish): let it go
        // properly, or it keeps waiting for input that never comes.
        if let Mode::Controlling { peer: old, .. } = &self.mode {
            if *old != peer {
                let old = old.clone();
                self.send(&old, Msg::Leave).await;
            }
        }
        self.held_keys.clear();
        self.held_buttons.clear();
        info!(peer = %self.name_of(&peer), "Pointer moved to a paired device");
        self.mode = Mode::Controlling { peer: peer.clone(), pos: entry, entry_local: home, activation };
        self.send(&peer, Msg::Enter { x: local_entry.0, y: local_entry.1 }).await;
        self.update_grab().await;
    }

    async fn on_motion(&mut self, dx: f64, dy: f64) {
        let Mode::Controlling { peer, pos, .. } = &self.mode else { return };
        let (peer, pos) = (peer.clone(), *pos);
        let Some(cur) = self.index_of(&peer) else {
            self.take_back(None).await;
            return;
        };
        let locked = !self.held_buttons.is_empty();
        let (dev, new_pos) = layout::step(&self.placed, cur, pos, (dx, dy), locked);
        let dev_id = self.placed[dev].id.clone();
        if dev_id == self.cfg.id {
            // Home: hand input back with the cursor where the shared one crossed over.
            let local = self.placed[dev].to_local(new_pos.0, new_pos.1);
            self.take_back(Some(local)).await;
            return;
        }
        if dev_id != peer {
            if !self.online(&dev_id) || !self.input_enabled_for(&dev_id) {
                // Offline or paused neighbour: behave like a screen edge.
                let held = layout::clamp_to_device(&self.placed[cur], new_pos.0, new_pos.1);
                self.set_pos(held);
                let l = self.placed[cur].to_local(held.0, held.1);
                self.send(&peer, Msg::Move { x: l.0, y: l.1 }).await;
                return;
            }
            self.send(&peer, Msg::Leave).await;
            let l = self.placed[dev].to_local(new_pos.0, new_pos.1);
            info!(peer = %self.name_of(&dev_id), "Pointer moved to another paired device");
            if let Mode::Controlling { peer: p, pos: q, .. } = &mut self.mode {
                *p = dev_id.clone();
                *q = new_pos;
            }
            // Keys held across the switch go with it.
            let keys: Vec<u16> = self.held_keys.iter().copied().collect();
            self.send(&dev_id, Msg::Enter { x: l.0, y: l.1 }).await;
            if !keys.is_empty() {
                self.send(&dev_id, Msg::Held { keys, buttons: Vec::new() }).await;
            }
            self.update_grab().await;
            return;
        }
        self.set_pos(new_pos);
        let l = self.placed[dev].to_local(new_pos.0, new_pos.1);
        self.send(&peer, Msg::Move { x: l.0, y: l.1 }).await;
        // Held at an edge that leads nowhere: pass the push on as relative motion, so edge and
        // corner pressure (GNOME's hot corner) works like with a local mouse. Not while dragging
        // (a button held): the push would reach the other PC's edge back to us and end the drag.
        let over = (pos.0 + dx - new_pos.0, pos.1 + dy - new_pos.1);
        if !locked && (over.0.abs() > 0.01 || over.1.abs() > 0.01) {
            self.send(&peer, Msg::Push { dx: over.0, dy: over.1 }).await;
        }
    }

    fn set_pos(&mut self, p: (f64, f64)) {
        if let Mode::Controlling { pos, .. } = &mut self.mode {
            *pos = p;
        }
    }

    /// Stop driving the other device; this machine gets its input back (cursor at `local`, or
    /// where it left, moved well inside the screen: the user may still be pushing outwards, and a
    /// pixel from the edge that would hand the pointer straight out again).
    async fn take_back(&mut self, local: Option<(f64, f64)>) {
        if let Mode::Controlling { peer, entry_local, activation, .. } = std::mem::replace(&mut self.mode, Mode::Idle) {
            self.send(&peer, Msg::Leave).await;
            let at = match local {
                Some(p) => self.inside_local(p, 1.0),
                None => self.inside_local(entry_local, HOME_INSET),
            };
            self.release_capture(Some(at), activation).await;
        }
        self.held_keys.clear();
        self.held_buttons.clear();
        self.update_grab().await;
    }

    /// What this PC can do as a receiver for `peer_id`.
    fn caps_for(&self, peer_id: &str) -> Caps {
        // Only "ready" with every barrier accepted: a refused return edge would leave a forwarded
        // touchpad's pointer with no way back.
        Caps {
            touchpad: self.injector.is_some(),
            returns: self.cfg.share_input && self.capture_state == "ready",
            accept_input: self.accepts_from(peer_id),
        }
    }

    /// Forward this PC's touchpad while (and only while) driving a device that can replay it
    /// and hand the pointer back; otherwise the touchpad is ours again.
    async fn update_grab(&mut self) {
        let want = match &self.mode {
            Mode::Controlling { peer, .. } if self.touchpad.is_some() => {
                let caps = self.rt.get(peer).map(|r| r.caps).unwrap_or_default();
                (caps.touchpad && caps.returns).then(|| peer.clone())
            }
            _ => None,
        };
        if want == self.tp_peer {
            return;
        }
        self.tp_grab = None; // ungrab (frames for the old target stop)
        self.tp_peer = None;
        if let (Some(peer), Some((path, desc))) = (want, self.touchpad.clone()) {
            match touchpad::Grab::start(path, self.tp_tx.clone()) {
                Ok(g) => {
                    self.tp_grab = Some(g);
                    self.tp_peer = Some(peer.clone());
                    self.send(&peer, Msg::TouchpadDesc { desc }).await;
                    info!(peer = %self.name_of(&peer), "Touchpad forwarded (gestures work there)");
                }
                Err(e) => warn!("Can't forward the touchpad: {e:#}"),
            }
        }
    }

    async fn on_touchpad_frame(&mut self, f: Frame) {
        let Some(peer) = self.tp_peer.clone() else { return };
        if matches!(&self.mode, Mode::Controlling { peer: p, .. } if *p == peer) {
            self.send(&peer, Msg::Touchpad { f }).await;
        }
    }

    // ------------------------------------------------------------------ timers

    async fn on_fast_tick(&mut self) {
        if matches!(self.mode, Mode::Controlling { .. }) && tablet_pointer_active() {
            self.take_back(None).await;
        }
        // Controlling: the held-state snapshot (fixes any lost key/button release).
        if let Mode::Controlling { peer, .. } = &self.mode {
            let peer = peer.clone();
            let quiet = self.rt.get(&peer).and_then(|r| r.last_seen).is_none_or(|t| t.elapsed() > PEER_TIMEOUT);
            if quiet {
                warn!(peer = %self.name_of(&peer), "Paired device stopped answering; taking the pointer back");
                self.take_back(None).await;
            } else {
                let keys = self.held_keys.iter().copied().collect();
                let buttons = self.held_buttons.iter().copied().collect();
                self.send(&peer, Msg::Held { keys, buttons }).await;
            }
        }
        // Receiving: tell the controlling device we're here (so lost Info packets never make it
        // take the pointer back while it is in use).
        if let Some(ctl) = self.controller.as_mut() {
            if ctl.alive_sent.is_none_or(|t| t.elapsed() >= ALIVE_EVERY) {
                ctl.alive_sent = Some(Instant::now());
                let peer = ctl.peer.clone();
                self.send(&peer, Msg::Alive).await;
            }
        }
        // Receiving: the controlling device went quiet -> nothing may stay pressed meanwhile.
        if let Some(ctl) = self.controller.as_mut() {
            let since = ctl.last.elapsed();
            if since > CONTROL_GONE {
                info!("Paired device stopped controlling this PC");
                self.controller = None;
                if let Some(inj) = self.injector.as_mut() {
                    let _ = inj.release_all();
                }
                if let Some(t) = self.virtual_tp.as_mut() {
                    let _ = t.reset();
                }
            } else if since > CONTROL_QUIET && !ctl.quiet {
                ctl.quiet = true;
                if let Some(inj) = self.injector.as_mut() {
                    if inj.anything_held() {
                        info!("Paired device went quiet; releasing its keys and buttons");
                    }
                    let _ = inj.release_all();
                }
                if let Some(t) = self.virtual_tp.as_mut() {
                    let _ = t.reset();
                }
            }
        }
        // Pairing retransmits and timeouts.
        if let Some(out) = self.pair_out.as_mut() {
            if out.started.elapsed() > PAIR_CODE_LIFETIME {
                self.pair_message = "Pairing timed out".into();
                self.pair_out = None;
            } else if out.their_msg.is_none() && out.last_sent.elapsed() > Duration::from_secs(1) {
                if out.started.elapsed() > PAIR_ANSWER_TIMEOUT {
                    let name = out.peer_name.clone();
                    self.pair_message = format!(
                        "No answer from {name}. Is SlateLink running there, and does its firewall allow UDP {KVM_PORT}?"
                    );
                    self.pair_out = None;
                } else {
                    out.last_sent = Instant::now();
                    let hello = Envelope::PairHello { v: PROTO, id: self.cfg.id.clone(), name: self.cfg.name.clone() };
                    let addr = out.addr;
                    self.send_envelope(&hello, SocketAddr::new(addr, KVM_PORT)).await;
                }
            } else if out.confirm.is_some() && out.confirm_since.elapsed() > PAIR_ANSWER_TIMEOUT {
                let name = out.peer_name.clone();
                self.pair_message = format!("No answer from {name} to the code (was pairing cancelled there?). Start again.");
                self.pair_out = None;
            } else if let Some(confirm) = &out.confirm {
                // Waiting for the result of our code: resend the confirmation each second.
                if out.last_sent.elapsed() > Duration::from_secs(1) {
                    out.last_sent = Instant::now();
                    let (confirm, addr) = (confirm.clone(), out.addr);
                    self.send_envelope(&confirm, SocketAddr::new(addr, KVM_PORT)).await;
                }
            }
        }
        if self.pair_in.as_ref().is_some_and(|p| p.started.elapsed() > PAIR_CODE_LIFETIME) {
            self.pair_in = None;
        }
    }

    async fn on_slow_tick(&mut self) {
        if std::mem::take(&mut self.cfg_dirty) {
            self.save_cfg();
        }
        let beacon = Envelope::Beacon { v: PROTO, id: self.cfg.id.clone(), name: self.cfg.name.clone() };
        if let Ok(bytes) = serde_json::to_vec(&beacon) {
            for addr in broadcast_addrs() {
                let _ = self.disc.send_to(&bytes, SocketAddr::new(addr, DISCOVERY_PORT)).await;
            }
        }
        self.discovered.retain(|_, d| d.seen.elapsed() < DISCOVERED_FOR);
        let ids: Vec<String> = self.cfg.peers.iter().map(|p| p.id.clone()).collect();
        for id in ids {
            self.send_info(&id).await;
            // A beacon said it moved: probe there too (only an encrypted answer moves it).
            let probe = self.rt.get_mut(&id).and_then(|r| {
                // Count only real probes: counting idle ticks used up the budget before any
                // beacon arrived, so a moved peer was never probed.
                r.probe?;
                r.probes += 1;
                if r.probes > 3 {
                    r.probe = None; // nobody answered there: stop probing
                }
                r.probe
            });
            if let Some(ip) = probe {
                let msg = Msg::Info { name: self.cfg.name.clone(), monitors: self.local.clone(), layout: self.cfg.layout.clone(), caps: self.caps_for(&id) };
                self.send_to(&id, msg, SocketAddr::new(ip, KVM_PORT)).await;
            }
        }
    }

    async fn send_info(&mut self, id: &str) {
        let msg = Msg::Info { name: self.cfg.name.clone(), monitors: self.local.clone(), layout: self.cfg.layout.clone(), caps: self.caps_for(id) };
        self.send(id, msg).await;
    }

    // ------------------------------------------------------------------ control center API

    async fn on_request(&mut self, req: Value, capture_rx: &mut Option<mpsc::Receiver<CaptureEvent>>) -> Value {
        let cmd = req["cmd"].as_str().unwrap_or("");
        match cmd {
            "status" => self.status(),
            "pair" => {
                let addr: Option<IpAddr> = match req["id"].as_str() {
                    Some(id) => self.discovered.get(id).map(|d| d.addr),
                    None => req["addr"].as_str().and_then(|a| a.parse().ok()),
                };
                let Some(addr) = addr else {
                    return json!({ "ok": false, "error": "Unknown device or address" });
                };
                let id = req["id"].as_str().map(str::to_owned);
                let name = id
                    .as_ref()
                    .and_then(|i| self.discovered.get(i).map(|d| d.name.clone()))
                    .unwrap_or_else(|| addr.to_string());
                self.start_pairing(addr, id, name).await;
                json!({ "ok": true })
            }
            "pair_code" => match self.submit_code(req["code"].as_str().unwrap_or("")).await {
                Ok(()) => json!({ "ok": true }),
                Err(e) => json!({ "ok": false, "error": e }),
            },
            "pair_cancel" => {
                self.pair_out = None;
                self.pair_in = None;
                self.pair_message.clear();
                json!({ "ok": true })
            }
            "unpair" => {
                let id = req["id"].as_str().unwrap_or("").to_owned();
                if self.cfg.peer(&id).is_none() {
                    return json!({ "ok": false, "error": "Not paired" });
                }
                self.send(&id, Msg::Unpaired).await;
                self.forget_peer(&id).await;
                json!({ "ok": true })
            }
            "set_positions" => {
                // World positions (top-left of each device's bounding box) from the editor.
                let Some(pos) = req["positions"].as_object() else {
                    return json!({ "ok": false, "error": "positions missing" });
                };
                let mut boxes = BTreeMap::new();
                for d in &self.placed {
                    let (x, y) = match pos.get(&d.id).and_then(|v| v.as_array()) {
                        Some(a) if a.len() == 2 => (a[0].as_f64().unwrap_or(d.bbox.x), a[1].as_f64().unwrap_or(d.bbox.y)),
                        _ => (d.bbox.x, d.bbox.y),
                    };
                    if !x.is_finite() || !y.is_finite() {
                        return json!({ "ok": false, "error": "invalid position" });
                    }
                    boxes.insert(d.id.clone(), Rect::new(x, y, d.bbox.w, d.bbox.h));
                }
                let ids: Vec<&String> = boxes.keys().collect();
                for i in 0..ids.len() {
                    for j in i + 1..ids.len() {
                        if boxes[ids[i]].overlaps(&boxes[ids[j]]) {
                            return json!({ "ok": false, "error": "Screens can't overlap" });
                        }
                    }
                }
                self.cfg.layout = Layout { version: self.cfg.layout.next_version(now_ms()), anchors: anchors_from_positions(&boxes) };
                self.save_cfg();
                self.relayout().await;
                let ids: Vec<String> = self.cfg.peers.iter().map(|p| p.id.clone()).collect();
                for id in ids {
                    self.send_info(&id).await;
                }
                json!({ "ok": true })
            }
            "set_share" => {
                let on = req["on"].as_bool().unwrap_or(true);
                self.cfg.share_input = on;
                self.save_cfg();
                if !on {
                    self.take_back(None).await;
                } else if self.capture_tx.is_none() {
                    *capture_rx = Some(self.start_capture());
                }
                self.relayout().await; // arms (or clears) the barriers
                json!({ "ok": true })
            }
            "set_accept" => {
                let on = req["on"].as_bool().unwrap_or(true);
                self.cfg.accept_input = on;
                self.save_cfg();
                if !on {
                    self.drop_controller();
                }
                let ids: Vec<String> = self.cfg.peers.iter().map(|p| p.id.clone()).collect();
                for id in ids {
                    self.send_info(&id).await;
                }
                json!({ "ok": true })
            }
            "set_peer_input" => {
                let id = req["id"].as_str().unwrap_or("").to_owned();
                let on = req["on"].as_bool().unwrap_or(true);
                let Some(p) = self.cfg.peer_mut(&id) else {
                    return json!({ "ok": false, "error": "Not paired" });
                };
                p.allow_input = on;
                self.save_cfg();
                if !on {
                    if matches!(&self.mode, Mode::Controlling { peer, .. } if *peer == id) {
                        self.take_back(None).await;
                    }
                    if self.controller.as_ref().is_some_and(|c| c.peer == id) {
                        self.drop_controller();
                    }
                }
                self.relayout().await;
                self.send_info(&id).await;
                json!({ "ok": true })
            }
            "rename" => {
                let name: String = req["name"].as_str().unwrap_or("").trim().chars().filter(|c| !c.is_control()).collect();
                if name.is_empty() || name.chars().count() > 64 {
                    return json!({ "ok": false, "error": "Name must be 1-64 characters" });
                }
                self.cfg.name = name;
                self.save_cfg();
                json!({ "ok": true })
            }
            _ => json!({ "ok": false, "error": format!("unknown command {cmd:?}") }),
        }
    }

    fn status(&self) -> Value {
        let devices: Vec<Value> = self
            .placed
            .iter()
            .map(|d| {
                let me = d.id == self.cfg.id;
                let peer = self.cfg.peer(&d.id);
                json!({
                    "id": d.id,
                    "name": if me { self.cfg.name.clone() } else { peer.map(|p| p.name.clone()).unwrap_or_default() },
                    "me": me,
                    "online": me || self.online(&d.id),
                    "addr": peer.map(|p| p.addr.clone()),
                    "known_size": me || peer.is_some_and(|p| !p.monitors.is_empty()),
                    "bbox": [d.bbox.x, d.bbox.y, d.bbox.w, d.bbox.h],
                    "monitors": d.monitors.iter().map(|m| [m.x, m.y, m.w, m.h]).collect::<Vec<_>>(),
                    "reachable": me || self.segments.iter().any(|s| s.contacts.iter().any(|c| c.peer == d.id)),
                    "allow_input": me || peer.map(|p| p.allow_input).unwrap_or(true),
                    "peer_accepts": me || self.rt.get(&d.id).map(|r| r.caps.accept_input).unwrap_or(true),
                })
            })
            .collect();
        let discovered: Vec<Value> = self
            .discovered
            .iter()
            .filter(|(id, _)| self.cfg.peer(id).is_none())
            .map(|(id, d)| json!({ "id": id, "name": d.name, "addr": d.addr.to_string() }))
            .collect();
        let incoming = self.pair_in.as_ref().filter(|p| !p.done).map(|p| {
            json!({ "id": p.peer_id, "name": p.peer_name, "code": format!("{} {}", &p.code[..3], &p.code[3..]) })
        });
        let outgoing = self.pair_out.as_ref().map(|p| {
            let state = if p.their_msg.is_none() {
                "waiting"
            } else if p.keys.is_some() {
                "checking"
            } else {
                "enter_code"
            };
            json!({ "name": p.peer_name, "state": state })
        });
        // The stretches of this PC's edges that lead to another device (world coordinates).
        let me = self.me();
        let edges: Vec<Value> = self
            .segments
            .iter()
            .flat_map(|s| {
                let (x1, y1, _, _) = s.barrier;
                let fixed = me.map(|m| m.to_world(x1 as f64, y1 as f64)).unwrap_or((0.0, 0.0));
                s.contacts.iter().map(move |c| {
                    let line = match s.side {
                        Side::Left | Side::Right => [fixed.0, c.lo, fixed.0, c.hi],
                        Side::Top | Side::Bottom => [c.lo, fixed.1, c.hi, fixed.1],
                    };
                    json!({ "peer": c.peer, "line": line })
                })
            })
            .collect();
        let controlling = match &self.mode {
            Mode::Controlling { peer, .. } => Some(self.name_of(peer)),
            Mode::Idle => None,
        };
        let controlled_by = self.controller.as_ref().map(|c| self.name_of(&c.peer));
        json!({
            "ok": true,
            "id": self.cfg.id,
            "name": self.cfg.name,
            "share_input": self.cfg.share_input,
            "accept_input": self.cfg.accept_input,
            "capture": self.capture_state,
            "controlling": controlling,
            "controlled_by": controlled_by,
            "devices": devices,
            "edges": edges,
            "discovered": discovered,
            "pairing": { "incoming": incoming, "outgoing": outgoing, "message": self.pair_message },
            "port": KVM_PORT,
        })
    }
}

fn nearest_segment(segments: &[EdgeSegment], pos: (f64, f64)) -> Option<EdgeSegment> {
    segments.iter().min_by(|a, b| seg_dist(a, pos).total_cmp(&seg_dist(b, pos))).cloned()
}

fn seg_dist(s: &EdgeSegment, (px, py): (f64, f64)) -> f64 {
    let (x1, y1, x2, y2) = (s.barrier.0 as f64, s.barrier.1 as f64, s.barrier.2 as f64, s.barrier.3 as f64);
    let cx = px.clamp(x1.min(x2), x1.max(x2));
    let cy = py.clamp(y1.min(y2), y1.max(y2));
    (cx - px).hypot(cy - py)
}

async fn resolve(host: &str) -> Option<IpAddr> {
    if let Ok(ip) = host.parse() {
        return Some(ip);
    }
    tokio::time::timeout(Duration::from_secs(3), tokio::net::lookup_host((host, KVM_PORT)))
        .await
        .ok()?
        .ok()?
        .map(|a| a.ip())
        .find(|ip| ip.is_ipv4())
}

/// The limited broadcast plus each IPv4 interface's directed broadcast (so beacons go out on
/// every network, not only the one with the default route).
fn broadcast_addrs() -> Vec<IpAddr> {
    let mut out = vec![IpAddr::V4(Ipv4Addr::BROADCAST)];
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) == 0 {
            let mut cur = ifap;
            while !cur.is_null() {
                let ifa = &*cur;
                let up = ifa.ifa_flags & (libc::IFF_UP as u32) != 0;
                let bcast = ifa.ifa_flags & (libc::IFF_BROADCAST as u32) != 0;
                let lo = ifa.ifa_flags & (libc::IFF_LOOPBACK as u32) != 0;
                if up && bcast && !lo && !ifa.ifa_addr.is_null() && !ifa.ifa_ifu.is_null()
                    && (*ifa.ifa_addr).sa_family as i32 == libc::AF_INET
                {
                    let b = &*(ifa.ifa_ifu as *const libc::sockaddr_in);
                    let ip = Ipv4Addr::from(u32::from_be(b.sin_addr.s_addr));
                    if !ip.is_unspecified() && !out.contains(&IpAddr::V4(ip)) {
                        out.push(IpAddr::V4(ip));
                    }
                }
                cur = ifa.ifa_next;
            }
            libc::freeifaddrs(ifap);
        }
    }
    out
}

/// Desktop notification (pairing codes); best effort.
fn notify(title: &str, body: &str) {
    let child = std::process::Command::new("notify-send")
        .args(["--app-name=SlateLink", "--urgency=critical", "--icon=input-keyboard", title, body])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    // Reap it when it exits (a dropped Child stays a zombie for the daemon's lifetime).
    if let Ok(mut child) = child {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// Allow an in-flight swipe to settle without permanently disabling mouse sharing.
fn tablet_pointer_active() -> bool {
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") else { return false };
    std::fs::metadata(PathBuf::from(dir).join("slatelink-tablet-pointer"))
        .and_then(|m| m.modified()).ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < Duration::from_millis(450))
}

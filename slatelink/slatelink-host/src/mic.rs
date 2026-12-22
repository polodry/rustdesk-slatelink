//! Tablet microphone -> PC. While the host runs, the PC has a microphone called
//! "SlateLink Tablet Mic" (a PulseAudio/PipeWire virtual source: a null sink that only SlateLink
//! plays into, remapped as a source), so any app can pick it like a real mic. The tablet sends
//! raw 48 kHz mono S16LE in 10 ms chunks:
//! - USB: TCP on 127.0.0.1:<port> (through `adb reverse`): "SLM1", then the PCM stream
//! - Wi-Fi: UDP datagrams "Sm" 1 0 <seq u32 LE> <PCM> from the tablet's port <port>. The PC
//!   sends a small datagram to that port every 2 s, so a firewall that only allows replies
//!   (ufw/nftables "established") lets the tablet's audio in without an open port.
//! Without the tablet sending, the source is silent. Mic problems never affect video or input.

use anyhow::{Context, Result};
use std::net::{IpAddr, SocketAddr};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

pub const SINK_NAME: &str = "slatelink_mic_in";
pub const SOURCE_NAME: &str = "slatelink_mic";
const RATE: u32 = 48_000;
/// Largest chunk accepted (the tablet sends 960 bytes = 10 ms).
const MAX_CHUNK: usize = 4096;
/// A gap of up to this many lost datagrams is filled with silence (keeps the timing).
const MAX_FILL: u32 = 10;
const PUNCH: &[u8] = b"SmPK";

#[derive(Debug, Clone)]
pub struct MicConfig {
    pub port: u16,
    pub transport_usb: bool,
    /// Wi-Fi: only this address may send (anyone else on the network is ignored).
    pub tablet_ip: Option<IpAddr>,
}

/// The virtual microphone's two PulseAudio modules; unloaded on drop.
struct VirtualMic {
    modules: Vec<String>,
    route: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

fn pactl(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("pactl").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

impl VirtualMic {
    fn create() -> Result<Self> {
        // A previous run that crashed left them behind: remove those first (else duplicates).
        if let Some(list) = pactl(&["list", "short", "modules"]) {
            for line in list.lines() {
                if line.contains(&format!("sink_name={SINK_NAME}")) || line.contains(&format!("source_name={SOURCE_NAME}")) {
                    if let Some(id) = line.split_whitespace().next() {
                        let _ = pactl(&["unload-module", id]);
                    }
                }
            }
        }
        // Creating them must not change the user's speakers or mic.
        let default_sink = pactl(&["get-default-sink"]).map(|s| s.trim().to_string());
        let default_source = pactl(&["get-default-source"]).map(|s| s.trim().to_string());
        let mut mic = Self { modules: Vec::new(), route: Default::default() };
        let route = mic.route.clone();
        let sink = pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={SINK_NAME}"),
            "channel_map=mono",
            &format!("rate={RATE}"),
            "sink_properties=\"device.description='SlateLink Tablet Mic (input)'\"",
        ])
        .context("pactl could not create the microphone's input (is pipewire-pulse/PulseAudio running?)")?;
        mic.modules.push(sink.trim().to_string());
        let source = pactl(&[
            "load-module",
            "module-remap-source",
            &format!("master={SINK_NAME}.monitor"),
            &format!("source_name={SOURCE_NAME}"),
            "channel_map=mono",
            "source_properties=\"device.description='SlateLink Tablet Mic'\"",
        ])
        .context("pactl could not create the SlateLink Tablet Mic source")?;
        mic.modules.push(source.trim().to_string());
        // The session manager (WirePlumber) may pick new defaults a moment after the nodes
        // appear, not only right away: check now and again shortly after.
        let before = [
            ("get-default-sink", "set-default-sink", SINK_NAME, default_sink),
            ("get-default-source", "set-default-source", SOURCE_NAME, default_source),
        ];
        let restore = move || {
            let Ok(active) = route.lock() else { return };
            for (get, set, ours, before) in &before {
                if *ours == SOURCE_NAME && active.is_some() { continue; }
                let Some(before) = before.as_deref().filter(|b| !b.is_empty() && !b.starts_with(ours)) else {
                    continue;
                };
                let now = pactl(&[get]).map(|s| s.trim().to_string());
                if now.as_deref().is_some_and(|n| n.starts_with(ours)) {
                    let _ = pactl(&[set, before]);
                }
            }
        };
        restore();
        let _ = std::thread::Builder::new().name("mic-defaults".into()).spawn(move || {
            for delay_ms in [300u64, 1200] {
                std::thread::sleep(Duration::from_millis(delay_ms));
                restore();
            }
        });
        Ok(mic)
    }
}

impl Drop for VirtualMic {
    fn drop(&mut self) {
        for id in self.modules.iter().rev() {
            let _ = pactl(&["unload-module", id]);
        }
    }
}

pub fn player_args() -> Vec<String> {
    [
        "-q",
        "fdsrc",
        "fd=0",
        "!",
        "rawaudioparse",
        "use-sink-caps=false",
        "format=pcm",
        "pcm-format=s16le",
        "sample-rate=48000",
        "num-channels=1",
        "!",
        "audioconvert",
        "!",
        "pulsesink",
        &format!("device={SINK_NAME}"),
        "client-name=SlateLink-Mic",
        // Written as it arrives; the 80 ms buffer (plus the small pipe in front) bounds the
        // delay: when the tablet runs ahead of the PC clock, chunks are dropped, not queued.
        "sync=false",
        "buffer-time=80000",
        "latency-time=10000",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

// Keep pactl calls off the packet path. Never undo a manual source change.
async fn follow_route(mut active: watch::Receiver<bool>, mic: VirtualMic) {
    while active.changed().await.is_ok() {
        let enabled = *active.borrow_and_update();
        let route = mic.route.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let Ok(mut previous) = route.lock() else { return };
            if enabled && previous.is_none() {
                if let Some(current) = pactl(&["get-default-source"]) {
                    let name = current.trim();
                    if !name.is_empty() && !name.starts_with(SOURCE_NAME)
                        && pactl(&["set-default-source", SOURCE_NAME]).is_some() {
                        *previous = Some(name.to_owned());
                    }
                }
            } else if !enabled {
                restore_source(previous.take());
            }
        }).await;
    }
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(mut previous) = mic.route.lock() {
            restore_source(previous.take());
        }
        drop(mic);
    }).await;
}

fn restore_source(previous: Option<String>) {
    if let Some(name) = previous {
        if pactl(&["get-default-source"]).is_some_and(|s| s.trim() == SOURCE_NAME) {
            let _ = pactl(&["set-default-source", &name]);
        }
    }
}

/// Runs until shutdown. Errors only if the virtual microphone can't be created.
pub async fn run_mic(cfg: MicConfig, shutdown: watch::Receiver<bool>) -> Result<()> {
    let mic = tokio::task::spawn_blocking(VirtualMic::create).await??;
    info!(source = SOURCE_NAME, "Tablet microphone available on the PC as \"SlateLink Tablet Mic\"");
    let (tx, rx) = mpsc::channel::<Vec<u8>>(8);
    let player = tokio::spawn(player_loop(rx, shutdown.clone()));
    let (active, activity) = watch::channel(false);
    let router = tokio::spawn(follow_route(activity, mic));
    let result = if cfg.transport_usb {
        recv_usb(cfg.port, active, tx, shutdown).await
    } else {
        recv_udp(cfg.port, cfg.tablet_ip, active, tx, shutdown).await
    };
    player.abort();
    let _ = player.await;
    let _ = router.await;
    result
}

async fn player_loop(mut rx: mpsc::Receiver<Vec<u8>>, mut shutdown: watch::Receiver<bool>) {
    let args = player_args();
    loop {
        let spawned = Command::new("gst-launch-1.0")
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(err) => {
                warn!(?err, "Could not start the microphone player; retrying in 2 s");
                tokio::select! {
                    _ = shutdown.changed() => return,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            }
        };
        if let Some(out) = child.stdout.take() {
            crate::childlog::forward(out, "gst-mic");
        }
        if let Some(err) = child.stderr.take() {
            crate::childlog::forward(err, "gst-mic");
        }
        let Some(mut stdin) = child.stdin.take() else { return };
        // A small pipe (one page, ~40 ms of audio) so a stalled player can't build up delay.
        unsafe {
            libc::fcntl(stdin.as_raw_fd(), libc::F_SETPIPE_SZ, 4096);
        }
        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    let _ = child.kill().await;
                    return;
                }
                chunk = rx.recv() => {
                    let Some(chunk) = chunk else {
                        let _ = child.kill().await;
                        return;
                    };
                    if stdin.write_all(&chunk).await.is_err() {
                        break;
                    }
                }
                status = child.wait() => {
                    warn!(?status, "Microphone player exited; restarting");
                    break;
                }
            }
        }
        let _ = child.kill().await;
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
}

/// Never blocks the network side: a full queue (player behind) drops the chunk.
fn forward(tx: &mpsc::Sender<Vec<u8>>, chunk: Vec<u8>) {
    let _ = tx.try_send(chunk);
}

/// Sequence check for the UDP stream: Some(lost datagrams to fill) to accept, None to drop.
#[derive(Default)]
pub struct MicSeq {
    last: Option<u32>,
    last_at: Option<Instant>,
    /// Packets refused in a row: several means the tablet restarted its count (a quick restart
    /// isn't always visible from the numbers alone).
    refused: u32,
}

impl MicSeq {
    pub fn accept(&mut self, seq: u32, now: Instant) -> Option<u32> {
        let quiet = self.last_at.is_some_and(|t| now.duration_since(t) > Duration::from_secs(1));
        let fill = match self.last {
            None => 0,
            Some(prev) => {
                let diff = seq.wrapping_sub(prev) as i32;
                if diff <= 0 || diff > 1000 {
                    // The app restarted (its count starts again) or a long pause: start over.
                    if quiet || (prev > 32 && seq <= 8) || diff > 1000 || self.refused >= 4 {
                        0
                    } else {
                        self.refused += 1;
                        return None; // late or duplicate
                    }
                } else if quiet {
                    0 // after a pause nothing was lost: the tablet just wasn't sending
                } else {
                    (diff as u32 - 1).min(MAX_FILL)
                }
            }
        };
        self.last = Some(seq);
        self.last_at = Some(now);
        self.refused = 0;
        Some(fill)
    }
}

pub fn parse_datagram(buf: &[u8]) -> Option<(u32, &[u8])> {
    if buf.len() < 10 || buf[0] != b'S' || buf[1] != b'm' || buf[2] != 1 {
        return None;
    }
    let seq = u32::from_le_bytes(buf[4..8].try_into().ok()?);
    let pcm = &buf[8..];
    (pcm.len() % 2 == 0 && pcm.len() <= MAX_CHUNK).then_some((seq, pcm))
}

async fn recv_udp(
    port: u16,
    tablet_ip: Option<IpAddr>,
    active: watch::Sender<bool>,
    tx: mpsc::Sender<Vec<u8>>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let socket = UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], port)))
        .await
        .with_context(|| format!("microphone: UDP port {port} is in use"))?;
    let mut punch = tokio::time::interval(Duration::from_secs(2));
    let mut seqs = MicSeq::default();
    let mut buf = vec![0u8; MAX_CHUNK + 64];
    let mut receiving = false;
    loop {
        tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            _ = punch.tick() => {
                if let Some(ip) = tablet_ip {
                    let _ = socket.send_to(PUNCH, SocketAddr::new(ip, port)).await;
                }
                if receiving && seqs.last_at.is_some_and(|t| t.elapsed() > Duration::from_secs(2)) {
                    active.send_replace(false);
                    receiving = false;
                    info!("Tablet microphone stopped");
                }
            }
            got = socket.recv_from(&mut buf) => {
                let Ok((n, from)) = got else { continue };
                if tablet_ip.is_some_and(|ip| ip != from.ip()) {
                    continue;
                }
                let Some((seq, pcm)) = parse_datagram(&buf[..n]) else { continue };
                let Some(fill) = seqs.accept(seq, Instant::now()) else { continue };
                if !receiving {
                    if tablet_ip.is_some() { active.send_replace(true); }
                    receiving = true;
                    info!(%from, "Tablet microphone streaming");
                }
                if fill > 0 {
                    forward(&tx, vec![0u8; pcm.len() * fill as usize]);
                }
                forward(&tx, pcm.to_vec());
            }
        }
    }
}

async fn recv_usb(port: u16, active: watch::Sender<bool>, tx: mpsc::Sender<Vec<u8>>, mut shutdown: watch::Receiver<bool>) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| format!("microphone: TCP port {port} is in use"))?;
    let mut conn: Option<(TcpStream, bool)> = None; // (stream, magic seen)
    let mut buf = vec![0u8; MAX_CHUNK];
    let mut odd: Option<u8> = None;
    loop {
        tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            accepted = listener.accept() => {
                // A new connection replaces the old one (the tablet reconnected).
                if let Ok((s, _)) = accepted {
                    let _ = s.set_nodelay(true);
                    active.send_replace(false);
                    conn = Some((s, false));
                    odd = None;
                }
            }
            got = async {
                match conn.as_mut() {
                    Some((s, false)) => {
                        let mut magic = [0u8; 4];
                        match s.read_exact(&mut magic).await {
                            Ok(_) if magic == *b"SLM1" => UsbRead::Magic,
                            _ => UsbRead::Closed,
                        }
                    }
                    Some((s, true)) => match s.read(&mut buf).await {
                        Ok(0) | Err(_) => UsbRead::Closed,
                        Ok(n) => UsbRead::Data(n),
                    },
                    None => std::future::pending().await,
                }
            } => {
                match got {
                    UsbRead::Closed => {
                        if conn.as_ref().is_some_and(|c| c.1) {
                            info!("Tablet microphone stopped");
                        }
                        active.send_replace(false);
                        conn = None;
                    }
                    UsbRead::Magic => {
                        if let Some(c) = conn.as_mut() {
                            c.1 = true;
                        }
                        info!("Tablet microphone streaming (USB)");
                    }
                    UsbRead::Data(n) => {
                        // Keep whole samples: a read can end mid-sample.
                        let mut chunk = Vec::with_capacity(n + 1);
                        chunk.extend(odd.take());
                        chunk.extend_from_slice(&buf[..n]);
                        if chunk.len() % 2 == 1 {
                            odd = chunk.pop();
                        }
                        if !chunk.is_empty() {
                            if !*active.borrow() { active.send_replace(true); }
                            forward(&tx, chunk);
                        }
                    }
                }
            }
        }
    }
}

enum UsbRead {
    Magic,
    Data(usize),
    Closed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seq_fills_small_gaps_and_drops_late() {
        let t = Instant::now();
        let mut s = MicSeq::default();
        assert_eq!(s.accept(1, t), Some(0));
        assert_eq!(s.accept(2, t), Some(0));
        assert_eq!(s.accept(5, t), Some(2));
        assert_eq!(s.accept(4, t), None);
        assert_eq!(s.accept(5, t), None);
        assert_eq!(s.accept(100, t), Some(MAX_FILL));
        // App restart: the count starts again.
        assert_eq!(s.accept(1, t), Some(0));
        // A pause: no fill.
        assert_eq!(s.accept(50, t + Duration::from_secs(3)), Some(0));
        // Quick restart (new count below the old one, not near zero): resync after a few.
        let mut s = MicSeq::default();
        assert_eq!(s.accept(20, t), Some(0));
        for seq in 12..16 {
            assert_eq!(s.accept(seq, t), None);
        }
        assert_eq!(s.accept(16, t), Some(0));
        assert_eq!(s.accept(17, t), Some(0));
    }

    #[test]
    fn datagram_parsing() {
        let mut d = vec![b'S', b'm', 1, 0, 7, 0, 0, 0];
        d.extend_from_slice(&[1, 2, 3, 4]);
        assert_eq!(parse_datagram(&d), Some((7, &[1u8, 2, 3, 4][..])));
        d.push(5);
        assert_eq!(parse_datagram(&d), None); // half a sample
        assert_eq!(parse_datagram(PUNCH), None);
    }
}

//! PC audio -> tablet. Captures whatever is playing (the default output's monitor) through
//! PipeWire's PulseAudio interface and sends raw 48 kHz stereo PCM in 4 ms (192-frame) chunks,
//! matching Android's low-latency AudioFlinger HAL burst (192 frames):
//! no codec, so no encode/decode delay; ~1.5 Mbit/s is negligible next to the video.
//! - USB: TCP S16LE stream on 127.0.0.1:<port> (paired with `adb reverse`)
//! - Wi-Fi: one RTP/L16 (S16BE) datagram per 4 ms chunk to the tablet (sequence-numbered)

use anyhow::Result;
use std::os::unix::process::CommandExt;
use tokio::process::Command;
use tokio::sync::watch;
use tracing::{info, warn};

#[derive(Debug, Clone)]
pub struct AudioConfig {
    pub port: u16,
    pub transport_usb: bool,
    pub target_host: String,
    /// Wi-Fi: GStreamer sends to this local relay port; the relay caches and forwards the RTP
    /// packets to the tablet and answers the tablet's audio NACKs.
    pub relay_port: Option<u16>,
    /// Game mode: smaller buffers (lower delay, an occasional click under load is accepted).
    pub game_mode: bool,
}

pub fn build_audio_args(cfg: &AudioConfig) -> Vec<String> {
    // Capture directly in the transport's endianness so no `audioconvert` pass is needed:
    // USB sends S16LE directly, Wi-Fi RTP/L16 sends S16BE directly.
    let fmt = if cfg.transport_usb { "S16LE" } else { "S16BE" };
    // `buffer-time` sets PulseAudio capture ring headroom (not added delivery latency while
    // actively drained): >= 40-60 ms stops `pulsesrc: Dropped N samples` when PipeWire shifts
    // between 256-sample (5.3 ms) and 1024-sample (21.3 ms) quanta.
    let buffer_time = if cfg.game_mode { 40_000 } else { 60_000 };
    let mut args: Vec<String> = vec![
        "-e".into(),
        "pulsesrc".into(),
        // Follows the default output even if you switch speakers/headphones later.
        "device=@DEFAULT_MONITOR@".into(),
        "client-name=SlateLink".into(),
        "do-timestamp=true".into(),
        // 4 ms = 192 frames @ 48 kHz (matches Tab S9 fast-mixer HAL period).
        "latency-time=4000".into(),
        format!("buffer-time={buffer_time}"),
        "!".into(),
        format!("audio/x-raw,format={fmt},rate=48000,channels=2,layout=interleaved"),
        "!".into(),
    ];
    if cfg.transport_usb {
        args.extend([
            "tcpserversink".into(),
            "host=127.0.0.1".into(),
            format!("port={}", cfg.port),
            "sync=false".into(),
            // If the tablet stalls, drop old audio instead of building up delay.
            "recover-policy=latest".into(),
            // 4 ms chunks. recover-policy only acts past buffers-soft-max; reaching buffers-max
            // instead drops the client (a reconnect gap). So skip to the latest audio first:
            // normal at ~80 ms behind, game mode at ~24 ms; the hard limit stays as before.
            format!("buffers-soft-max={}", if cfg.game_mode { 6 } else { 20 }),
            format!("buffers-max={}", if cfg.game_mode { 8 } else { 25 }),
        ]);
    } else {
        // Wi-Fi: RTP (RFC 3551 L16, big-endian) so the tablet sees SSRC + sequence numbers: it can
        // reorder, resync immediately on stream restarts, conceal packet loss, and request
        // retransmission of missing packets from the host relay.
        let (host, port) = match cfg.relay_port {
            Some(relay_port) => ("127.0.0.1".to_string(), relay_port),
            None => (cfg.target_host.clone(), cfg.port),
        };
        args.extend([
            "rtpL16pay".into(),
            "pt=96".into(),
            "min-ptime=4000000".into(),
            "max-ptime=4000000".into(),
            "!".into(),
            "udpsink".into(),
            format!("host={host}"),
            format!("port={port}"),
            "sync=false".into(),
            "async=false".into(),
            "qos-dscp=46".into(),
        ]);
    }
    args
}

/// Runs until shutdown; restarts the capture if it dies (e.g. audio server restart).
/// Audio problems never take down video or input.
pub async fn run_audio_pipeline(cfg: AudioConfig, mut shutdown: watch::Receiver<bool>) -> Result<()> {
    let args = build_audio_args(&cfg);
    info!(cmd = %format!("gst-launch-1.0 {}", args.join(" ")), "Starting PC audio forwarding");
    loop {
        let mut std_cmd = std::process::Command::new("gst-launch-1.0");
        std_cmd
            .args(&args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // Best-effort higher scheduling priority for glitch-free audio capture under load.
        unsafe {
            std_cmd.pre_exec(|| {
                let _ = libc::setpriority(libc::PRIO_PROCESS, 0, -10);
                Ok(())
            });
        }
        let mut child = match Command::from(std_cmd).kill_on_drop(true).spawn() {
            Ok(c) => c,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                warn!(?err, "Could not start audio capture (gst-launch-1.0 missing); audio disabled");
                let _ = shutdown.changed().await;
                return Ok(());
            }
            Err(err) => {
                // Transient (e.g. a process limit hit for a moment): try again shortly.
                warn!(?err, "Could not start audio capture; retrying in 1 s");
                tokio::select! {
                    _ = shutdown.changed() => return Ok(()),
                    _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                }
                continue;
            }
        };
        if let Some(out) = child.stdout.take() {
            crate::childlog::forward(out, "gst-audio");
        }
        if let Some(err) = child.stderr.take() {
            crate::childlog::forward(err, "gst-audio");
        }
        tokio::select! {
            _ = shutdown.changed() => {
                let _ = child.kill().await;
                return Ok(());
            }
            status = child.wait() => {
                warn!(?status, "Audio capture exited; restarting in 1 s");
            }
        }
        tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
        }
    }
}

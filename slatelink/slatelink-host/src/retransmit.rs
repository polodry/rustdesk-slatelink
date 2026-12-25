//! Short-term RTP packet caches for Wi-Fi loss recovery.
//!
//! The tablet reports missing RTP sequence numbers with compact 64-bit NACK bitmaps in 24-byte
//! control frames on the input channel. The host answers from a short-term cache on a dedicated
//! thread, so loss recovery never blocks input injection or the video pipeline. The same cache
//! serves PC-audio RTP packets: GStreamer sends audio to a local loopback relay, which caches and
//! forwards each packet to the tablet.

use std::collections::VecDeque;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::{debug, info, warn};

const MAX_PACKET: usize = 2048;
const MAX_RETRANSMIT: u64 = 64;
const NACK_QUEUE_CAPACITY: usize = 1024;
/// Retransmitting packets older than this only adds stale traffic and delay.
const AUDIO_MAX_AGE: Duration = Duration::from_millis(600);
/// Allow for Wi-Fi TX queueing + RTT + tablet recovery window so NACKs on brief stalls still hit.
const VIDEO_MAX_AGE: Duration = Duration::from_millis(450);
/// Minimum interval between retransmitting the exact same sequence number, preventing duplicate
/// NACK storms when Wi-Fi RTT exceeds the client's retry interval.
const VIDEO_RESEND_COOLDOWN: Duration = Duration::from_millis(35);
const AUDIO_RESEND_COOLDOWN: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Copy)]
struct NackJob {
    base_seq: u16,
    bits: u64,
}

struct Slot {
    seq: u16,
    len: usize,
    at: Instant,
    last_resent: Option<Instant>,
    data: Vec<u8>,
}

struct Cache {
    max_age: Duration,
    resend_cooldown: Duration,
    dest: SocketAddr,
    socket: UdpSocket,
    slots: Mutex<Vec<Slot>>,
    requests: AtomicU64,
    sent: AtomicU64,
    missed_untracked: AtomicU64,
    missed_expired: AtomicU64,
    deduped: AtomicU64,
    send_errors: AtomicU64,
    name: &'static str,
}

impl Cache {
    fn new(
        dest: SocketAddr,
        dscp: u8,
        slot_count: usize,
        max_age: Duration,
        resend_cooldown: Duration,
        name: &'static str,
    ) -> Result<Self> {
        let bind: SocketAddr = if dest.is_ipv4() {
            ([0, 0, 0, 0], 0).into()
        } else {
            (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
        };
        let socket = UdpSocket::bind(bind)?;
        // Never let a full socket buffer block the worker or the video pipeline.
        socket.set_nonblocking(true)?;
        #[cfg(unix)]
        unsafe {
            use std::os::fd::AsRawFd;
            let fd = socket.as_raw_fd();
            let tos: libc::c_int = (dscp as libc::c_int) << 2;
            let (level, opt) = if dest.is_ipv4() {
                (libc::IPPROTO_IP, libc::IP_TOS)
            } else {
                (libc::IPPROTO_IPV6, libc::IPV6_TCLASS)
            };
            let _ = libc::setsockopt(
                fd,
                level,
                opt,
                &tos as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        let slots = (0..slot_count)
            .map(|_| Slot {
                seq: 0,
                len: 0,
                at: Instant::now(),
                last_resent: None,
                data: Vec::with_capacity(1600),
            })
            .collect();
        Ok(Self {
            dest,
            socket,
            slots: Mutex::new(slots),
            max_age,
            resend_cooldown,
            requests: AtomicU64::new(0),
            sent: AtomicU64::new(0),
            missed_untracked: AtomicU64::new(0),
            missed_expired: AtomicU64::new(0),
            deduped: AtomicU64::new(0),
            send_errors: AtomicU64::new(0),
            name,
        })
    }

    fn clear(&self) {
        if let Ok(mut slots) = self.slots.lock() {
            for slot in slots.iter_mut() {
                slot.len = 0;
                slot.last_resent = None;
            }
        }
    }

    fn insert(&self, seq: u16, packet: &[u8]) {
        if packet.len() < 12 || packet.len() > MAX_PACKET {
            return;
        }
        if let Ok(mut slots) = self.slots.lock() {
            let count = slots.len();
            if count == 0 {
                return;
            }
            let slot = &mut slots[seq as usize % count];
            slot.seq = seq;
            slot.len = packet.len();
            slot.at = Instant::now();
            slot.last_resent = None;
            slot.data.clear();
            slot.data.extend_from_slice(packet);
        }
    }

    fn retransmit(&self, base_seq: u16, bits: u64) {
        if bits == 0 {
            return;
        }
        let now = Instant::now();
        let packets: Vec<Vec<u8>> = {
            let Ok(mut slots) = self.slots.lock() else { return };
            let count = slots.len();
            if count == 0 {
                return;
            }
            let mut out = Vec::with_capacity(bits.count_ones() as usize);
            let mut missed_untracked = 0u64;
            let mut missed_expired = 0u64;
            let mut deduped = 0u64;
            for i in 0..MAX_RETRANSMIT {
                if bits & (1u64 << i) == 0 {
                    continue;
                }
                let seq = base_seq.wrapping_add(i as u16);
                let slot = &mut slots[seq as usize % count];
                if slot.len < 12 || slot.seq != seq {
                    missed_untracked += 1;
                } else if now.saturating_duration_since(slot.at) > self.max_age {
                    missed_expired += 1;
                } else if slot
                    .last_resent
                    .is_some_and(|t| now.saturating_duration_since(t) < self.resend_cooldown)
                {
                    deduped += 1;
                } else {
                    slot.last_resent = Some(now);
                    out.push(slot.data[..slot.len].to_vec());
                }
            }
            if missed_untracked > 0 {
                self.missed_untracked.fetch_add(missed_untracked, Ordering::Relaxed);
            }
            if missed_expired > 0 {
                self.missed_expired.fetch_add(missed_expired, Ordering::Relaxed);
            }
            if deduped > 0 {
                self.deduped.fetch_add(deduped, Ordering::Relaxed);
            }
            out
        };
        let requests = self.requests.fetch_add(1, Ordering::Relaxed) + 1;
        let mut sent = 0u64;
        let mut send_err = 0u64;
        for packet in packets {
            if self.socket.send_to(&packet, self.dest).is_ok() {
                sent += 1;
            } else {
                send_err += 1;
                // Kernel/Wi-Fi TX queue is full; stop hammering it with the rest of this batch.
                break;
            }
        }
        let total_sent = self.sent.fetch_add(sent, Ordering::Relaxed) + sent;
        let total_send_err = if send_err > 0 {
            self.send_errors.fetch_add(send_err, Ordering::Relaxed) + send_err
        } else {
            self.send_errors.load(Ordering::Relaxed)
        };
        let total_untracked = self.missed_untracked.load(Ordering::Relaxed);
        let total_expired = self.missed_expired.load(Ordering::Relaxed);
        let total_deduped = self.deduped.load(Ordering::Relaxed);
        debug!(
            stream = self.name,
            base_seq,
            bits = format_args!("{bits:016x}"),
            sent,
            "Retransmitted cached RTP packets"
        );
        if requests == 1 || requests % 200 == 0 {
            info!(
                stream = self.name,
                requests,
                sent = total_sent,
                missed = total_untracked + total_expired,
                missed_untracked = total_untracked,
                missed_expired = total_expired,
                deduped = total_deduped,
                send_errors = total_send_err,
                "RTP loss recovery answered NACKs from the packet cache"
            );
        }
    }

    fn stats(&self) -> (u64, u64, u64) {
        (
            self.requests.load(Ordering::Relaxed),
            self.sent.load(Ordering::Relaxed),
            self.missed_untracked.load(Ordering::Relaxed)
                + self.missed_expired.load(Ordering::Relaxed),
        )
    }

    fn detailed_stats(&self) -> RetransmitStats {
        RetransmitStats {
            requests: self.requests.load(Ordering::Relaxed),
            sent: self.sent.load(Ordering::Relaxed),
            missed_untracked: self.missed_untracked.load(Ordering::Relaxed),
            missed_expired: self.missed_expired.load(Ordering::Relaxed),
            deduped: self.deduped.load(Ordering::Relaxed),
            send_errors: self.send_errors.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetransmitStats {
    pub requests: u64,
    pub sent: u64,
    pub missed_untracked: u64,
    pub missed_expired: u64,
    pub deduped: u64,
    pub send_errors: u64,
}

struct NackQueueState {
    jobs: VecDeque<NackJob>,
    closed: bool,
}

/// Bounded NACK queue owned by the input threads. It never blocks input injection: if the
/// worker falls behind, the oldest pending request is dropped (newest loss reports win) and
/// counted so the condition is visible in logs/tests instead of silently disappearing.
struct NackQueue {
    state: Mutex<NackQueueState>,
    ready: Condvar,
    capacity: usize,
    dropped: AtomicU64,
}

impl NackQueue {
    fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(NackQueueState { jobs: VecDeque::new(), closed: false }),
            ready: Condvar::new(),
            capacity,
            dropped: AtomicU64::new(0),
        }
    }

    fn push(&self, job: NackJob) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return false;
        }
        let full = state.jobs.len() >= self.capacity;
        if full {
            state.jobs.pop_front();
        }
        state.jobs.push_back(job);
        drop(state);
        self.ready.notify_one();
        if full {
            let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped == 1 || dropped % 1000 == 0 {
                warn!(dropped, "NACK queue full; dropped oldest retransmit request");
            }
        }
        true
    }

    fn pop(&self) -> Option<NackJob> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(job) = state.jobs.pop_front() {
                return Some(job);
            }
            if state.closed {
                return None;
            }
            state = self.ready.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        self.ready.notify_all();
    }

    fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

struct NackSender {
    queue: Arc<NackQueue>,
}

impl NackSender {
    fn try_send(&self, job: NackJob) {
        let _ = self.queue.push(job);
    }

    fn dropped(&self) -> u64 {
        self.queue.dropped()
    }
}

impl Drop for NackSender {
    fn drop(&mut self) {
        self.queue.close();
    }
}

fn spawn_nack_worker(cache: Arc<Cache>) -> NackSender {
    let queue = Arc::new(NackQueue::new(NACK_QUEUE_CAPACITY));
    let tx = NackSender { queue: queue.clone() };
    let name = format!("slatelink-{}-nack", cache.name);
    let _ = thread::Builder::new().name(name).spawn(move || {
        while let Some(job) = queue.pop() {
            cache.retransmit(job.base_seq, job.bits);
        }
    });
    tx
}

pub struct RtpRetransmit {
    cache: Arc<Cache>,
    tx: NackSender,
}

impl std::fmt::Debug for RtpRetransmit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtpRetransmit").field("dest", &self.cache.dest).finish_non_exhaustive()
    }
}

impl RtpRetransmit {
    pub fn new(dest: SocketAddr) -> Result<Self> {
        // Video-class DSCP (AF41), matching the GStreamer udpsink.
        let cache = Arc::new(Cache::new(
            dest,
            34,
            2048,
            VIDEO_MAX_AGE,
            VIDEO_RESEND_COOLDOWN,
            "video",
        )?);
        let tx = spawn_nack_worker(cache.clone());
        Ok(Self { cache, tx })
    }

    /// Drop all cached packets (a new video stream has a new RTP sequence space).
    pub fn clear(&self) {
        self.cache.clear();
    }

    /// Cache one outgoing RTP datagram, indexed by its 16-bit sequence number.
    pub fn insert(&self, seq: u16, packet: &[u8]) {
        self.cache.insert(seq, packet);
    }

    /// Queue a retransmit request; the input task returns immediately and a worker sends it.
    pub fn retransmit(&self, base_seq: u16, bits: u64) {
        if bits == 0 {
            return;
        }
        self.tx.try_send(NackJob { base_seq, bits });
    }

    pub fn stats(&self) -> (u64, u64, u64) {
        self.cache.stats()
    }

    pub fn detailed_stats(&self) -> RetransmitStats {
        self.cache.detailed_stats()
    }

    pub fn nack_drops(&self) -> u64 {
        self.tx.dropped()
    }
}

/// PC-audio RTP relay: GStreamer sends to `127.0.0.1:<local_port>`; every packet is cached and
/// forwarded to the tablet, and audio NACKs from the tablet are answered from the cache.
pub struct AudioRelay {
    cache: Arc<Cache>,
    tx: NackSender,
    local_port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for AudioRelay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioRelay")
            .field("dest", &self.cache.dest)
            .field("local_port", &self.local_port)
            .finish_non_exhaustive()
    }
}

impl AudioRelay {
    pub fn new(dest: SocketAddr) -> Result<Self> {
        let recv = UdpSocket::bind("127.0.0.1:0")?;
        recv.set_read_timeout(Some(Duration::from_millis(200)))?;
        let local_port = recv.local_addr()?.port();
        // Audio-class DSCP (EF / voice), matching the direct GStreamer audio udpsink.
        let cache = Arc::new(Cache::new(
            dest,
            46,
            512,
            AUDIO_MAX_AGE,
            AUDIO_RESEND_COOLDOWN,
            "audio",
        )?);
        let tx = spawn_nack_worker(cache.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let forward_cache = cache.clone();
        let forward_stop = stop.clone();
        let thread = thread::Builder::new()
            .name("slatelink-audio-relay".into())
            .spawn(move || {
                let mut buf = [0u8; MAX_PACKET];
                while !forward_stop.load(Ordering::Acquire) {
                    match recv.recv_from(&mut buf) {
                        Ok((n, peer))
                            if peer.ip().is_loopback()
                                && (12..=MAX_PACKET).contains(&n)
                                && (buf[0] >> 6) & 0x03 == 2 =>
                        {
                            let seq = u16::from_be_bytes([buf[2], buf[3]]);
                            forward_cache.insert(seq, &buf[..n]);
                            if forward_cache.socket.send_to(&buf[..n], forward_cache.dest).is_err() {
                                forward_cache.send_errors.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Ok(_) => {}
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) => {}
                        Err(_) => {}
                    }
                }
            })?;
        Ok(Self { cache, tx, local_port, stop, thread: Some(thread) })
    }

    pub fn local_port(&self) -> u16 {
        self.local_port
    }

    pub fn retransmit(&self, base_seq: u16, bits: u64) {
        if bits == 0 {
            return;
        }
        self.tx.try_send(NackJob { base_seq, bits });
    }

    pub fn nack_drops(&self) -> u64 {
        self.tx.dropped()
    }
}

impl Drop for AudioRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nack_queue_keeps_newest_jobs_when_full() {
        let queue = NackQueue::new(2);
        assert!(queue.push(NackJob { base_seq: 1, bits: 1 }));
        assert!(queue.push(NackJob { base_seq: 2, bits: 2 }));
        assert!(queue.push(NackJob { base_seq: 3, bits: 4 }));
        assert_eq!(queue.dropped(), 1);
        assert_eq!(queue.pop().map(|j| j.base_seq), Some(2));
        assert_eq!(queue.pop().map(|j| j.base_seq), Some(3));
        queue.close();
        assert!(queue.pop().is_none());
        assert!(!queue.push(NackJob { base_seq: 4, bits: 8 }));
    }

    #[test]
    fn retransmits_only_cached_matching_sequences() {
        let recv = UdpSocket::bind("127.0.0.1:0").unwrap();
        recv.set_read_timeout(Some(std::time::Duration::from_millis(500))).unwrap();
        let dest = recv.local_addr().unwrap();
        let cache = RtpRetransmit::new(dest).unwrap();

        let mut p1 = vec![0u8; 20];
        p1[2..4].copy_from_slice(&100u16.to_be_bytes());
        p1[12..].fill(0xAA);
        let mut p2 = vec![0u8; 20];
        p2[2..4].copy_from_slice(&101u16.to_be_bytes());
        p2[12..].fill(0xBB);
        cache.insert(100, &p1);
        cache.insert(101, &p2);

        // Ask for 100 and 102 (102 was never cached).
        cache.retransmit(100, (1 << 0) | (1 << 2));
        let mut buf = [0u8; 64];
        let (n, _) = recv.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], &p1[..]);
        // The worker updates the sent counter just after the send syscall.
        for _ in 0..20 {
            if cache.stats().1 == 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let (req, sent, missed) = cache.stats();
        assert_eq!((req, sent, missed), (1, 1, 1));

        // Wrapped window: base 65535 covers 65535, 0, 1...
        let mut p0 = vec![0u8; 20];
        p0[2..4].copy_from_slice(&0u16.to_be_bytes());
        cache.insert(0, &p0);
        cache.retransmit(65535, (1 << 1) | (1 << 2));
        let (n, _) = recv.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], &p0[..]);

        cache.clear();
        cache.retransmit(100, 1);
        assert!(recv.recv_from(&mut buf).is_err());
    }

    #[test]
    fn audio_relay_forwards_and_retransmits_cached_packets() {
        let tablet = UdpSocket::bind("127.0.0.1:0").unwrap();
        tablet.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let relay = AudioRelay::new(tablet.local_addr().unwrap()).unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut pkt = vec![0u8; 24];
        pkt[0] = 0x80;
        pkt[2..4].copy_from_slice(&42u16.to_be_bytes());
        sender.send_to(&pkt, ("127.0.0.1", relay.local_port())).unwrap();

        let mut buf = [0u8; 64];
        let (n, _) = tablet.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], &pkt[..]);
        relay.retransmit(42, 1);
        let (n, _) = tablet.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], &pkt[..]);
    }

    #[test]
    fn resend_cooldown_dedupes_duplicate_nacks_and_splits_miss_reasons() {
        let recv = UdpSocket::bind("127.0.0.1:0").unwrap();
        recv.set_read_timeout(Some(Duration::from_millis(15))).unwrap();
        let cache = Cache::new(
            recv.local_addr().unwrap(),
            34,
            64,
            Duration::from_millis(150),
            Duration::from_millis(50),
            "test",
        )
        .unwrap();

        let mut p10 = vec![0u8; 20];
        p10[0] = 0x80;
        p10[2..4].copy_from_slice(&10u16.to_be_bytes());
        cache.insert(10, &p10);

        // First NACK for 10 (cached) and 11 (untracked) sends 10 once and counts 1 untracked miss.
        cache.retransmit(10, (1 << 0) | (1 << 1));
        let mut buf = [0u8; 64];
        assert_eq!(recv.recv_from(&mut buf).unwrap().0, 20);
        let st = cache.detailed_stats();
        assert_eq!((st.sent, st.missed_untracked, st.missed_expired, st.deduped), (1, 1, 0, 0));

        // Immediate duplicate NACK within 50 ms cooldown must be deduped (not resent, not missed).
        cache.retransmit(10, 1);
        assert!(recv.recv_from(&mut buf).is_err());
        let st = cache.detailed_stats();
        assert_eq!((st.sent, st.missed_untracked, st.missed_expired, st.deduped), (1, 1, 0, 1));

        // After cooldown (~60 ms total < 150 ms max_age), a retry resends 10 cleanly.
        std::thread::sleep(Duration::from_millis(45));
        cache.retransmit(10, 1);
        assert_eq!(recv.recv_from(&mut buf).unwrap().0, 20);
        let st = cache.detailed_stats();
        assert_eq!((st.sent, st.missed_untracked, st.missed_expired, st.deduped), (2, 1, 0, 1));

        // Once past max_age (>150 ms total), NACK counts as missed_expired (distinct from untracked).
        std::thread::sleep(Duration::from_millis(110));
        cache.retransmit(10, 1);
        let st = cache.detailed_stats();
        assert_eq!((st.sent, st.missed_untracked, st.missed_expired, st.deduped), (2, 1, 1, 1));
    }
}

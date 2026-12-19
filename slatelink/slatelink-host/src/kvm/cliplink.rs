//! Shared clipboard between paired PCs: text, images and copied files.
//!
//! Each pair of PCs keeps one TCP connection (port [`CLIP_PORT`]); either side may open it (a
//! firewall usually lets only one direction through), and when both did, the one opened by the
//! lower device id is kept. Both ends prove they hold the pair key: each sends a fresh random
//! challenge and must get it back sealed with the key, so a recorded connection can't be
//! replayed. Every frame after that is sealed (XChaCha20-Poly1305) and carries a strictly
//! increasing counter.
//!
//! The PC's clipboard itself is handled by the SlateLink agent (it also relays the tablet). It
//! talks to this module over `$XDG_RUNTIME_DIR/slatelink-clip.sock`, one JSON line per message:
//!  - agent -> here: `{"send":"clip","mime":..,"data":<base64>}`, `{"send":"files","paths":[..]}`
//!  - here -> agent: `{"event":"clip","from":<name>,"mime":..,"data":<base64>}`,
//!    `{"event":"files","from":<name>,"paths":[..]}` (received files are saved under
//!    ~/Downloads/SlateLink; `paths` are the top-level items, ready to put on the clipboard).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixListener};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::config::KvmConfig;
use super::crypto::{self, Key};
use super::wire::{b64, unb64};

pub const CLIP_PORT: u16 = 7427;
const MAX_FRAME: usize = 40 << 20;
/// Largest frame before the other side has proven it holds the pair key (only the 32-byte
/// challenge echo is expected): an unauthenticated connection can't make us allocate more.
const MAX_PREAUTH_FRAME: usize = 1024;
/// Incoming connections handled at once (handshakes and live links together).
const MAX_INCOMING: usize = 32;
const MAX_CLIP: usize = 25 << 20;
/// Largest total size of files copied at once that is sent along.
const MAX_FILES_TOTAL: u64 = 2 << 30;
const CHUNK: usize = 1 << 20;

const K_AUTH: u8 = 1;
const K_CLIP: u8 = 2;
const K_FILE_START: u8 = 3;
const K_FILE_DATA: u8 = 4;
const K_FILE_END: u8 = 5;
const K_PING: u8 = 6;

pub fn socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    dir.join("slatelink-clip.sock")
}

#[derive(Clone)]
struct PeerInfo {
    name: String,
    addr: String,
    key: Key,
}

/// What a link's writer sends.
enum Out {
    Clip { mime: String, data: Arc<Vec<u8>> },
    Files(Arc<Vec<PathBuf>>),
}

struct Link {
    initiator: String,
    tx: mpsc::Sender<Out>,
    gen: u64,
    /// Key the link was authenticated with; a link whose peer was unpaired or re-paired is closed.
    key: Key,
    stop: Arc<tokio::sync::Notify>,
}

#[derive(Default)]
struct Hub {
    links: HashMap<String, Link>,
    agents: Vec<mpsc::UnboundedSender<String>>,
    next_gen: u64,
}

type Shared = Arc<Mutex<Hub>>;

/// Clipboard key: separate from the input link's key (same pair secret, different purpose).
fn clip_key(pair: &Key) -> Key {
    let mut h = Sha256::new();
    h.update(b"slatelink-clipboard-v1");
    h.update(pair);
    h.finalize().into()
}

type Peers = (String, HashMap<String, PeerInfo>);

/// This PC's id and its paired PCs. Read-only: the settings are created and written only by the
/// device-sharing daemon. If the file can't be read right now, the last good copy is used.
fn load() -> Option<Peers> {
    static LAST: Mutex<Option<Peers>> = Mutex::new(None);
    match KvmConfig::load() {
        Ok(Some(cfg)) => {
            let peers = cfg
                .peers
                .iter()
                .filter_map(|p| {
                    Some((p.id.clone(), PeerInfo { name: p.name.clone(), addr: p.addr.clone(), key: clip_key(&p.key()?) }))
                })
                .collect();
            let fresh = (cfg.id, peers);
            *LAST.lock().unwrap() = Some(fresh.clone());
            Some(fresh)
        }
        Ok(None) => {
            *LAST.lock().unwrap() = None;
            None
        }
        Err(e) => {
            debug!("clipboard: can't read the pairing settings, using the last good copy: {e:#}");
            LAST.lock().unwrap().clone()
        }
    }
}

/// Close links to PCs that were unpaired or paired again with a new key.
fn drop_revoked(hub: &Shared, peers: Option<&HashMap<String, PeerInfo>>) {
    let mut h = hub.lock().unwrap();
    h.links.retain(|id, l| {
        let keep = peers.and_then(|p| p.get(id)).is_some_and(|p| p.key == l.key);
        if !keep {
            info!(peer = %id, "Shared clipboard link closed: no longer paired");
            l.stop.notify_one();
        }
        keep
    });
}

pub async fn run() {
    let hub: Shared = Arc::default();
    let path = socket_path();
    let _ = std::fs::remove_file(&path);
    match UnixListener::bind(&path) {
        Ok(l) => {
            let _ = std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600));
            tokio::spawn(agent_server(l, hub.clone()));
        }
        Err(e) => warn!("Shared clipboard unavailable ({}): {e}", path.display()),
    }
    match TcpListener::bind(("0.0.0.0", CLIP_PORT)).await {
        Ok(l) => {
            tokio::spawn(accept_loop(l, hub.clone()));
        }
        Err(e) => warn!("Shared clipboard can't listen on TCP {CLIP_PORT} ({e}); it connects out only"),
    }
    // Open a link to every paired PC that has none (it may only be reachable from this side).
    loop {
        let loaded = load();
        drop_revoked(&hub, loaded.as_ref().map(|(_, p)| p));
        if let Some((my_id, peers)) = loaded {
            for (id, p) in peers {
                if hub.lock().unwrap().links.contains_key(&id) {
                    continue;
                }
                let (hub, my_id) = (hub.clone(), my_id.clone());
                tokio::spawn(async move {
                    let addr = format!("{}:{CLIP_PORT}", p.addr);
                    let Ok(Ok(stream)) = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(&addr)).await else {
                        return;
                    };
                    if let Err(e) = connected(stream, hub, my_id, Some((id, p)), None).await {
                        debug!("clipboard link: {e:#}");
                    }
                });
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn accept_loop(l: TcpListener, hub: Shared) {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_INCOMING));
    loop {
        let Ok((stream, _)) = l.accept().await else { continue };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            debug!("clipboard: too many incoming connections, refusing one");
            continue; // dropping the stream closes it
        };
        let hub = hub.clone();
        tokio::spawn(async move {
            let Some((my_id, _)) = load() else { return };
            if let Err(e) = connected(stream, hub, my_id, None, Some(slot)).await {
                debug!("clipboard link (incoming): {e:#}");
            }
        });
    }
}

// ---------------------------------------------------------------------------------- framing

struct Sealer {
    key: Key,
    me: String,
    counter: u64,
}

impl Sealer {
    fn frame(&mut self, kind: u8, payload: &[u8]) -> Result<Vec<u8>> {
        self.counter += 1;
        let mut plain = Vec::with_capacity(9 + payload.len());
        plain.extend_from_slice(&self.counter.to_be_bytes());
        plain.push(kind);
        plain.extend_from_slice(payload);
        let (nonce, ct) = crypto::seal(&self.key, &self.me, &plain)?;
        let mut out = Vec::with_capacity(4 + 24 + ct.len());
        out.extend_from_slice(&((24 + ct.len()) as u32).to_be_bytes());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        Ok(out)
    }
}

struct Opener {
    key: Key,
    peer: String,
    counter: u64,
    /// Largest frame accepted: [`MAX_PREAUTH_FRAME`] until the handshake succeeds.
    max: usize,
}

impl Opener {
    async fn next<R: AsyncReadExt + Unpin>(&mut self, r: &mut R) -> Result<(u8, Vec<u8>)> {
        let n = r.read_u32().await? as usize;
        if !frame_size_ok(n, self.max) {
            bail!("bad frame size {n}");
        }
        let mut buf = vec![0u8; n];
        r.read_exact(&mut buf).await?;
        let nonce: [u8; 24] = buf[..24].try_into()?;
        let mut plain = crypto::open(&self.key, &self.peer, &nonce, &buf[24..])?;
        let counter = u64::from_be_bytes(plain[..8].try_into()?);
        if counter <= self.counter {
            bail!("replayed or reordered frame");
        }
        self.counter = counter;
        let kind = plain[8];
        plain.drain(..9);
        Ok((kind, plain))
    }
}

fn frame_size_ok(n: usize, max: usize) -> bool {
    (24 + 16 + 9..=max).contains(&n)
}

async fn read_line<R: AsyncReadExt + Unpin>(r: &mut R) -> Result<String> {
    let mut line = Vec::new();
    loop {
        let b = r.read_u8().await?;
        if b == b'\n' {
            return Ok(String::from_utf8(line)?);
        }
        if line.len() > 256 {
            bail!("handshake line too long");
        }
        line.push(b);
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

// ---------------------------------------------------------------------------------- a link

/// Authenticate a fresh connection, register it, and run it until it closes.
/// `expected`: we opened it, to this peer.
/// `slot`: an incoming connection's place among [`MAX_INCOMING`] handshakes, freed once it is
/// authenticated (live links are bounded by the paired PCs, one each).
async fn connected(
    stream: TcpStream,
    hub: Shared,
    my_id: String,
    expected: Option<(String, PeerInfo)>,
    slot: Option<tokio::sync::OwnedSemaphorePermit>,
) -> Result<()> {
    stream.set_nodelay(true)?;
    let (mut rd, mut wr) = stream.into_split();
    let my_ch = hex(&crypto::random_bytes::<16>());
    let hello = format!("SLCLIP1 {my_id} {my_ch}\n");
    let auth = async {
        let (peer_id, peer, their_ch) = if let Some((id, p)) = expected.clone() {
            wr.write_all(hello.as_bytes()).await?;
            let line = read_line(&mut rd).await?;
            let mut f = line.split(' ');
            let (Some("SLCLIP1"), Some(pid), Some(ch)) = (f.next(), f.next(), f.next()) else { bail!("not a SlateLink PC") };
            if pid != id {
                bail!("another device answered");
            }
            (id, p, ch.to_owned())
        } else {
            let line = read_line(&mut rd).await?;
            let mut f = line.split(' ');
            let (Some("SLCLIP1"), Some(pid), Some(ch)) = (f.next(), f.next(), f.next()) else { bail!("not a SlateLink PC") };
            let Some(p) = load().and_then(|(_, peers)| peers.get(pid).cloned()) else { bail!("not a paired PC") };
            wr.write_all(hello.as_bytes()).await?;
            (pid.to_owned(), p, ch.to_owned())
        };
        let mut sealer = Sealer { key: peer.key, me: my_id.clone(), counter: 0 };
        let mut opener = Opener { key: peer.key, peer: peer_id.clone(), counter: 0, max: MAX_PREAUTH_FRAME };
        wr.write_all(&sealer.frame(K_AUTH, their_ch.as_bytes())?).await?;
        let (kind, echo) = opener.next(&mut rd).await?;
        if kind != K_AUTH || echo != my_ch.as_bytes() {
            bail!("pairing check failed");
        }
        Ok::<_, anyhow::Error>((peer_id, peer, sealer, opener))
    };
    let (peer_id, peer, sealer, mut opener) = tokio::time::timeout(Duration::from_secs(5), auth).await.map_err(|_| anyhow!("handshake timed out"))??;
    opener.max = MAX_FRAME;
    drop(slot);
    let stop = Arc::new(tokio::sync::Notify::new());

    let initiator = if expected.is_some() { my_id.clone() } else { peer_id.clone() };
    let (tx, rx) = mpsc::channel::<Out>(4);
    let gen = {
        let mut h = hub.lock().unwrap();
        if let Some(old) = h.links.get(&peer_id) {
            // Both PCs connected at once: keep the link the lower id opened (both decide alike).
            if old.initiator <= initiator {
                return Ok(());
            }
        }
        h.next_gen += 1;
        let gen = h.next_gen;
        // A link this one supersedes is closed now, not left reading until its peer gives up.
        if let Some(prev) = h.links.insert(peer_id.clone(), Link { initiator, tx, gen, key: peer.key, stop: stop.clone() }) {
            prev.stop.notify_one();
        }
        gen
    };
    info!(peer = %peer.name, "Shared clipboard linked");
    let writer = tokio::spawn(write_loop(wr, sealer, rx));
    let res = tokio::select! {
        r = read_loop(rd, opener, &peer.name, &hub) => r,
        _ = stop.notified() => Ok(()),
    };
    if let Err(e) = &res {
        warn!(peer = %peer.name, "Shared clipboard link failed: {e:#}");
    }
    writer.abort();
    {
        let mut h = hub.lock().unwrap();
        if h.links.get(&peer_id).is_some_and(|l| l.gen == gen) {
            h.links.remove(&peer_id);
        }
    }
    info!(peer = %peer.name, "Shared clipboard link closed");
    res
}

async fn write_loop(mut wr: tokio::net::tcp::OwnedWriteHalf, mut s: Sealer, mut rx: mpsc::Receiver<Out>) -> Result<()> {
    loop {
        let item = match tokio::time::timeout(Duration::from_secs(20), rx.recv()).await {
            Ok(Some(item)) => item,
            Ok(None) => return Ok(()),
            Err(_) => {
                wr.write_all(&s.frame(K_PING, &[])?).await?;
                continue;
            }
        };
        match item {
            Out::Clip { mime, data } => {
                let mut p = Vec::with_capacity(4 + mime.len() + data.len());
                p.extend_from_slice(&(mime.len() as u32).to_be_bytes());
                p.extend_from_slice(mime.as_bytes());
                p.extend_from_slice(&data);
                wr.write_all(&s.frame(K_CLIP, &p)?).await?;
            }
            Out::Files(paths) => send_files(&mut wr, &mut s, &paths).await?,
        }
    }
}

/// Every regular file under `paths`, with the path it gets on the other side.
fn collect(paths: &[PathBuf]) -> Vec<(PathBuf, String, u64)> {
    fn walk(p: &Path, rel: String, out: &mut Vec<(PathBuf, String, u64)>, depth: u32) {
        let Ok(md) = std::fs::symlink_metadata(p) else { return };
        if md.is_file() {
            out.push((p.to_owned(), rel, md.len()));
        } else if md.is_dir() && depth < 32 {
            let Ok(rd) = std::fs::read_dir(p) else { return };
            let mut entries: Vec<_> = rd.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                walk(&e.path(), format!("{rel}/{}", e.file_name().to_string_lossy()), out, depth + 1);
            }
        }
    }
    let mut out = Vec::new();
    for p in paths {
        if let Some(name) = p.file_name() {
            walk(p, name.to_string_lossy().into_owned(), &mut out, 0);
        }
    }
    out
}

async fn send_files(wr: &mut tokio::net::tcp::OwnedWriteHalf, s: &mut Sealer, paths: &[PathBuf]) -> Result<()> {
    let files = collect(paths);
    let total: u64 = files.iter().map(|f| f.2).sum();
    if files.is_empty() {
        return Ok(());
    }
    if total > MAX_FILES_TOTAL {
        warn!(bytes = total, "Copied files are too large to share (over 2 GB); not sent");
        return Ok(());
    }
    let batch = u64::from_be_bytes(crypto::random_bytes::<8>());
    let n = files.len();
    for (i, (path, rel, size)) in files.into_iter().enumerate() {
        let head = json!({ "batch": batch, "i": i, "n": n, "rel": rel, "size": size });
        wr.write_all(&s.frame(K_FILE_START, head.to_string().as_bytes())?).await?;
        let mut f = tokio::fs::File::open(&path).await.with_context(|| format!("reading {}", path.display()))?;
        let mut sent = 0u64;
        let mut buf = vec![0u8; CHUNK];
        while sent < size {
            let r = f.read(&mut buf).await?;
            if r == 0 {
                break;
            }
            let r = r.min((size - sent) as usize);
            wr.write_all(&s.frame(K_FILE_DATA, &buf[..r])?).await?;
            sent += r as u64;
        }
        wr.write_all(&s.frame(K_FILE_END, &[])?).await?;
    }
    info!(files = n, bytes = total, "Copied files sent to the other PC");
    Ok(())
}

fn downloads() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join("Downloads").join("SlateLink")
}

/// A relative path from the network, made safe (no `..`, no absolute parts).
fn safe_rel(rel: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in Path::new(rel).components() {
        match c {
            Component::Normal(n) => out.push(n),
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

/// `dir/name`, or `dir/name (2)` ... if that exists already.
fn unique(dir: &Path, name: &str) -> String {
    if !dir.join(name).exists() {
        return name.to_owned();
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_owned(), format!(".{e}")),
        _ => (name.to_owned(), String::new()),
    };
    (2..).map(|i| format!("{stem} ({i}){ext}")).find(|n| !dir.join(n).exists()).unwrap_or_else(|| name.to_owned())
}

struct Incoming {
    batch: u64,
    /// Files in the batch, and how many have ended.
    n: u64,
    ended: u64,
    /// Top-level name -> the (unique) name it got here.
    tops: Vec<(String, String)>,
    file: Option<Current>,
}

/// The file being received: `f` is None when it is being skipped.
struct Current {
    f: Option<tokio::fs::File>,
    left: u64,
    part: PathBuf,
    dest: PathBuf,
}

async fn read_loop(rd: tokio::net::tcp::OwnedReadHalf, mut o: Opener, from: &str, hub: &Shared) -> Result<()> {
    let mut rd = tokio::io::BufReader::with_capacity(256 * 1024, rd);
    let dir = downloads();
    let mut inc: Option<Incoming> = None;
    loop {
        let (kind, p) = tokio::time::timeout(Duration::from_secs(60), o.next(&mut rd)).await.map_err(|_| anyhow!("peer went silent"))??;
        match kind {
            K_CLIP => {
                if p.len() < 4 {
                    continue;
                }
                let ml = u32::from_be_bytes(p[..4].try_into()?) as usize;
                if p.len() < 4 + ml || p.len() - 4 - ml > MAX_CLIP {
                    continue;
                }
                let mime = String::from_utf8_lossy(&p[4..4 + ml]).into_owned();
                if !(mime.starts_with("text/") || mime.starts_with("image/")) {
                    continue;
                }
                info!(from, %mime, bytes = p.len() - 4 - ml, "Clipboard <- other PC");
                to_agent(hub, json!({ "event": "clip", "from": from, "mime": mime, "data": b64(&p[4 + ml..]) }));
            }
            K_FILE_START => {
                let h: Value = serde_json::from_slice(&p)?;
                let (Some(batch), Some(i), Some(n), Some(rel), Some(size)) =
                    (h["batch"].as_u64(), h["i"].as_u64(), h["n"].as_u64(), h["rel"].as_str(), h["size"].as_u64())
                else {
                    bail!("bad file header");
                };
                if inc.as_ref().is_none_or(|b| b.batch != batch) {
                    if n == 0 || n > 1_000_000 || i >= n {
                        bail!("bad file batch");
                    }
                    inc = Some(Incoming { batch, n, ended: 0, tops: Vec::new(), file: None });
                }
                let b = inc.as_mut().unwrap();
                // A file that can't be taken is skipped (its data ignored), never the whole link.
                let mut cur = Current { f: None, left: size, part: PathBuf::new(), dest: PathBuf::new() };
                match safe_rel(rel).filter(|r| r.components().count() <= 32) {
                    None => warn!(from, "Skipping a received file with an unsafe name"),
                    Some(rel) => {
                        let mut parts = rel.components();
                        let top = parts.next().unwrap().as_os_str().to_string_lossy().into_owned();
                        let rest: PathBuf = parts.collect();
                        let local_top = match b.tops.iter().find(|t| t.0 == top) {
                            Some(t) => t.1.clone(),
                            None => {
                                let _ = std::fs::create_dir_all(&dir);
                                let u = unique(&dir, &top);
                                b.tops.push((top.clone(), u.clone()));
                                u
                            }
                        };
                        // (joining an empty `rest` would add a trailing '/': then it isn't a file name)
                        let dest = if rest.as_os_str().is_empty() { dir.join(&local_top) } else { dir.join(&local_top).join(rest) };
                        // Written as "<name>.part" and renamed when complete: never a truncated
                        // file under the real name.
                        let mut part = dest.clone().into_os_string();
                        part.push(".part");
                        let part = PathBuf::from(part);
                        let made = async {
                            if let Some(parent) = dest.parent() {
                                tokio::fs::create_dir_all(parent).await?;
                            }
                            tokio::fs::File::create(&part).await
                        };
                        match made.await {
                            Ok(f) => cur = Current { f: Some(f), left: size, part, dest },
                            Err(e) => warn!(from, "Can't save a received file ({}): {e}", dest.display()),
                        }
                    }
                }
                b.file = Some(cur);
            }
            K_FILE_DATA => {
                let Some(cur) = inc.as_mut().and_then(|b| b.file.as_mut()) else { continue };
                let Some(f) = cur.f.as_mut() else { continue }; // skipped file
                if p.len() as u64 > cur.left {
                    warn!(from, "A received file was larger than announced (changed while sent); dropped");
                    cur.f = None;
                    let _ = tokio::fs::remove_file(&cur.part).await;
                    continue;
                }
                cur.left -= p.len() as u64;
                if let Err(e) = f.write_all(&p).await {
                    warn!(from, "Writing a received file failed ({e}); dropped");
                    cur.f = None;
                    let _ = tokio::fs::remove_file(&cur.part).await;
                }
            }
            K_FILE_END => {
                let Some(b) = inc.as_mut() else { continue };
                let Some(cur) = b.file.take() else { continue };
                if let Some(mut f) = cur.f {
                    let done = f.flush().await.is_ok() && cur.left == 0;
                    drop(f);
                    if done && tokio::fs::rename(&cur.part, &cur.dest).await.is_ok() {
                        // saved
                    } else {
                        warn!(from, "A received file was incomplete (changed while sent); dropped");
                        let _ = tokio::fs::remove_file(&cur.part).await;
                    }
                }
                b.ended += 1;
                if b.ended == b.n {
                    let paths: Vec<String> = b
                        .tops
                        .iter()
                        .map(|t| dir.join(&t.1))
                        .filter(|p| p.exists())
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect();
                    if !paths.is_empty() {
                        info!(from, items = paths.len(), "Received copied files");
                        to_agent(hub, json!({ "event": "files", "from": from, "paths": paths }));
                    }
                    inc = None;
                }
            }
            _ => {} // K_PING, or a newer kind
        }
    }
}

fn to_agent(hub: &Shared, v: Value) {
    let line = v.to_string();
    // Copy the (possibly large) line outside the lock; only the bookkeeping is locked.
    let agents = hub.lock().unwrap().agents.clone();
    let dead: Vec<bool> = agents.iter().map(|tx| tx.send(line.clone()).is_err()).collect();
    if dead.iter().any(|d| *d) {
        let mut h = hub.lock().unwrap();
        h.agents.retain(|tx| !tx.is_closed());
    }
}

// ---------------------------------------------------------------------------------- the agent

async fn agent_server(l: UnixListener, hub: Shared) {
    loop {
        let Ok((stream, _)) = l.accept().await else { continue };
        let (rd, mut wr) = stream.into_split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        hub.lock().unwrap().agents.push(tx); // every connected agent gets the events
        tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if wr.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let hub = hub.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(rd).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                let out = match v["send"].as_str() {
                    Some("clip") => {
                        let (Some(mime), Some(data)) = (v["mime"].as_str(), v["data"].as_str().and_then(unb64)) else { continue };
                        if data.len() > MAX_CLIP {
                            continue;
                        }
                        let data = Arc::new(data);
                        let mime = mime.to_owned();
                        Box::new(move || Out::Clip { mime: mime.clone(), data: data.clone() }) as Box<dyn Fn() -> Out + Send>
                    }
                    Some("files") => {
                        let paths: Vec<PathBuf> = v["paths"].as_array().into_iter().flatten().filter_map(|p| p.as_str()).map(PathBuf::from).collect();
                        if paths.is_empty() {
                            continue;
                        }
                        let paths = Arc::new(paths);
                        Box::new(move || Out::Files(paths.clone())) as Box<dyn Fn() -> Out + Send>
                    }
                    _ => continue,
                };
                let links: Vec<mpsc::Sender<Out>> = hub.lock().unwrap().links.values().map(|l| l.tx.clone()).collect();
                info!(links = links.len(), kind = %v["send"].as_str().unwrap_or(""), "Clipboard -> other PCs");
                for tx in links {
                    if tx.try_send(out()).is_err() {
                        warn!("Shared clipboard: the other PC is still receiving; this copy was skipped");
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preauth_frames_are_capped() {
        // The handshake echo (a 32-char challenge) fits; a large frame before auth is refused.
        assert!(frame_size_ok(24 + 16 + 9 + 32, MAX_PREAUTH_FRAME));
        assert!(!frame_size_ok(MAX_PREAUTH_FRAME + 1, MAX_PREAUTH_FRAME));
        assert!(!frame_size_ok(MAX_FRAME, MAX_PREAUTH_FRAME));
        // After auth, full-size frames are fine; nothing beyond MAX_FRAME, nothing too small.
        assert!(frame_size_ok(MAX_FRAME, MAX_FRAME));
        assert!(!frame_size_ok(MAX_FRAME + 1, MAX_FRAME));
        assert!(!frame_size_ok(10, MAX_FRAME));
    }
}

//! Persistent state: this device's id and name, paired devices (with their keys) and the
//! arrangement. `~/.config/slatelink/kvm.json`, written atomically with mode 0600 (it holds keys).

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::crypto::{random_bytes, Key};
use super::layout::{Layout, Rect};
use super::wire::{b64, unb64};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Peer {
    pub id: String,
    pub name: String,
    /// Last address it was heard from (IP only; the port is always KVM_PORT).
    pub addr: String,
    /// Pair key, base64.
    key: String,
    /// Last monitors it reported (own coordinates), so the arrangement can show it offline.
    #[serde(default)]
    pub monitors: Vec<Rect>,
    /// Mouse and keyboard passthrough with this peer (false = paused without unpairing;
    /// clipboard sync stays active).
    #[serde(default = "default_true")]
    pub allow_input: bool,
}

impl Peer {
    pub fn new(id: String, name: String, addr: String, key: &Key) -> Self {
        Self { id, name, addr, key: b64(key), monitors: Vec::new(), allow_input: true }
    }
    pub fn key(&self) -> Option<Key> {
        unb64(&self.key)?.try_into().ok()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KvmConfig {
    pub id: String,
    pub name: String,
    /// Share this device's mouse and keyboard (capture at the edges).
    #[serde(default = "default_true")]
    pub share_input: bool,
    /// Accept mouse and keyboard input from paired devices.
    #[serde(default = "default_true")]
    pub accept_input: bool,
    #[serde(default)]
    pub peers: Vec<Peer>,
    #[serde(default)]
    pub layout: Layout,
    /// Portal permission to capture without asking again (GNOME, portal version 2).
    #[serde(default)]
    pub restore_token: Option<String>,
}

fn default_true() -> bool {
    true
}

pub fn config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("slatelink").join("kvm.json")
}

fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "This PC".into())
}

impl KvmConfig {
    /// Read the saved settings without ever writing them. `Ok(None)` only when the file does not
    /// exist; any other failure (permissions, I/O, bad JSON) is an error, so a caller never
    /// mistakes an unreadable file for "not paired yet" and overwrites the pair keys.
    pub fn load() -> Result<Option<Self>> {
        Self::load_from(&config_path())
    }

    fn load_from(path: &std::path::Path) -> Result<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let cfg: KvmConfig = serde_json::from_str(&text).with_context(|| format!("{} is not valid", path.display()))?;
        Ok(Some(cfg))
    }

    pub fn load_or_create() -> Result<Self> {
        let path = config_path();
        if let Some(cfg) = Self::load_from(&path)? {
            // It holds the pair keys: tighten a copy restored or created with looser permissions.
            use std::os::unix::fs::PermissionsExt;
            if std::fs::metadata(&path).is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
            return Ok(cfg);
        }
        let id = random_bytes::<12>().iter().map(|b| format!("{b:02x}")).collect::<String>();
        let cfg = KvmConfig {
            id,
            name: hostname(),
            share_input: true,
            accept_input: true,
            peers: Vec::new(),
            layout: Layout::default(),
            restore_token: None,
        };
        cfg.save()?;
        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        let path = config_path();
        let dir = path.parent().context("config path has no parent")?;
        std::fs::create_dir_all(dir)?;
        let tmp = path.with_extension("json.tmp");
        {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)
                .with_context(|| format!("writing {}", tmp.display()))?;
            f.write_all(serde_json::to_string_pretty(self)?.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub fn peer(&self, id: &str) -> Option<&Peer> {
        self.peers.iter().find(|p| p.id == id)
    }

    pub fn peer_mut(&mut self, id: &str) -> Option<&mut Peer> {
        self.peers.iter_mut().find(|p| p.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_missing_is_none_unreadable_is_error() {
        let dir = std::env::temp_dir().join(format!("slatelink-kvmcfg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Missing: "not paired yet".
        assert!(KvmConfig::load_from(&dir.join("kvm.json")).unwrap().is_none());
        // A directory where the file should be: an I/O error, never None.
        std::fs::create_dir_all(dir.join("dir.json")).unwrap();
        assert!(KvmConfig::load_from(&dir.join("dir.json")).is_err());
        // Garbage: an error too.
        std::fs::write(dir.join("bad.json"), "{not json").unwrap();
        assert!(KvmConfig::load_from(&dir.join("bad.json")).is_err());
        // Legacy kvm.json without `accept_input` or `allow_input` defaults both to true.
        std::fs::write(
            dir.join("legacy.json"),
            r#"{"id":"me","name":"A","peers":[{"id":"p1","name":"B","addr":"1.2.3.4","key":"AAAA"}]}"#,
        )
        .unwrap();
        let cfg = KvmConfig::load_from(&dir.join("legacy.json")).unwrap().unwrap();
        assert!(cfg.accept_input && cfg.peers[0].allow_input);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

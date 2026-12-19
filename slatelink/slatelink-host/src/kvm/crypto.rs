//! Pairing and packet encryption for device-to-device input sharing.
//!
//! Pairing: SPAKE2 (a password-authenticated key exchange) with a 6-digit code that the
//! responder shows and the user types on the initiator. The exchanged messages are blinded with
//! the code, so someone in the middle can't test codes offline: every guess costs a live
//! exchange, and the responder allows 3 per pairing. Both sides then derive a confirmation key
//! and the long-term pair key with HKDF, and prove they agree with HMAC tags.
//!
//! Packets: XChaCha20-Poly1305 with a random 192-bit nonce and the sender id as associated
//! data. Replays are rejected by the receiver (see `ReplayGuard`, plus the echoed receiver run
//! id checked in the daemon).

use anyhow::{anyhow, Result};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::Sha256;
use spake2::{Ed25519Group, Identity, Password, Spake2};

pub const KEY_LEN: usize = 32;
pub type Key = [u8; KEY_LEN];

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    rand::rng().fill_bytes(&mut b);
    b
}

/// Uniform 6-digit pairing code.
pub fn pairing_code() -> String {
    loop {
        let v = u32::from_le_bytes(random_bytes::<4>());
        // Reject the top sliver so the modulo is uniform.
        if v < u32::MAX - (u32::MAX % 1_000_000) {
            return format!("{:06}", v % 1_000_000);
        }
    }
}

/// One side of a SPAKE2 run (consumed by `finish`).
pub struct Pake(Spake2<Ed25519Group>);

/// Start the exchange: `initiator` = the side that types the code. Returns our message.
pub fn pake_start(code: &str, initiator_id: &str, responder_id: &str, initiator: bool) -> (Pake, Vec<u8>) {
    let (pw, a, b) = (Password::new(code.as_bytes()), Identity::new(initiator_id.as_bytes()), Identity::new(responder_id.as_bytes()));
    let (state, msg) = if initiator { Spake2::<Ed25519Group>::start_a(&pw, &a, &b) } else { Spake2::<Ed25519Group>::start_b(&pw, &a, &b) };
    (Pake(state), msg)
}

/// Finish with the other side's message: the keys for this pairing (wrong code -> keys that
/// don't match the other side's, caught by the tag check).
pub fn pake_finish(p: Pake, their_msg: &[u8], initiator_id: &str, responder_id: &str) -> Result<PairKeys> {
    let shared = p.0.finish(their_msg).map_err(|e| anyhow!("pairing exchange failed: {e:?}"))?;
    let mut info = Vec::with_capacity(96);
    info.extend_from_slice(b"slatelink-kvm pair v2|");
    info.extend_from_slice(initiator_id.as_bytes());
    info.push(b'|');
    info.extend_from_slice(responder_id.as_bytes());
    let hk = Hkdf::<Sha256>::new(None, &shared);
    let mut okm = [0u8; 64];
    hk.expand(&info, &mut okm).map_err(|_| anyhow!("hkdf expand failed"))?;
    let mut confirm = [0u8; 32];
    let mut session = [0u8; 32];
    confirm.copy_from_slice(&okm[..32]);
    session.copy_from_slice(&okm[32..]);
    Ok(PairKeys { confirm, session })
}

/// Keys derived for one pairing: `confirm` proves both sides agree, `session` is the pair key.
pub struct PairKeys {
    confirm: Key,
    pub session: Key,
}

impl PairKeys {
    fn tag(&self, role: &[u8]) -> Vec<u8> {
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.confirm).expect("hmac key");
        mac.update(b"slatelink-kvm confirm|");
        mac.update(role);
        mac.finalize().into_bytes().to_vec()
    }
    pub fn initiator_tag(&self) -> Vec<u8> {
        self.tag(b"initiator")
    }
    pub fn responder_tag(&self) -> Vec<u8> {
        self.tag(b"responder")
    }
    fn verify(&self, role: &[u8], tag: &[u8]) -> bool {
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.confirm).expect("hmac key");
        mac.update(b"slatelink-kvm confirm|");
        mac.update(role);
        mac.verify_slice(tag).is_ok()
    }
    pub fn verify_initiator(&self, tag: &[u8]) -> bool {
        self.verify(b"initiator", tag)
    }
    pub fn verify_responder(&self, tag: &[u8]) -> bool {
        self.verify(b"responder", tag)
    }
}

/// Encrypt `plain` for a peer: returns (nonce, ciphertext).
pub fn seal(key: &Key, sender_id: &str, plain: &[u8]) -> Result<([u8; 24], Vec<u8>)> {
    let cipher = XChaCha20Poly1305::new(key.into());
    let nonce_bytes = random_bytes::<24>();
    let nonce = XNonce::from(nonce_bytes);
    let ct = cipher
        .encrypt(&nonce, Payload { msg: plain, aad: sender_id.as_bytes() })
        .map_err(|_| anyhow!("encrypt failed"))?;
    Ok((nonce_bytes, ct))
}

pub fn open(key: &Key, sender_id: &str, nonce: &[u8; 24], ct: &[u8]) -> Result<Vec<u8>> {
    let cipher = XChaCha20Poly1305::new(key.into());
    let nonce = XNonce::from(*nonce);
    cipher
        .decrypt(&nonce, Payload { msg: ct, aad: sender_id.as_bytes() })
        .map_err(|_| anyhow!("decrypt failed (wrong key or tampered packet)"))
}

/// Rejects replayed packets from one peer: a per-run random `boot` id, a counter with a
/// 64-packet window for reordering/duplicates, and a timestamp that must be recent.
#[derive(Debug, Default)]
pub struct ReplayGuard {
    /// Earlier runs of the sender: never accepted again (no flipping back and forth between
    /// two recorded runs to replay both).
    retired: Vec<u64>,
    boot: u64,
    highest: u64,
    window: u64,
    last_t: u64,
    /// The last accepted packet was the newest so far (not a reordered older one).
    pub newest: bool,
}

/// Packets older than this (sender clock vs ours) are refused.
pub const MAX_AGE_MS: u64 = 30_000;

impl ReplayGuard {
    pub fn accept(&mut self, boot: u64, counter: u64, t_ms: u64, now_ms: u64) -> bool {
        if t_ms + MAX_AGE_MS < now_ms || t_ms > now_ms + MAX_AGE_MS {
            return false;
        }
        if boot != self.boot {
            // A new run of the sender: only if it is not older than what we've seen, and not a
            // run that was already replaced.
            if self.retired.contains(&boot) || (self.boot != 0 && t_ms + 2_000 < self.last_t) {
                return false;
            }
            if self.boot != 0 {
                self.retired.push(self.boot);
                if self.retired.len() > 16 {
                    self.retired.remove(0);
                }
            }
            self.boot = boot;
            self.highest = counter;
            self.window = 1;
            self.last_t = self.last_t.max(t_ms);
            self.newest = true;
            return true;
        }
        self.newest = counter > self.highest;
        if counter > self.highest {
            let shift = counter - self.highest;
            self.window = if shift >= 64 { 1 } else { (self.window << shift) | 1 };
            self.highest = counter;
        } else {
            let back = self.highest - counter;
            if back >= 64 || self.window & (1 << back) != 0 {
                return false; // too old, or a duplicate
            }
            self.window |= 1 << back;
        }
        self.last_t = self.last_t.max(t_ms);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_agrees_with_the_right_code_only() {
        let (a, ma) = pake_start("123456", "I", "R", true);
        let (b, mb) = pake_start("123456", "I", "R", false);
        let ki = pake_finish(a, &mb, "I", "R").unwrap();
        let kr = pake_finish(b, &ma, "I", "R").unwrap();
        assert_eq!(ki.session, kr.session);
        assert!(kr.verify_initiator(&ki.initiator_tag()));
        assert!(ki.verify_responder(&kr.responder_tag()));
        assert!(!kr.verify_initiator(&ki.responder_tag())); // roles can't be swapped
        // Wrong code: the exchange completes but the keys differ, so the tag fails.
        let (a, ma) = pake_start("654321", "I", "R", true);
        let (b, mb) = pake_start("123456", "I", "R", false);
        let wrong = pake_finish(a, &mb, "I", "R").unwrap();
        let right = pake_finish(b, &ma, "I", "R").unwrap();
        assert!(!right.verify_initiator(&wrong.initiator_tag()));
        assert_ne!(wrong.session, right.session);
    }

    #[test]
    fn seal_open_round_trip_and_tamper() {
        let key = random_bytes::<32>();
        let (n, ct) = seal(&key, "dev-a", b"hello").unwrap();
        assert_eq!(open(&key, "dev-a", &n, &ct).unwrap(), b"hello");
        assert!(open(&key, "dev-b", &n, &ct).is_err()); // wrong sender id
        let mut bad = ct.clone();
        bad[0] ^= 1;
        assert!(open(&key, "dev-a", &n, &bad).is_err());
    }

    #[test]
    fn replay_guard_rejects_duplicates_old_and_stale() {
        let now = 1_000_000;
        let mut g = ReplayGuard::default();
        assert!(g.accept(7, 1, now, now));
        assert!(!g.accept(7, 1, now, now)); // duplicate
        assert!(g.accept(7, 3, now, now));
        assert!(g.newest);
        assert!(g.accept(7, 2, now, now)); // reordered, still in window
        assert!(!g.newest);
        assert!(!g.accept(7, 2, now, now));
        assert!(g.accept(7, 200, now, now));
        assert!(!g.accept(7, 100, now, now)); // fell out of the window
        assert!(!g.accept(7, 201, now - MAX_AGE_MS - 1, now)); // stale timestamp
        assert!(g.accept(9, 1, now + 10, now + 10)); // sender restarted
        assert!(!g.accept(7, 500, now - 5_000, now + 10)); // old run replayed
        assert!(!g.accept(7, 501, now + 10, now + 10)); // retired run, even with a fresh time
    }

    #[test]
    fn pairing_code_is_six_digits() {
        for _ in 0..100 {
            let c = pairing_code();
            assert_eq!(c.len(), 6);
            assert!(c.bytes().all(|b| b.is_ascii_digit()));
        }
    }
}

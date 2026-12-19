//! Datagram formats. Every UDP datagram is one JSON `Envelope`. Discovery and pairing travel in
//! the clear (they carry no secrets); everything between paired devices is `Sealed`.

use serde::{Deserialize, Serialize};

use super::layout::{Layout, Rect};
use super::touchpad::{Frame, TouchpadDesc};

/// What a device can do as the receiving side (advertised in Info).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Caps {
    /// Can replay a forwarded touchpad (virtual touchpad available).
    #[serde(default)]
    pub touchpad: bool,
    /// Its own edge capture is armed, so it notices the pointer arriving at the edge that
    /// leads back and sends Return (needed when the pointer moves by the forwarded touchpad,
    /// which the sharing side can't follow).
    #[serde(default)]
    pub returns: bool,
    /// Accepts mouse and keyboard input from this peer (false when passthrough is paused
    /// without unpairing; clipboard sharing still works).
    #[serde(default = "default_true")]
    pub accept_input: bool,
}

impl Default for Caps {
    fn default() -> Self {
        Self { touchpad: false, returns: false, accept_input: true }
    }
}

fn default_true() -> bool {
    true
}

/// Data/pairing port (UDP). Peers always talk 7425 <-> 7425, so a stateful firewall on one
/// side lets the other side's replies through once it has sent anything.
pub const KVM_PORT: u16 = 7425;
/// Discovery beacons (UDP broadcast).
pub const DISCOVERY_PORT: u16 = 7426;
pub const PROTO: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "snake_case")]
pub enum Envelope {
    /// "I'm here" (broadcast on DISCOVERY_PORT, and unicast replies).
    Beacon { v: u32, id: String, name: String },
    /// Pairing step 1 (initiator -> responder).
    PairHello { v: u32, id: String, name: String },
    /// Pairing step 2: the responder shows a code and sends its SPAKE2 message.
    PairReply { id: String, name: String, msg: String },
    /// Pairing step 3: the initiator's SPAKE2 message (from the typed code) and its proof.
    PairConfirm { id: String, msg: String, tag: String },
    /// Pairing step 4: accepted (with the responder's proof), or refused; after a wrong code,
    /// `retry` is the responder's fresh SPAKE2 message for the next try.
    /// `re` = the start of the confirmation message it answers, so a late answer to an earlier
    /// try can't be taken for the answer to the current one.
    PairResult { id: String, ok: bool, tag: Option<String>, reason: Option<String>, retry: Option<String>, re: String },
    /// Everything else, encrypted with the pair key.
    Sealed { id: String, n: String, c: String },
}

/// Inside a Sealed envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Inner {
    /// Sender wall clock, ms since the epoch.
    pub t: u64,
    /// Random per run of the sender.
    pub b: u64,
    /// Per-run packet counter.
    pub s: u64,
    /// The receiver's run id as the sender last saw it (0 = unknown). Input is only accepted
    /// when this matches the receiver's current run, so packets recorded before the receiver
    /// restarted can't be replayed into it.
    #[serde(default)]
    pub r: u64,
    pub m: Msg,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Msg {
    /// Periodic (every 2 s): name, monitors (the sender's own logical coordinates), and the
    /// arrangement the sender knows (the newest version wins on both sides).
    Info {
        name: String,
        monitors: Vec<Rect>,
        layout: Layout,
        #[serde(default)]
        caps: Caps,
    },
    /// The pointer arrives on the receiver at (x, y) in the receiver's own coordinates.
    Enter { x: f64, y: f64 },
    /// Absolute pointer position (receiver's own coordinates).
    Move { x: f64, y: f64 },
    /// Linux evdev button code (BTN_LEFT = 0x110, ...).
    Button { code: u16, down: bool },
    /// Linux evdev key code.
    Key { code: u16, down: bool },
    /// Wheel, in hi-res units (120 = one notch); positive v = up, positive h = right.
    Scroll { v: i32, h: i32 },
    /// Everything the sender holds down right now (every 100 ms while controlling): the
    /// receiver releases anything else, so a lost "up" can never leave a key stuck.
    Held { keys: Vec<u16>, buttons: Vec<u16> },
    /// The pointer left the receiver: release everything.
    Leave,
    /// The sender's touchpad, to replay on a matching virtual one (before the first frame).
    TouchpadDesc { desc: TouchpadDesc },
    /// One touchpad event frame (type, code, value), replayed as is.
    Touchpad { f: Frame },
    /// Pointer pushing past an edge of the receiver that leads nowhere (relative px): lets
    /// edge/corner pressure features (GNOME's hot corner) work with the shared pointer.
    Push { dx: f64, dy: f64 },
    /// Receiver -> controller: the pointer (moved by the forwarded touchpad) reached the edge
    /// that leads back to the controller, at (x, y) in the controller's own coordinates.
    Return { x: f64, y: f64 },
    /// The sender removed the pairing.
    Unpaired,
    /// Receiver -> controller, every 500 ms while being controlled: "still here" (so a few
    /// lost Info packets never make the controller take the pointer back).
    Alive,
}

impl Msg {
    /// State changes worth sending twice (UDP loss).
    pub fn important(&self) -> bool {
        match self {
            Msg::Enter { .. } | Msg::Button { .. } | Msg::Key { .. } | Msg::Leave | Msg::Unpaired => true,
            Msg::TouchpadDesc { .. } | Msg::Return { .. } => true,
            // Frames with a finger/tool/button change: losing one could leave a finger "down".
            Msg::Touchpad { f } => f.iter().any(|&(t, c, _)| t == 1 || (t == 3 && c == 0x39)),
            _ => false,
        }
    }

    /// Drives the receiver's input devices (needs the echoed run id to match).
    pub fn is_input(&self) -> bool {
        !matches!(self, Msg::Info { .. } | Msg::Unpaired | Msg::Alive)
    }
}

/// Short reference to a pairing message (its first 22 base64 characters = 128 bits).
pub fn msg_ref(b64_msg: &str) -> String {
    b64_msg.chars().take(22).collect()
}

pub fn b64(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD_NO_PAD.encode(data)
}

pub fn unb64(s: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD_NO_PAD.decode(s.trim_end_matches('=')).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelopes_round_trip() {
        let e = Envelope::Beacon { v: PROTO, id: "a".into(), name: "Desk".into() };
        let s = serde_json::to_string(&e).unwrap();
        assert!(s.contains("\"k\":\"beacon\""));
        assert!(matches!(serde_json::from_str::<Envelope>(&s).unwrap(), Envelope::Beacon { .. }));
        let m = Msg::Key { code: 30, down: true };
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(serde_json::from_str::<Msg>(&s).unwrap(), m);
        assert_eq!(unb64(&b64(b"\x00\x01\xff")).unwrap(), b"\x00\x01\xff");
        // Older peers omit `accept_input` in Caps: must default to true.
        let legacy: Caps = serde_json::from_str(r#"{"touchpad":true,"returns":false}"#).unwrap();
        assert!(legacy.accept_input && legacy.touchpad && !legacy.returns);
    }
}

//! 24-byte packed little-endian S-Pen wire protocol.
//! Byte-for-byte compatible with slatelink-android SPenInputBridge.kt.

use clap::ValueEnum;

pub const PACKET_SIZE: usize = 24;
pub const PACKET_MAGIC: [u8; 2] = [0x53, 0x4C]; // "SL"
pub const PROTOCOL_VERSION: u8 = 1;
pub const MAX_ABS_COORD: u16 = 65535;
pub const MAX_WACOM_PRESSURE: u16 = 4095;

pub const FLAG_IN_RANGE: u8 = 1 << 0;
pub const FLAG_TIP_CONTACT: u8 = 1 << 1;
pub const FLAG_BARREL_PRIMARY: u8 = 1 << 2;
pub const FLAG_BARREL_SECONDARY: u8 = 1 << 3;
pub const FLAG_ERASER_ACTIVE: u8 = 1 << 4;
pub const FLAG_HOVER_ONLY: u8 = 1 << 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PressurePreset {
    Linear,
    Soft,
    Firm,
    SCurve,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PenFlags {
    pub in_range: bool,
    pub tip_contact: bool,
    pub barrel_primary: bool,
    pub barrel_secondary: bool,
    pub eraser_active: bool,
    pub hover_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PenPacket {
    pub version: u8,
    pub flags: PenFlags,
    pub distance: u8,
    pub sequence: u32,
    pub timestamp_us: u32,
    pub x: u16,
    pub y: u16,
    pub pressure: u16,
    pub tilt_x: i8,
    pub tilt_y: i8,
    pub twist: u16,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    InvalidLength(usize),
    InvalidMagic([u8; 2]),
    CrcMismatch { expected: u16, actual: u16 },
    UnsupportedVersion(u8),
    OutOfRange(&'static str),
}

pub fn crc16_ccitt(bytes: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in bytes {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

impl PenPacket {
    pub fn encode(&self) -> [u8; PACKET_SIZE] {
        let mut buf = [0u8; PACKET_SIZE];
        buf[0..2].copy_from_slice(&PACKET_MAGIC);

        let mut flags_byte = (self.version & 0x03) << 6;
        if self.flags.in_range {
            flags_byte |= FLAG_IN_RANGE;
        }
        if self.flags.tip_contact {
            flags_byte |= FLAG_TIP_CONTACT;
        }
        if self.flags.barrel_primary {
            flags_byte |= FLAG_BARREL_PRIMARY;
        }
        if self.flags.barrel_secondary {
            flags_byte |= FLAG_BARREL_SECONDARY;
        }
        if self.flags.eraser_active {
            flags_byte |= FLAG_ERASER_ACTIVE;
        }
        if self.flags.hover_only {
            flags_byte |= FLAG_HOVER_ONLY;
        }

        buf[2] = flags_byte;
        buf[3] = self.distance;
        buf[4..8].copy_from_slice(&self.sequence.to_le_bytes());
        buf[8..12].copy_from_slice(&self.timestamp_us.to_le_bytes());
        buf[12..14].copy_from_slice(&self.x.to_le_bytes());
        buf[14..16].copy_from_slice(&self.y.to_le_bytes());
        buf[16..18].copy_from_slice(&self.pressure.min(MAX_WACOM_PRESSURE).to_le_bytes());
        buf[18] = self.tilt_x.clamp(-90, 90) as u8;
        buf[19] = self.tilt_y.clamp(-90, 90) as u8;
        buf[20..22].copy_from_slice(&self.twist.min(359).to_le_bytes());

        let crc = crc16_ccitt(&buf[0..22]);
        buf[22..24].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.len() != PACKET_SIZE {
            return Err(DecodeError::InvalidLength(bytes.len()));
        }
        if bytes[0..2] != PACKET_MAGIC {
            return Err(DecodeError::InvalidMagic([bytes[0], bytes[1]]));
        }

        let expected = crc16_ccitt(&bytes[0..22]);
        let actual = u16::from_le_bytes([bytes[22], bytes[23]]);
        if expected != actual {
            return Err(DecodeError::CrcMismatch { expected, actual });
        }

        let version = (bytes[2] >> 6) & 0x03;
        if version != PROTOCOL_VERSION {
            return Err(DecodeError::UnsupportedVersion(version));
        }

        let pressure = u16::from_le_bytes([bytes[16], bytes[17]]);
        let tilt_x = bytes[18] as i8;
        let tilt_y = bytes[19] as i8;
        let twist = u16::from_le_bytes([bytes[20], bytes[21]]);

        if pressure > MAX_WACOM_PRESSURE {
            return Err(DecodeError::OutOfRange("pressure"));
        }
        if !(-90..=90).contains(&tilt_x) || !(-90..=90).contains(&tilt_y) {
            return Err(DecodeError::OutOfRange("tilt"));
        }
        if twist > 359 {
            return Err(DecodeError::OutOfRange("twist"));
        }

        Ok(Self {
            version,
            flags: PenFlags {
                in_range: (bytes[2] & FLAG_IN_RANGE) != 0,
                tip_contact: (bytes[2] & FLAG_TIP_CONTACT) != 0,
                barrel_primary: (bytes[2] & FLAG_BARREL_PRIMARY) != 0,
                barrel_secondary: (bytes[2] & FLAG_BARREL_SECONDARY) != 0,
                eraser_active: (bytes[2] & FLAG_ERASER_ACTIVE) != 0,
                hover_only: (bytes[2] & FLAG_HOVER_ONLY) != 0,
            },
            distance: bytes[3],
            sequence: u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            timestamp_us: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            x: u16::from_le_bytes([bytes[12], bytes[13]]),
            y: u16::from_le_bytes([bytes[14], bytes[15]]),
            pressure,
            tilt_x,
            tilt_y,
            twist,
        })
    }
}

pub fn apply_pressure_curve(raw_pressure: u16, preset: PressurePreset, gamma: f32) -> u16 {
    let p = (raw_pressure.min(MAX_WACOM_PRESSURE) as f32) / (MAX_WACOM_PRESSURE as f32);
    let shaped = match preset {
        PressurePreset::Linear => p,
        PressurePreset::Soft => p.powf(0.65),
        PressurePreset::Firm => p.powf(1.55),
        PressurePreset::SCurve => p * p * (3.0 - 2.0 * p),
        PressurePreset::Custom => p.powf(gamma.clamp(0.35, 2.5)),
    };
    (shaped * MAX_WACOM_PRESSURE as f32)
        .round()
        .clamp(0.0, MAX_WACOM_PRESSURE as f32) as u16
}

#[derive(Default)]
pub struct SequenceGuard {
    last_seq: Option<u32>,
    /// When the last packet was accepted: an "older" sequence after a quiet second can only be
    /// a restarted sender (duplicates and reordering arrive within milliseconds).
    last_accept: Option<std::time::Instant>,
    pub dropped_out_of_order: u64,
    pub gaps_detected: u64,
    pub resyncs: u64,
}

impl SequenceGuard {
    /// Reset sequence state (called when a new TCP stream connects).
    pub fn reset(&mut self) {
        self.last_seq = None;
        self.last_accept = None;
    }

    pub fn accept(&mut self, seq: u32) -> bool {
        let now = std::time::Instant::now();
        let quiet = self.last_accept.is_some_and(|t| now.duration_since(t) > std::time::Duration::from_secs(1));
        let ok = self.accept_inner(seq, quiet);
        if ok {
            self.last_accept = Some(now);
        }
        ok
    }

    fn accept_inner(&mut self, seq: u32, quiet: bool) -> bool {
        match self.last_seq {
            None => {
                self.last_seq = Some(seq);
                true
            }
            Some(prev) => {
                let diff = seq.wrapping_sub(prev) as i32;
                if diff <= 0 {
                    // The Android app restarted on a stateless UDP transport (its sequence starts
                    // again at 1): right away when it's clearly a restart, or after a quiet
                    // second (a short previous run, or its first packets were lost).
                    if (prev > 32 && (1..=8).contains(&seq)) || quiet {
                        self.last_seq = Some(seq);
                        self.resyncs += 1;
                        true
                    } else {
                        self.dropped_out_of_order += 1;
                        false
                    }
                } else {
                    if diff > 1 {
                        self.gaps_detected += (diff - 1) as u64;
                    }
                    self.last_seq = Some(seq);
                    true
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Additional input messages (touch / keyboard / mouse). Same 24-byte framing as the pen packet:
//   [0] = 'S', [1] = message type, [4..8] = sequence (LE), [22..24] = CRC16-CCITT of [0..22].
// Pen packets keep type 'L', so old tablet apps stay compatible.
// ---------------------------------------------------------------------------------------------

pub const MSG_PEN: u8 = b'L';
pub const MSG_TOUCH: u8 = b'T';
pub const MSG_KEY: u8 = b'K';
pub const MSG_MOUSE: u8 = b'M';
pub const MSG_GAMEPAD: u8 = b'G';
pub const MSG_KEYFRAME_REQ: u8 = b'F';
/// Video RTP NACK: [8..10] base sequence (u16 LE), [10..18] 64-bit loss bitmap (LE,
/// bit i = base + i). Sent over the input channel so retransmission requests get EF priority.
pub const MSG_NACK: u8 = b'N';
/// PC-audio RTP NACK; same layout as `MSG_NACK` but answered from the audio cache.
pub const MSG_AUDIO_NACK: u8 = b'A';
pub const INPUT_MSG_VERSION: u8 = 1;

pub const TOUCH_FLAG_CONTACT: u8 = 1 << 0;
pub const TOUCH_FLAG_FRAME_END: u8 = 1 << 1;
pub const TOUCH_FLAG_CANCEL_ALL: u8 = 1 << 2;
/// Finger drives the virtual touchpad (libinput gestures) instead of the touchscreen.
pub const TOUCH_FLAG_TOUCHPAD: u8 = 1 << 3;
pub const MAX_TOUCH_SLOTS: u8 = 10;

pub const KEY_STATE_UP: u8 = 0;
pub const KEY_STATE_DOWN: u8 = 1;
pub const KEY_STATE_RELEASE_ALL: u8 = 2;

pub const MOUSE_BTN_LEFT: u8 = 1 << 0;
pub const MOUSE_BTN_RIGHT: u8 = 1 << 1;
pub const MOUSE_BTN_MIDDLE: u8 = 1 << 2;
pub const MOUSE_BTN_BACK: u8 = 1 << 3;
pub const MOUSE_BTN_FORWARD: u8 = 1 << 4;

/// Up to 4 game controllers attached to the tablet.
pub const MAX_GAMEPADS: u8 = 4;
/// [3] bit 4: the controller was unplugged / turned off on the tablet.
pub const GAMEPAD_FLAG_DISCONNECT: u8 = 1 << 4;

/// Gamepad button bits (Xbox layout, by position: A = bottom face button).
pub const PAD_A: u32 = 1 << 0;
pub const PAD_B: u32 = 1 << 1;
pub const PAD_X: u32 = 1 << 2;
pub const PAD_Y: u32 = 1 << 3;
pub const PAD_LB: u32 = 1 << 4;
pub const PAD_RB: u32 = 1 << 5;
pub const PAD_BACK: u32 = 1 << 6;
pub const PAD_START: u32 = 1 << 7;
pub const PAD_GUIDE: u32 = 1 << 8;
pub const PAD_LS: u32 = 1 << 9;
pub const PAD_RS: u32 = 1 << 10;
pub const PAD_DPAD_UP: u32 = 1 << 11;
pub const PAD_DPAD_DOWN: u32 = 1 << 12;
pub const PAD_DPAD_LEFT: u32 = 1 << 13;
pub const PAD_DPAD_RIGHT: u32 = 1 << 14;
/// Share / capture (Xbox Series), Create (DualSense)...
pub const PAD_SHARE: u32 = 1 << 15;

/// Complete state of one controller (absolute, so any packet fully replaces the last one: a lost
/// UDP datagram is healed by the next). Layout:
///   [3] pad index (bits 0-3) | GAMEPAD_FLAG_DISCONNECT, [8..12] buttons u32,
///   [12..20] LX LY RX RY i16 (Linux convention: up / left = negative), [20] LT u8, [21] RT u8.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GamepadPacket {
    pub sequence: u32,
    pub pad: u8,
    pub disconnect: bool,
    pub buttons: u32,
    pub lx: i16,
    pub ly: i16,
    pub rx: i16,
    pub ry: i16,
    pub lt: u8,
    pub rt: u8,
}

impl GamepadPacket {
    pub fn is_neutral(&self) -> bool {
        self.buttons == 0
            && self.lx == 0
            && self.ly == 0
            && self.rx == 0
            && self.ry == 0
            && self.lt == 0
            && self.rt == 0
    }
}

/// One finger of a multi-touch frame (Linux MT protocol type B semantics).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchPacket {
    pub sequence: u32,
    pub slot: u8,
    pub contact: bool,
    pub frame_end: bool,
    pub cancel_all: bool,
    /// Route to the virtual touchpad instead of the direct touchscreen.
    pub touchpad: bool,
    pub x: u16,
    pub y: u16,
    pub major: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyPacket {
    pub sequence: u32,
    pub state: u8,
    /// Linux evdev key code (KEY_*), e.g. 30 = KEY_A.
    pub code: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MousePacket {
    pub sequence: u32,
    pub buttons: u8,
    pub dx: i16,
    pub dy: i16,
    /// High-resolution wheel units: 120 = one notch. Positive = up / right.
    pub wheel_v: i16,
    pub wheel_h: i16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMessage {
    Pen(PenPacket),
    Touch(TouchPacket),
    Key(KeyPacket),
    Mouse(MousePacket),
    Gamepad(GamepadPacket),
    KeyframeReq { sequence: u32 },
    Nack { sequence: u32, base_seq: u16, bits: u64 },
    AudioNack { sequence: u32, base_seq: u16, bits: u64 },
}

impl InputMessage {
    pub fn kind(&self) -> u8 {
        match self {
            InputMessage::Pen(_) => MSG_PEN,
            InputMessage::Touch(_) => MSG_TOUCH,
            InputMessage::Key(_) => MSG_KEY,
            InputMessage::Mouse(_) => MSG_MOUSE,
            InputMessage::Gamepad(_) => MSG_GAMEPAD,
            InputMessage::KeyframeReq { .. } => MSG_KEYFRAME_REQ,
            InputMessage::Nack { .. } => MSG_NACK,
            InputMessage::AudioNack { .. } => MSG_AUDIO_NACK,
        }
    }

    pub fn sequence(&self) -> u32 {
        match self {
            InputMessage::Pen(p) => p.sequence,
            InputMessage::Touch(t) => t.sequence,
            InputMessage::Key(k) => k.sequence,
            InputMessage::Mouse(m) => m.sequence,
            InputMessage::Gamepad(g) => g.sequence,
            InputMessage::KeyframeReq { sequence } => *sequence,
            InputMessage::Nack { sequence, .. } => *sequence,
            InputMessage::AudioNack { sequence, .. } => *sequence,
        }
    }

    pub fn is_known_type(byte: u8) -> bool {
        matches!(
            byte,
            MSG_PEN
                | MSG_TOUCH
                | MSG_KEY
                | MSG_MOUSE
                | MSG_GAMEPAD
                | MSG_KEYFRAME_REQ
                | MSG_NACK
                | MSG_AUDIO_NACK
        )
    }

    fn frame(kind: u8, body: impl FnOnce(&mut [u8; PACKET_SIZE])) -> [u8; PACKET_SIZE] {
        let mut buf = [0u8; PACKET_SIZE];
        buf[0] = PACKET_MAGIC[0];
        buf[1] = kind;
        body(&mut buf);
        let crc = crc16_ccitt(&buf[0..22]);
        buf[22..24].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    pub fn encode(&self) -> [u8; PACKET_SIZE] {
        match self {
            InputMessage::Pen(p) => p.encode(),
            InputMessage::Touch(t) => Self::frame(MSG_TOUCH, |b| {
                b[2] = INPUT_MSG_VERSION;
                let mut f = 0;
                if t.contact { f |= TOUCH_FLAG_CONTACT; }
                if t.frame_end { f |= TOUCH_FLAG_FRAME_END; }
                if t.cancel_all { f |= TOUCH_FLAG_CANCEL_ALL; }
                if t.touchpad { f |= TOUCH_FLAG_TOUCHPAD; }
                b[3] = f;
                b[4..8].copy_from_slice(&t.sequence.to_le_bytes());
                b[8..10].copy_from_slice(&t.x.to_le_bytes());
                b[10..12].copy_from_slice(&t.y.to_le_bytes());
                b[12] = t.slot;
                b[13] = t.major;
            }),
            InputMessage::Key(k) => Self::frame(MSG_KEY, |b| {
                b[2] = INPUT_MSG_VERSION;
                b[3] = k.state;
                b[4..8].copy_from_slice(&k.sequence.to_le_bytes());
                b[8..10].copy_from_slice(&k.code.to_le_bytes());
            }),
            InputMessage::Mouse(m) => Self::frame(MSG_MOUSE, |b| {
                b[2] = INPUT_MSG_VERSION;
                b[3] = m.buttons;
                b[4..8].copy_from_slice(&m.sequence.to_le_bytes());
                b[8..10].copy_from_slice(&m.dx.to_le_bytes());
                b[10..12].copy_from_slice(&m.dy.to_le_bytes());
                b[12..14].copy_from_slice(&m.wheel_v.to_le_bytes());
                b[14..16].copy_from_slice(&m.wheel_h.to_le_bytes());
            }),
            InputMessage::Gamepad(g) => Self::frame(MSG_GAMEPAD, |b| {
                b[2] = INPUT_MSG_VERSION;
                b[3] = (g.pad & 0x0F) | if g.disconnect { GAMEPAD_FLAG_DISCONNECT } else { 0 };
                b[4..8].copy_from_slice(&g.sequence.to_le_bytes());
                b[8..12].copy_from_slice(&g.buttons.to_le_bytes());
                b[12..14].copy_from_slice(&g.lx.to_le_bytes());
                b[14..16].copy_from_slice(&g.ly.to_le_bytes());
                b[16..18].copy_from_slice(&g.rx.to_le_bytes());
                b[18..20].copy_from_slice(&g.ry.to_le_bytes());
                b[20] = g.lt;
                b[21] = g.rt;
            }),
            InputMessage::KeyframeReq { sequence } => Self::frame(MSG_KEYFRAME_REQ, |b| {
                b[2] = INPUT_MSG_VERSION;
                b[4..8].copy_from_slice(&sequence.to_le_bytes());
            }),
            InputMessage::Nack { sequence, base_seq, bits } => Self::frame(MSG_NACK, |b| {
                b[2] = INPUT_MSG_VERSION;
                b[4..8].copy_from_slice(&sequence.to_le_bytes());
                b[8..10].copy_from_slice(&base_seq.to_le_bytes());
                b[10..18].copy_from_slice(&bits.to_le_bytes());
            }),
            InputMessage::AudioNack { sequence, base_seq, bits } => {
                Self::frame(MSG_AUDIO_NACK, |b| {
                    b[2] = INPUT_MSG_VERSION;
                    b[4..8].copy_from_slice(&sequence.to_le_bytes());
                    b[8..10].copy_from_slice(&base_seq.to_le_bytes());
                    b[10..18].copy_from_slice(&bits.to_le_bytes());
                })
            }
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.len() != PACKET_SIZE {
            return Err(DecodeError::InvalidLength(bytes.len()));
        }
        if bytes[0] != PACKET_MAGIC[0] || !Self::is_known_type(bytes[1]) {
            return Err(DecodeError::InvalidMagic([bytes[0], bytes[1]]));
        }
        if bytes[1] == MSG_PEN {
            return PenPacket::decode(bytes).map(InputMessage::Pen);
        }
        let expected = crc16_ccitt(&bytes[0..22]);
        let actual = u16::from_le_bytes([bytes[22], bytes[23]]);
        if expected != actual {
            return Err(DecodeError::CrcMismatch { expected, actual });
        }
        if bytes[2] != INPUT_MSG_VERSION {
            return Err(DecodeError::UnsupportedVersion(bytes[2]));
        }
        let seq = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let u16_at = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        let i16_at = |i: usize| i16::from_le_bytes([bytes[i], bytes[i + 1]]);
        Ok(match bytes[1] {
            MSG_TOUCH => {
                if bytes[12] >= MAX_TOUCH_SLOTS {
                    return Err(DecodeError::OutOfRange("touch slot"));
                }
                InputMessage::Touch(TouchPacket {
                    sequence: seq,
                    contact: bytes[3] & TOUCH_FLAG_CONTACT != 0,
                    frame_end: bytes[3] & TOUCH_FLAG_FRAME_END != 0,
                    cancel_all: bytes[3] & TOUCH_FLAG_CANCEL_ALL != 0,
                    touchpad: bytes[3] & TOUCH_FLAG_TOUCHPAD != 0,
                    x: u16_at(8),
                    y: u16_at(10),
                    slot: bytes[12],
                    major: bytes[13],
                })
            }
            MSG_KEY => {
                if bytes[3] > KEY_STATE_RELEASE_ALL {
                    return Err(DecodeError::OutOfRange("key state"));
                }
                InputMessage::Key(KeyPacket { sequence: seq, state: bytes[3], code: u16_at(8) })
            }
            MSG_GAMEPAD => {
                let pad = bytes[3] & 0x0F;
                if pad >= MAX_GAMEPADS {
                    return Err(DecodeError::OutOfRange("gamepad index"));
                }
                InputMessage::Gamepad(GamepadPacket {
                    sequence: seq,
                    pad,
                    disconnect: bytes[3] & GAMEPAD_FLAG_DISCONNECT != 0,
                    buttons: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
                    lx: i16_at(12),
                    ly: i16_at(14),
                    rx: i16_at(16),
                    ry: i16_at(18),
                    lt: bytes[20],
                    rt: bytes[21],
                })
            }
            MSG_KEYFRAME_REQ => InputMessage::KeyframeReq { sequence: seq },
            MSG_NACK | MSG_AUDIO_NACK => {
                let base_seq = u16_at(8);
                let bits = u64::from_le_bytes([
                    bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15], bytes[16],
                    bytes[17],
                ]);
                if bytes[1] == MSG_NACK {
                    InputMessage::Nack { sequence: seq, base_seq, bits }
                } else {
                    InputMessage::AudioNack { sequence: seq, base_seq, bits }
                }
            }
            _ => InputMessage::Mouse(MousePacket {
                sequence: seq,
                buttons: bytes[3],
                dx: i16_at(8),
                dy: i16_at(10),
                wheel_v: i16_at(12),
                wheel_h: i16_at(14),
            }),
        })
    }
}

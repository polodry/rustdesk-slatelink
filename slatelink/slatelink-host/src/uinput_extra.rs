//! Extra virtual devices: multi-touch screen, multi-touch touchpad, keyboard, relative mouse, and an absolute pointer
//! (used by the "mouse-style" pen so taps click in apps without tablet support).
//! All are standard evdev devices that libinput/Hyprland treat exactly like real hardware.

use anyhow::{Context, Result};
use evdev::{
    uinput::{VirtualDevice, VirtualDeviceBuilder},
    AbsInfo, AbsoluteAxisType, AttributeSet, BusType, EventType, InputEvent, InputId, Key,
    PropType, RelativeAxisType, UinputAbsSetup,
};

use crate::protocol::{
    GamepadPacket, KeyPacket, PAD_A, PAD_B, PAD_BACK, PAD_DPAD_DOWN, PAD_DPAD_LEFT,
    PAD_DPAD_RIGHT, PAD_DPAD_UP, PAD_GUIDE, PAD_LB, PAD_LS, PAD_RB, PAD_RS, PAD_SHARE, PAD_START, PAD_X,
    PAD_Y, MousePacket, TouchPacket, KEY_STATE_DOWN, KEY_STATE_RELEASE_ALL, KEY_STATE_UP,
    MAX_ABS_COORD, MAX_TOUCH_SLOTS, MOUSE_BTN_BACK, MOUSE_BTN_FORWARD, MOUSE_BTN_LEFT,
    MOUSE_BTN_MIDDLE, MOUSE_BTN_RIGHT,
};

const VENDOR: u16 = 0x056A;

fn abs(axis: AbsoluteAxisType, min: i32, max: i32, res: i32) -> UinputAbsSetup {
    UinputAbsSetup::new(axis, AbsInfo::new(0, min, max, 0, 0, res))
}

fn key_ev(key: Key, value: i32) -> InputEvent {
    InputEvent::new(EventType::KEY, key.0, value)
}

fn abs_ev(axis: AbsoluteAxisType, value: i32) -> InputEvent {
    InputEvent::new(EventType::ABSOLUTE, axis.0, value)
}

fn rel_ev(axis: RelativeAxisType, value: i32) -> InputEvent {
    InputEvent::new(EventType::RELATIVE, axis.0, value)
}

fn push_ev<const N: usize>(buf: &mut [InputEvent; N], len: &mut usize, ev: InputEvent) {
    if *len < N {
        buf[*len] = ev;
        *len += 1;
    }
}

fn syn_placeholder() -> InputEvent {
    InputEvent::new(EventType::SYNCHRONIZATION, 0, 0)
}

// ------------------------------------------------------------------------------------------
// Multi-touch screen / touchpad (Linux MT protocol type B)
// ------------------------------------------------------------------------------------------
//
// The touchpad variant is a standard (button-less clickpad) touchpad as far as libinput is
// concerned, so the PC treats the tablet glass like a laptop touchpad: tap-to-click, 2-finger tap
// = right click, 3-finger tap = middle click, 2-finger scroll, tap-and-drag, pinch, and every
// Hyprland `gesture` (3/4-finger swipes...) work natively and follow the Hyprland touchpad config.

pub struct VirtualTouchscreen {
    device: VirtualDevice,
    touchpad: bool,
    tracking: [Option<i32>; MAX_TOUCH_SLOTS as usize],
    positions: [(i32, i32); MAX_TOUCH_SLOTS as usize],
    next_id: i32,
    pending: Vec<InputEvent>,
    current_slot: i32,
}

impl VirtualTouchscreen {
    /// Direct touchscreen: fingers act where they touch (mapped to the streamed monitor).
    pub fn create() -> Result<Self> {
        Self::build(false)
    }

    /// Touchpad: fingers move the PC pointer relatively; libinput handles taps and gestures.
    pub fn create_touchpad() -> Result<Self> {
        Self::build(true)
    }

    fn build(touchpad: bool) -> Result<Self> {
        let max = MAX_ABS_COORD as i32;
        let mut keys = AttributeSet::<Key>::new();
        keys.insert(Key::BTN_TOUCH);
        let mut props = AttributeSet::<PropType>::new();
        if touchpad {
            // What udev/libinput look for in a multi-finger touchpad: finger-count tools,
            // a (never pressed) button and the pointer/buttonpad properties, not DIRECT.
            for k in [
                Key::BTN_LEFT,
                Key::BTN_TOOL_FINGER,
                Key::BTN_TOOL_DOUBLETAP,
                Key::BTN_TOOL_TRIPLETAP,
                Key::BTN_TOOL_QUADTAP,
                Key::BTN_TOOL_QUINTTAP,
            ] {
                keys.insert(k);
            }
            props.insert(PropType::POINTER);
            props.insert(PropType::BUTTONPAD);
        } else {
            props.insert(PropType::DIRECT);
        }
        let (name, product) = if touchpad {
            ("SlateLink Touchpad", 0x035A)
        } else {
            ("SlateLink Touchscreen", 0x0359)
        };
        // Tab S9 active area ~236.8 x 148.0 mm -> units per mm for 0..65535.
        let mut builder = VirtualDeviceBuilder::new()
            .context("Failed to open /dev/uinput for touch device")?
            .name(name)
            .input_id(InputId::new(BusType::BUS_USB, VENDOR, product, 1))
            .with_keys(&keys)?
            .with_properties(&props)?
            .with_absolute_axis(&abs(AbsoluteAxisType::ABS_X, 0, max, 277))?
            .with_absolute_axis(&abs(AbsoluteAxisType::ABS_Y, 0, max, 443))?
            .with_absolute_axis(&abs(AbsoluteAxisType::ABS_MT_SLOT, 0, MAX_TOUCH_SLOTS as i32 - 1, 0))?
            .with_absolute_axis(&abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, 0, 65535, 0))?
            .with_absolute_axis(&abs(AbsoluteAxisType::ABS_MT_POSITION_X, 0, max, 277))?
            .with_absolute_axis(&abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 0, max, 443))?;
        if !touchpad {
            // (No contact size on the touchpad: without matching device quirks libinput would
            // misread it for palm/thumb detection.)
            builder = builder.with_absolute_axis(&abs(AbsoluteAxisType::ABS_MT_TOUCH_MAJOR, 0, 255, 0))?;
        }
        let device = builder.build().context("Failed to build virtual touch device")?;
        Ok(Self {
            device,
            touchpad,
            tracking: [None; MAX_TOUCH_SLOTS as usize],
            positions: [(0, 0); MAX_TOUCH_SLOTS as usize],
            next_id: 1,
            pending: Vec::with_capacity(64),
            current_slot: -1,
        })
    }

    fn select_slot(&mut self, slot: i32) {
        if self.current_slot != slot {
            self.pending.push(abs_ev(AbsoluteAxisType::ABS_MT_SLOT, slot));
            self.current_slot = slot;
        }
    }

    fn lift_slot(&mut self, slot: usize) {
        if self.tracking[slot].take().is_some() {
            self.select_slot(slot as i32);
            self.pending.push(abs_ev(AbsoluteAxisType::ABS_MT_TRACKING_ID, -1));
        }
    }

    fn flush(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let first_active = self.tracking.iter().position(Option::is_some);
        self.pending.push(key_ev(Key::BTN_TOUCH, i32::from(first_active.is_some())));
        if self.touchpad {
            // Finger count, as real touchpads report it (drives libinput's tap/scroll/gestures).
            let n = self.tracking.iter().filter(|t| t.is_some()).count();
            for (key, count) in [
                (Key::BTN_TOOL_FINGER, 1),
                (Key::BTN_TOOL_DOUBLETAP, 2),
                (Key::BTN_TOOL_TRIPLETAP, 3),
                (Key::BTN_TOOL_QUADTAP, 4),
            ] {
                self.pending.push(key_ev(key, i32::from(n == count)));
            }
            self.pending.push(key_ev(Key::BTN_TOOL_QUINTTAP, i32::from(n >= 5)));
        }
        if let Some(i) = first_active {
            let (x, y) = self.positions[i];
            self.pending.push(abs_ev(AbsoluteAxisType::ABS_X, x));
            self.pending.push(abs_ev(AbsoluteAxisType::ABS_Y, y));
        }
        let events = std::mem::take(&mut self.pending);
        self.device.emit(&events)?;
        self.pending = events;
        self.pending.clear();
        Ok(())
    }

    pub fn handle(&mut self, t: &TouchPacket) -> Result<()> {
        if t.cancel_all {
            return self.release_all();
        }
        let slot = t.slot as usize;
        if t.contact {
            let (x, y) = (t.x as i32, t.y as i32);
            self.select_slot(slot as i32);
            if self.tracking[slot].is_none() {
                let id = self.next_id;
                self.next_id = if self.next_id >= 65535 { 1 } else { self.next_id + 1 };
                self.tracking[slot] = Some(id);
                self.pending.push(abs_ev(AbsoluteAxisType::ABS_MT_TRACKING_ID, id));
            }
            self.positions[slot] = (x, y);
            self.pending.push(abs_ev(AbsoluteAxisType::ABS_MT_POSITION_X, x));
            self.pending.push(abs_ev(AbsoluteAxisType::ABS_MT_POSITION_Y, y));
            if !self.touchpad {
                self.pending.push(abs_ev(AbsoluteAxisType::ABS_MT_TOUCH_MAJOR, t.major as i32));
            }
        } else {
            self.lift_slot(slot);
        }
        if t.frame_end {
            self.flush()?;
        }
        Ok(())
    }

    pub fn release_all(&mut self) -> Result<()> {
        for slot in 0..MAX_TOUCH_SLOTS as usize {
            self.lift_slot(slot);
        }
        self.flush()
    }

    pub fn any_active(&self) -> bool {
        self.tracking.iter().any(Option::is_some)
    }
}

// ------------------------------------------------------------------------------------------
// Keyboard
// ------------------------------------------------------------------------------------------

pub struct VirtualKeyboard {
    device: VirtualDevice,
    held: HeldKeys,
}

/// A key not re-confirmed this long is released (its key-up was lost). The tablet re-sends every
/// held key every 150 ms, so this tolerates several lost refreshes in a row.
pub const KEY_STALE: std::time::Duration = std::time::Duration::from_millis(1000);

/// Keyboard keys held for the tablet. Over Wi-Fi a lost key-up would leave a key (Ctrl, W, ...)
/// pressed for the whole session, so the tablet re-sends DOWN for every key it still holds;
/// a key that stops being refreshed is released. Tablet apps that never refresh (older builds)
/// never turn expiry on, so their long holds are not cut short.
#[derive(Default)]
pub struct HeldKeys {
    keys: Vec<(u16, std::time::Instant)>,
    refreshing: bool,
}

impl HeldKeys {
    pub fn contains(&self, code: u16) -> bool {
        self.keys.iter().any(|k| k.0 == code)
    }

    /// A DOWN: true if the key is newly pressed (emit it); a repeat just refreshes it.
    pub fn press(&mut self, code: u16) -> bool {
        let now = std::time::Instant::now();
        if let Some(k) = self.keys.iter_mut().find(|k| k.0 == code) {
            k.1 = now;
            self.refreshing = true;
            false
        } else {
            self.keys.push((code, now));
            true
        }
    }

    /// An UP: true if the key was held (emit it).
    pub fn release(&mut self, code: u16) -> bool {
        let before = self.keys.len();
        self.keys.retain(|k| k.0 != code);
        self.keys.len() != before
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Every held key, most recent first (release order).
    pub fn take_all(&mut self) -> Vec<u16> {
        self.keys.drain(..).rev().map(|k| k.0).collect()
    }

    /// Keys whose refreshes stopped: their release was lost.
    pub fn take_stale(&mut self) -> Vec<u16> {
        if !self.refreshing || self.keys.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.keys.retain(|k| {
            let stale = k.1.elapsed() > KEY_STALE;
            if stale {
                out.push(k.0);
            }
            !stale
        });
        out
    }
}

/// Highest standard keyboard code we expose (KEY_MICMUTE = 248).
const MAX_KEYBOARD_CODE: u16 = 248;

impl VirtualKeyboard {
    pub fn create() -> Result<Self> {
        let mut keys = AttributeSet::<Key>::new();
        for code in 1..=MAX_KEYBOARD_CODE {
            keys.insert(Key::new(code));
        }
        let device = VirtualDeviceBuilder::new()
            .context("Failed to open /dev/uinput for keyboard")?
            .name("SlateLink Keyboard")
            .input_id(InputId::new(BusType::BUS_USB, VENDOR, 0x035A, 1))
            .with_keys(&keys)?
            .build()
            .context("Failed to build virtual keyboard")?;
        Ok(Self { device, held: HeldKeys::default() })
    }

    pub fn handle(&mut self, k: &KeyPacket) -> Result<()> {
        match k.state {
            KEY_STATE_RELEASE_ALL => self.release_all(),
            KEY_STATE_DOWN | KEY_STATE_UP => {
                if k.code == 0 || k.code > MAX_KEYBOARD_CODE {
                    return Ok(());
                }
                let down = k.state == KEY_STATE_DOWN;
                // A repeated DOWN is the tablet's refresh of a held key; a stray UP is ignored.
                let changed = if down { self.held.press(k.code) } else { self.held.release(k.code) };
                if changed {
                    self.device.emit(&[key_ev(Key::new(k.code), i32::from(down))])?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub fn release_all(&mut self) -> Result<()> {
        let codes = self.held.take_all();
        self.emit_releases(&codes)
    }

    pub fn is_held(&self, code: u16) -> bool {
        self.held.contains(code)
    }

    pub fn any_held(&self) -> bool {
        !self.held.is_empty()
    }

    /// Release keys whose key-up was lost (see [`HeldKeys`]). Returns how many.
    pub fn expire_stale(&mut self) -> Result<usize> {
        let codes = self.held.take_stale();
        self.emit_releases(&codes)?;
        Ok(codes.len())
    }

    fn emit_releases(&mut self, codes: &[u16]) -> Result<()> {
        if codes.is_empty() {
            return Ok(());
        }
        let events: Vec<InputEvent> = codes.iter().map(|&c| key_ev(Key::new(c), 0)).collect();
        self.device.emit(&events)?;
        Ok(())
    }
}

// ------------------------------------------------------------------------------------------
// Relative mouse (with high-resolution wheel)
// ------------------------------------------------------------------------------------------

const MOUSE_BUTTONS: [(u8, Key); 5] = [
    (MOUSE_BTN_LEFT, Key::BTN_LEFT),
    (MOUSE_BTN_RIGHT, Key::BTN_RIGHT),
    (MOUSE_BTN_MIDDLE, Key::BTN_MIDDLE),
    (MOUSE_BTN_BACK, Key::BTN_SIDE),
    (MOUSE_BTN_FORWARD, Key::BTN_EXTRA),
];

pub struct VirtualMouse {
    device: VirtualDevice,
    buttons: u8,
    wheel_acc_v: i32,
    wheel_acc_h: i32,
}

impl VirtualMouse {
    pub fn create() -> Result<Self> {
        let mut keys = AttributeSet::<Key>::new();
        for (_, k) in MOUSE_BUTTONS {
            keys.insert(k);
        }
        let mut rel = AttributeSet::<RelativeAxisType>::new();
        for a in [
            RelativeAxisType::REL_X,
            RelativeAxisType::REL_Y,
            RelativeAxisType::REL_WHEEL,
            RelativeAxisType::REL_HWHEEL,
            RelativeAxisType::REL_WHEEL_HI_RES,
            RelativeAxisType::REL_HWHEEL_HI_RES,
        ] {
            rel.insert(a);
        }
        let device = VirtualDeviceBuilder::new()
            .context("Failed to open /dev/uinput for mouse")?
            .name("SlateLink Mouse")
            .input_id(InputId::new(BusType::BUS_USB, VENDOR, 0x035B, 1))
            .with_keys(&keys)?
            .with_relative_axes(&rel)?
            .build()
            .context("Failed to build virtual mouse")?;
        Ok(Self { device, buttons: 0, wheel_acc_v: 0, wheel_acc_h: 0 })
    }

    pub fn handle(&mut self, m: &MousePacket) -> Result<()> {
        let mut events = [syn_placeholder(); 11];
        let mut len = 0usize;
        if m.dx != 0 {
            push_ev(&mut events, &mut len, rel_ev(RelativeAxisType::REL_X, m.dx as i32));
        }
        if m.dy != 0 {
            push_ev(&mut events, &mut len, rel_ev(RelativeAxisType::REL_Y, m.dy as i32));
        }
        if m.wheel_v != 0 {
            push_ev(&mut events, &mut len, rel_ev(RelativeAxisType::REL_WHEEL_HI_RES, m.wheel_v as i32));
            self.wheel_acc_v += m.wheel_v as i32;
            let notches = self.wheel_acc_v / 120;
            if notches != 0 {
                push_ev(&mut events, &mut len, rel_ev(RelativeAxisType::REL_WHEEL, notches));
                self.wheel_acc_v -= notches * 120;
            }
        }
        if m.wheel_h != 0 {
            push_ev(&mut events, &mut len, rel_ev(RelativeAxisType::REL_HWHEEL_HI_RES, m.wheel_h as i32));
            self.wheel_acc_h += m.wheel_h as i32;
            let notches = self.wheel_acc_h / 120;
            if notches != 0 {
                push_ev(&mut events, &mut len, rel_ev(RelativeAxisType::REL_HWHEEL, notches));
                self.wheel_acc_h -= notches * 120;
            }
        }
        let changed = self.buttons ^ m.buttons;
        for (bit, key) in MOUSE_BUTTONS {
            if changed & bit != 0 {
                push_ev(&mut events, &mut len, key_ev(key, i32::from(m.buttons & bit != 0)));
            }
        }
        self.buttons = m.buttons;
        if len > 0 {
            self.device.emit(&events[..len])?;
        }
        Ok(())
    }

    pub fn release_all(&mut self) -> Result<()> {
        self.handle(&MousePacket { sequence: 0, buttons: 0, dx: 0, dy: 0, wheel_v: 0, wheel_h: 0 })
    }

    pub fn buttons(&self) -> u8 {
        self.buttons
    }
}

// ------------------------------------------------------------------------------------------
// Absolute pointer (mouse-style pen)
// ------------------------------------------------------------------------------------------

/// Absolute pointer spanning the whole Hyprland layout box (like a VM "tablet" mouse).
/// Callers convert tablet coordinates into layout coordinates, so it lands on any monitor.
pub struct VirtualAbsPointer {
    device: VirtualDevice,
    left: bool,
    right: bool,
}

impl VirtualAbsPointer {
    pub fn create() -> Result<Self> {
        let max = MAX_ABS_COORD as i32;
        let mut keys = AttributeSet::<Key>::new();
        keys.insert(Key::BTN_LEFT);
        keys.insert(Key::BTN_RIGHT);
        keys.insert(Key::BTN_MIDDLE);
        let device = VirtualDeviceBuilder::new()
            .context("Failed to open /dev/uinput for absolute pointer")?
            .name("SlateLink Pen Pointer")
            .input_id(InputId::new(BusType::BUS_USB, VENDOR, 0x035C, 1))
            .with_keys(&keys)?
            .with_absolute_axis(&abs(AbsoluteAxisType::ABS_X, 0, max, 0))?
            .with_absolute_axis(&abs(AbsoluteAxisType::ABS_Y, 0, max, 0))?
            .build()
            .context("Failed to build virtual absolute pointer")?;
        Ok(Self { device, left: false, right: false })
    }

    pub fn update(&mut self, x: i32, y: i32, left: bool, right: bool) -> Result<()> {
        let pos = [
            abs_ev(AbsoluteAxisType::ABS_X, x),
            abs_ev(AbsoluteAxisType::ABS_Y, y),
        ];
        // Move first, then press: click lands where the pen is.
        self.device.emit(&pos)?;
        if left != self.left || right != self.right {
            let mut btns = [syn_placeholder(); 2];
            let mut len = 0usize;
            if left != self.left {
                push_ev(&mut btns, &mut len, key_ev(Key::BTN_LEFT, i32::from(left)));
            }
            if right != self.right {
                push_ev(&mut btns, &mut len, key_ev(Key::BTN_RIGHT, i32::from(right)));
            }
            self.left = left;
            self.right = right;
            if len > 0 {
                self.device.emit(&btns[..len])?;
            }
        }
        Ok(())
    }

    pub fn release_buttons(&mut self) -> Result<()> {
        let mut events = Vec::new();
        if self.left {
            events.push(key_ev(Key::BTN_LEFT, 0));
        }
        if self.right {
            events.push(key_ev(Key::BTN_RIGHT, 0));
        }
        self.left = false;
        self.right = false;
        if !events.is_empty() {
            self.device.emit(&events)?;
        }
        Ok(())
    }
}

// ------------------------------------------------------------------------------------------
// Game controller
// ------------------------------------------------------------------------------------------
//
// Presents itself exactly like the kernel's xpad driver does for a wired Xbox Series X|S
// controller (same USB ids, event codes incl. KEY_RECORD for Share, and axis ranges), so SDL,
// Steam, Proton/Wine and games map it correctly with no configuration. systemd tags joysticks `uaccess`,
// so games of the logged-in user can open it; libinput ignores it (it's not a pointer).

const GAMEPAD_BUTTONS: [(u32, Key); 12] = [
    (PAD_A, Key::BTN_SOUTH),
    (PAD_B, Key::BTN_EAST),
    (PAD_X, Key::BTN_NORTH), // xpad reports the X button as BTN_X (= BTN_NORTH)
    (PAD_Y, Key::BTN_WEST),  // ... and Y as BTN_Y (= BTN_WEST)
    (PAD_LB, Key::BTN_TL),
    (PAD_RB, Key::BTN_TR),
    (PAD_BACK, Key::BTN_SELECT),
    (PAD_START, Key::BTN_START),
    (PAD_GUIDE, Key::BTN_MODE),
    (PAD_LS, Key::BTN_THUMBL),
    (PAD_RS, Key::BTN_THUMBR),
    (PAD_SHARE, Key::KEY_RECORD), // xpad's Share button
];

pub struct VirtualGamepad {
    device: VirtualDevice,
    last: GamepadPacket,
}

impl VirtualGamepad {
    pub fn create() -> Result<Self> {
        let mut keys = AttributeSet::<Key>::new();
        for (_, k) in GAMEPAD_BUTTONS {
            keys.insert(k);
        }
        // fuzz 0: no kernel smoothing (it would hold back small stick moves); flat 128 = xpad's
        // dead-zone hint, games apply their own.
        let stick = |axis| UinputAbsSetup::new(axis, AbsInfo::new(0, -32768, 32767, 0, 128, 0));
        let trigger = |axis| UinputAbsSetup::new(axis, AbsInfo::new(0, 0, 255, 0, 0, 0));
        let hat = |axis| UinputAbsSetup::new(axis, AbsInfo::new(0, -1, 1, 0, 0, 0));
        let device = VirtualDeviceBuilder::new()
            .context("Failed to open /dev/uinput for gamepad")?
            .name("Microsoft Xbox Series S|X Controller")
            .input_id(InputId::new(BusType::BUS_USB, 0x045E, 0x0B12, 0x0501))
            .with_keys(&keys)?
            .with_absolute_axis(&stick(AbsoluteAxisType::ABS_X))?
            .with_absolute_axis(&stick(AbsoluteAxisType::ABS_Y))?
            .with_absolute_axis(&stick(AbsoluteAxisType::ABS_RX))?
            .with_absolute_axis(&stick(AbsoluteAxisType::ABS_RY))?
            .with_absolute_axis(&trigger(AbsoluteAxisType::ABS_Z))?
            .with_absolute_axis(&trigger(AbsoluteAxisType::ABS_RZ))?
            .with_absolute_axis(&hat(AbsoluteAxisType::ABS_HAT0X))?
            .with_absolute_axis(&hat(AbsoluteAxisType::ABS_HAT0Y))?
            .build()
            .context("Failed to build virtual gamepad")?;
        Ok(Self { device, last: GamepadPacket::default() })
    }

    fn hat(buttons: u32, neg: u32, pos: u32) -> i32 {
        i32::from(buttons & pos != 0) - i32::from(buttons & neg != 0)
    }

    /// Emit only what changed since the last state, as one evdev frame (one SYN_REPORT).
    pub fn update(&mut self, g: &GamepadPacket) -> Result<()> {
        let old = self.last;
        let mut events = [syn_placeholder(); 24];
        let mut len = 0usize;
        let changed = old.buttons ^ g.buttons;
        if changed != 0 {
            for (bit, key) in GAMEPAD_BUTTONS {
                if changed & bit != 0 {
                    push_ev(&mut events, &mut len, key_ev(key, i32::from(g.buttons & bit != 0)));
                }
            }
        }
        let axes = [
            (AbsoluteAxisType::ABS_X, old.lx as i32, g.lx as i32),
            (AbsoluteAxisType::ABS_Y, old.ly as i32, g.ly as i32),
            (AbsoluteAxisType::ABS_RX, old.rx as i32, g.rx as i32),
            (AbsoluteAxisType::ABS_RY, old.ry as i32, g.ry as i32),
            (AbsoluteAxisType::ABS_Z, old.lt as i32, g.lt as i32),
            (AbsoluteAxisType::ABS_RZ, old.rt as i32, g.rt as i32),
            (
                AbsoluteAxisType::ABS_HAT0X,
                Self::hat(old.buttons, PAD_DPAD_LEFT, PAD_DPAD_RIGHT),
                Self::hat(g.buttons, PAD_DPAD_LEFT, PAD_DPAD_RIGHT),
            ),
            (
                AbsoluteAxisType::ABS_HAT0Y,
                Self::hat(old.buttons, PAD_DPAD_UP, PAD_DPAD_DOWN),
                Self::hat(g.buttons, PAD_DPAD_UP, PAD_DPAD_DOWN),
            ),
        ];
        for (axis, before, now) in axes {
            if before != now {
                push_ev(&mut events, &mut len, abs_ev(axis, now));
            }
        }
        self.last = *g;
        if len > 0 {
            self.device.emit(&events[..len])?; // appends SYN_REPORT
        }
        Ok(())
    }

    pub fn is_neutral(&self) -> bool {
        self.last.is_neutral()
    }

    /// Sticks centred, triggers and buttons released (the controller itself stays plugged in).
    pub fn neutral(&mut self) -> Result<()> {
        if self.is_neutral() {
            return Ok(());
        }
        let n = GamepadPacket { pad: self.last.pad, ..Default::default() };
        self.update(&n)
    }
}

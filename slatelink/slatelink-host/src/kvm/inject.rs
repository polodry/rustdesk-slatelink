//! Receiving side: virtual devices that replay a paired device's mouse and keyboard.
//!
//! The pointer is an absolute device (like a VM's "tablet" mouse): compositors map its range to
//! the whole layout, so positions sent by the controlling device land exactly where its shared
//! cursor is, with no acceleration drift between the two machines.

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use evdev::uinput::{VirtualDevice, VirtualDeviceBuilder};
use evdev::{
    AbsInfo, AbsoluteAxisType, AttributeSet, BusType, EventType, InputEvent, InputId, Key, RelativeAxisType,
    UinputAbsSetup,
};

use super::layout::{bbox, Rect};

const ABS_MAX: i32 = 65_535;
const VENDOR: u16 = 0x1209; // pid.codes test vendor, same as the other SlateLink devices
/// Highest keyboard code replayed (KEY_MICMUTE).
const MAX_KEY: u16 = 248;
/// Mouse buttons replayed (BTN_LEFT .. BTN_TASK).
const BUTTONS: [u16; 8] = [0x110, 0x111, 0x112, 0x113, 0x114, 0x115, 0x116, 0x117];

pub struct Injector {
    keyboard: VirtualDevice,
    pointer: VirtualDevice,
    /// Relative motion for pushing against a screen edge (absolute positions can reach an edge
    /// but never press past it, which edge/corner pressure features need).
    edge: VirtualDevice,
    push_acc: (f64, f64),
    gnome: bool,
    at_corner: bool,
    corner_pressed: bool,
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u16>,
    /// This device's monitors (own coordinates): the absolute range spans their bounding box.
    space: Rect,
    wheel_acc: (i32, i32),
}

fn key_ev(code: u16, down: bool) -> InputEvent {
    InputEvent::new(EventType::KEY, code, i32::from(down))
}

impl Injector {
    pub fn new(monitors: &[Rect]) -> Result<Self> {
        let mut keys = AttributeSet::<Key>::new();
        for code in 1..=MAX_KEY {
            keys.insert(Key::new(code));
        }
        let keyboard = VirtualDeviceBuilder::new()
            .context("opening /dev/uinput")?
            .name("SlateLink Shared Keyboard")
            .input_id(InputId::new(BusType::BUS_VIRTUAL, VENDOR, 0x0361, 1))
            .with_keys(&keys)?
            .build()
            .context("creating the shared keyboard")?;

        let mut btns = AttributeSet::<Key>::new();
        for b in BUTTONS {
            btns.insert(Key::new(b));
        }
        let mut rel = AttributeSet::<RelativeAxisType>::new();
        for a in [
            RelativeAxisType::REL_WHEEL,
            RelativeAxisType::REL_HWHEEL,
            RelativeAxisType::REL_WHEEL_HI_RES,
            RelativeAxisType::REL_HWHEEL_HI_RES,
        ] {
            rel.insert(a);
        }
        let axis = |a| UinputAbsSetup::new(a, AbsInfo::new(0, 0, ABS_MAX, 0, 0, 0));
        let pointer = VirtualDeviceBuilder::new()
            .context("opening /dev/uinput")?
            .name("SlateLink Shared Pointer")
            .input_id(InputId::new(BusType::BUS_VIRTUAL, VENDOR, 0x0362, 1))
            .with_keys(&btns)?
            .with_relative_axes(&rel)?
            .with_absolute_axis(&axis(AbsoluteAxisType::ABS_X))?
            .with_absolute_axis(&axis(AbsoluteAxisType::ABS_Y))?
            .build()
            .context("creating the shared pointer")?;
        let mut ekeys = AttributeSet::<Key>::new();
        ekeys.insert(Key::BTN_LEFT); // a pointer device needs a button to count as one
        let mut erel = AttributeSet::<RelativeAxisType>::new();
        erel.insert(RelativeAxisType::REL_X);
        erel.insert(RelativeAxisType::REL_Y);
        let edge = VirtualDeviceBuilder::new()
            .context("opening /dev/uinput")?
            .name("SlateLink Shared Pointer Edge")
            .input_id(InputId::new(BusType::BUS_VIRTUAL, VENDOR, 0x0364, 1))
            .with_keys(&ekeys)?
            .with_relative_axes(&erel)?
            .build()
            .context("creating the shared pointer edge device")?;
        let mut me = Self {
            keyboard,
            pointer,
            edge,
            push_acc: (0.0, 0.0),
            gnome: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default()
                .split(':').any(|d| d.eq_ignore_ascii_case("gnome")),
            at_corner: false,
            corner_pressed: false,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            space: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            wheel_acc: (0, 0),
        };
        me.set_monitors(monitors);
        Ok(me)
    }

    pub fn set_monitors(&mut self, monitors: &[Rect]) {
        self.at_corner = false;
        if let Some(b) = bbox(monitors) {
            if b.w >= 1.0 && b.h >= 1.0 {
                self.space = b;
            }
        }
    }

    /// Absolute pointer position in this device's own logical coordinates.
    pub fn move_to(&mut self, x: f64, y: f64) -> Result<()> {
        let s = self.space;
        // Mutter needs relative motion *into* its overview barrier. An absolute
        // warp to (0,0) can land beyond it. Approach from inside once, then let
        // the controller's real Push events build pressure without more warps.
        let corner = self.gnome && self.buttons.is_empty() && x == s.x && y == s.y;
        if corner && self.at_corner {
            return Ok(());
        }
        self.at_corner = corner;
        self.corner_pressed = false;
        let (x, y) = if corner { (x + 4.0, y + 4.0) } else { (x, y) };
        // Pixel centres: x in [s.x, s.right()) -> [0, ABS_MAX].
        let ax = (((x - s.x) / s.w) * ABS_MAX as f64).round().clamp(0.0, ABS_MAX as f64) as i32;
        let ay = (((y - s.y) / s.h) * ABS_MAX as f64).round().clamp(0.0, ABS_MAX as f64) as i32;
        self.pointer.emit(&[
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_X.0, ax),
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_Y.0, ay),
        ])?;
        if corner { self.emit_relative(-8.0, -8.0)?; }
        Ok(())
    }

    /// Relative push past the current edge (logical px; fractions carry over).
    pub fn push(&mut self, dx: f64, dy: f64) -> Result<()> {
        // Absolute positioning consumes most of the motion needed for Mutter's
        // pressure barrier. Restore it once, only on real outward pressure.
        if self.at_corner && !self.corner_pressed && self.buttons.is_empty()
            && dx <= 0.0 && dy <= 0.0 && dx + dy <= -1.0 {
            self.corner_pressed = true;
            return self.emit_relative(-130.0, -130.0);
        }
        self.emit_relative(dx, dy)
    }

    fn emit_relative(&mut self, dx: f64, dy: f64) -> Result<()> {
        self.push_acc.0 += dx;
        self.push_acc.1 += dy;
        let (ix, iy) = (self.push_acc.0.trunc() as i32, self.push_acc.1.trunc() as i32);
        self.push_acc.0 -= ix as f64;
        self.push_acc.1 -= iy as f64;
        let mut evs = Vec::with_capacity(2);
        if ix != 0 {
            evs.push(InputEvent::new(EventType::RELATIVE, RelativeAxisType::REL_X.0, ix));
        }
        if iy != 0 {
            evs.push(InputEvent::new(EventType::RELATIVE, RelativeAxisType::REL_Y.0, iy));
        }
        if !evs.is_empty() {
            self.edge.emit(&evs)?;
        }
        Ok(())
    }

    pub fn button(&mut self, code: u16, down: bool) -> Result<()> {
        if !BUTTONS.contains(&code) || down == self.buttons.contains(&code) {
            return Ok(()); // unknown, or already in that state (duplicate datagram)
        }
        if down {
            self.buttons.insert(code);
        } else {
            self.buttons.remove(&code);
        }
        self.pointer.emit(&[key_ev(code, down)])?;
        Ok(())
    }

    pub fn key(&mut self, code: u16, down: bool) -> Result<()> {
        if code == 0 || code > MAX_KEY || down == self.keys.contains(&code) {
            return Ok(());
        }
        if down {
            self.keys.insert(code);
        } else {
            self.keys.remove(&code);
        }
        self.keyboard.emit(&[key_ev(code, down)])?;
        Ok(())
    }

    /// Hi-res wheel units (120 per notch); positive v = up, positive h = right.
    pub fn scroll(&mut self, v: i32, h: i32) -> Result<()> {
        let mut evs = Vec::with_capacity(4);
        if v != 0 {
            evs.push(InputEvent::new(EventType::RELATIVE, RelativeAxisType::REL_WHEEL_HI_RES.0, v));
            self.wheel_acc.0 += v;
            let notches = self.wheel_acc.0 / 120;
            if notches != 0 {
                evs.push(InputEvent::new(EventType::RELATIVE, RelativeAxisType::REL_WHEEL.0, notches));
                self.wheel_acc.0 -= notches * 120;
            }
        }
        if h != 0 {
            evs.push(InputEvent::new(EventType::RELATIVE, RelativeAxisType::REL_HWHEEL_HI_RES.0, h));
            self.wheel_acc.1 += h;
            let notches = self.wheel_acc.1 / 120;
            if notches != 0 {
                evs.push(InputEvent::new(EventType::RELATIVE, RelativeAxisType::REL_HWHEEL.0, notches));
                self.wheel_acc.1 -= notches * 120;
            }
        }
        if !evs.is_empty() {
            self.pointer.emit(&evs)?;
        }
        Ok(())
    }

    /// Make the held keys/buttons exactly `keys`/`buttons` (the controller's periodic snapshot).
    pub fn reconcile(&mut self, keys: &[u16], buttons: &[u16]) -> Result<()> {
        let want_k: BTreeSet<u16> = keys.iter().copied().filter(|&k| k != 0 && k <= MAX_KEY).collect();
        let want_b: BTreeSet<u16> = buttons.iter().copied().filter(|b| BUTTONS.contains(b)).collect();
        for k in self.keys.difference(&want_k).copied().collect::<Vec<_>>() {
            self.key(k, false)?;
        }
        for b in self.buttons.difference(&want_b).copied().collect::<Vec<_>>() {
            self.button(b, false)?;
        }
        for k in want_k.difference(&self.keys.clone()).copied().collect::<Vec<_>>() {
            self.key(k, true)?;
        }
        for b in want_b.difference(&self.buttons.clone()).copied().collect::<Vec<_>>() {
            self.button(b, true)?;
        }
        Ok(())
    }

    pub fn release_all(&mut self) -> Result<()> {
        self.reconcile(&[], &[])?;
        self.wheel_acc = (0, 0);
        Ok(())
    }

    pub fn anything_held(&self) -> bool {
        !self.keys.is_empty() || !self.buttons.is_empty()
    }
}

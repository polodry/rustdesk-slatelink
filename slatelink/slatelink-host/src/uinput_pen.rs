//! CachyOS Linux kernel (linux-cachyos 6.12+) uinput virtual Wacom-class digitizer.
//! Exposes full ABS_X/Y, 4096-level ABS_PRESSURE, ABS_TILT_X/Y, ABS_DISTANCE,
//! hover proximity, barrel buttons, and eraser to Hyprland/libinput tablet-v2.

use anyhow::{Context, Result};
use clap::ValueEnum;
use evdev::{
    uinput::{VirtualDevice, VirtualDeviceBuilder},
    AbsInfo, AbsoluteAxisType, AttributeSet, BusType, EventType, InputEvent, InputId, Key,
    PropType, UinputAbsSetup,
};

use crate::hypr_ipc::SharedHyprState;
use crate::uinput_extra::VirtualAbsPointer;
use crate::protocol::{
    apply_pressure_curve, PenPacket, PressurePreset, MAX_ABS_COORD, MAX_WACOM_PRESSURE,
};

#[derive(Debug, Clone, Copy)]
pub struct StylusCalibration {
    pub pressure_preset: PressurePreset,
    pub pressure_gamma: f32,
    pub tilt_scale: f32,
    pub invert_tilt_x: bool,
    pub invert_tilt_y: bool,
}

impl Default for StylusCalibration {
    fn default() -> Self {
        Self {
            pressure_preset: PressurePreset::Linear,
            pressure_gamma: 1.00,
            tilt_scale: 1.00,
            invert_tilt_x: false,
            invert_tilt_y: false,
        }
    }
}

impl StylusCalibration {
    pub fn map_tilt(&self, tilt_x: i8, tilt_y: i8) -> (i32, i32) {
        let tx = ((tilt_x as f32)
            * self.tilt_scale
            * if self.invert_tilt_x { -1.0 } else { 1.0 })
        .round()
        .clamp(-90.0, 90.0) as i32;
        let ty = ((tilt_y as f32)
            * self.tilt_scale
            * if self.invert_tilt_y { -1.0 } else { 1.0 })
        .round()
        .clamp(-90.0, 90.0) as i32;
        (tx, ty)
    }
}


/// What the S-Pen side (barrel) button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PenButtonAction {
    /// Forward as a normal stylus button (BTN_STYLUS — most apps treat it as right-click).
    Stylus,
    /// Press a keyboard key / shortcut (e.g. `e` for the Excalidraw eraser).
    Key,
    /// Turn the pen into the eraser tool while the button is held (Krita, GIMP, Xournal++).
    Eraser,
    /// Ignore the button completely.
    Disabled,
}

/// How a mapped key is pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PenKeyMode {
    /// Key goes down when the button is pressed and up when it is released.
    Hold,
    /// Tap the key on press; tap the optional "release key" when the button is let go.
    Tap,
}

/// How pen input is delivered to the desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PenMode {
    /// Drawing tablet in drawing apps (pressure/tilt), mouse-style everywhere else.
    Auto,
    /// Always a drawing tablet (pressure/tilt). Taps only click in tablet-aware apps.
    Tablet,
    /// Always a mouse: taps click everywhere, no pressure.
    Mouse,
}

/// Default "drawing apps" for Auto mode (case-insensitive substring of the window class).
pub const DEFAULT_TABLET_APPS: &str =
    "krita,gimp,inkscape,xournal,rnote,mypaint,blender,obsidian,pinta,drawpile,aseprite,libresprite,pencil2d,opentoonz,synfig,godot,darktable";

#[derive(Debug, Clone)]
pub struct PenRouting {
    pub mode: PenMode,
    pub tablet_apps: Vec<String>,
    pub hypr: Option<SharedHyprState>,
    /// Hyprland output the tablet maps to ("all" = whole layout).
    pub output: Option<String>,
}

impl Default for PenRouting {
    fn default() -> Self {
        Self { mode: PenMode::Tablet, tablet_apps: Vec::new(), hypr: None, output: None }
    }
}

pub fn parse_app_list(spec: &str) -> Vec<String> {
    spec.split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

#[derive(Debug, Clone)]
pub struct PenButtonConfig {
    pub action: PenButtonAction,
    pub mode: PenKeyMode,
    pub press_combo: Vec<Key>,
    pub release_combo: Vec<Key>,
}

impl Default for PenButtonConfig {
    fn default() -> Self {
        Self {
            action: PenButtonAction::Stylus,
            mode: PenKeyMode::Tap,
            press_combo: Vec::new(),
            release_combo: Vec::new(),
        }
    }
}

/// Parse a human shortcut like `e`, `ctrl+z`, `shift+F5`, `super+space` into evdev keys.
/// Modifiers come first so they are pressed before (and released after) the main key.
pub fn parse_key_combo(spec: &str) -> Result<Vec<Key>> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Ok(Vec::new());
    }
    let mut keys = Vec::new();
    for raw in spec.split('+') {
        let part = raw.trim();
        anyhow::ensure!(!part.is_empty(), "empty key in combo '{}'", spec);
        let lower = part.to_ascii_lowercase();
        let name: String = match lower.as_str() {
            "ctrl" | "control" | "lctrl" => "KEY_LEFTCTRL".into(),
            "rctrl" => "KEY_RIGHTCTRL".into(),
            "shift" | "lshift" => "KEY_LEFTSHIFT".into(),
            "rshift" => "KEY_RIGHTSHIFT".into(),
            "alt" | "lalt" => "KEY_LEFTALT".into(),
            "altgr" | "ralt" => "KEY_RIGHTALT".into(),
            "super" | "meta" | "win" | "cmd" | "mod" => "KEY_LEFTMETA".into(),
            "esc" | "escape" => "KEY_ESC".into(),
            "enter" | "return" => "KEY_ENTER".into(),
            "del" => "KEY_DELETE".into(),
            "bksp" => "KEY_BACKSPACE".into(),
            "pgup" => "KEY_PAGEUP".into(),
            "pgdn" | "pgdown" => "KEY_PAGEDOWN".into(),
            "[" => "KEY_LEFTBRACE".into(),
            "]" => "KEY_RIGHTBRACE".into(),
            "-" => "KEY_MINUS".into(),
            "=" => "KEY_EQUAL".into(),
            "," => "KEY_COMMA".into(),
            "." => "KEY_DOT".into(),
            "/" => "KEY_SLASH".into(),
            ";" => "KEY_SEMICOLON".into(),
            "'" => "KEY_APOSTROPHE".into(),
            "`" => "KEY_GRAVE".into(),
            "\\" => "KEY_BACKSLASH".into(),
            other if other.starts_with("key_") => other.to_ascii_uppercase(),
            other => format!("KEY_{}", other.to_ascii_uppercase()),
        };
        let key: Key = name
            .parse()
            .map_err(|_| anyhow::anyhow!("unknown key '{}' in combo '{}'", part, spec))?;
        keys.push(key);
    }
    let is_modifier = |k: &Key| {
        matches!(
            *k,
            Key::KEY_LEFTCTRL
                | Key::KEY_RIGHTCTRL
                | Key::KEY_LEFTSHIFT
                | Key::KEY_RIGHTSHIFT
                | Key::KEY_LEFTALT
                | Key::KEY_RIGHTALT
                | Key::KEY_LEFTMETA
                | Key::KEY_RIGHTMETA
        )
    };
    keys.sort_by_key(|k| !is_modifier(k));
    Ok(keys)
}

pub struct VirtualSPen {
    device: VirtualDevice,
    keyboard: Option<VirtualDevice>,
    pointer: Option<VirtualAbsPointer>,
    routing: PenRouting,
    /// Current delivery for this hover session: true = mouse-style, false = tablet.
    mouse_active: bool,
    calibration: StylusCalibration,
    buttons: PenButtonConfig,
    in_range: bool,
    touching: bool,
    eraser_tool: bool,
    button_down: bool,
    hold_keys_down: bool,
}

fn key_events(keys: &[Key], value: i32) -> Vec<InputEvent> {
    let iter: Box<dyn Iterator<Item = &Key>> = if value == 0 {
        Box::new(keys.iter().rev())
    } else {
        Box::new(keys.iter())
    };
    iter.map(|k| InputEvent::new(EventType::KEY, k.0, value)).collect()
}

impl VirtualSPen {
    pub fn create(calibration: StylusCalibration) -> Result<Self> {
        Self::create_with_buttons(calibration, PenButtonConfig::default())
    }

    pub fn create_with_buttons(
        calibration: StylusCalibration,
        buttons: PenButtonConfig,
    ) -> Result<Self> {
        Self::create_full(calibration, buttons, PenRouting::default())
    }

    pub fn create_full(
        calibration: StylusCalibration,
        buttons: PenButtonConfig,
        routing: PenRouting,
    ) -> Result<Self> {
        let pointer = if routing.mode == PenMode::Tablet {
            None
        } else {
            Some(VirtualAbsPointer::create()?)
        };
        let mut keys = AttributeSet::<Key>::new();
        keys.insert(Key::BTN_TOOL_PEN);
        keys.insert(Key::BTN_TOOL_RUBBER);
        keys.insert(Key::BTN_TOUCH);
        keys.insert(Key::BTN_STYLUS);
        keys.insert(Key::BTN_STYLUS2);

        let mut props = AttributeSet::<PropType>::new();
        // INPUT_PROP_DIRECT tells Hyprland & libinput this is a screen-mapped pen display
        props.insert(PropType::DIRECT);

        // Galaxy Tab S9 11" active AMOLED area: ~236.8mm x 148.0mm
        let abs_x = UinputAbsSetup::new(
            AbsoluteAxisType::ABS_X,
            AbsInfo::new(0, 0, MAX_ABS_COORD as i32, 0, 0, 277),
        );
        let abs_y = UinputAbsSetup::new(
            AbsoluteAxisType::ABS_Y,
            AbsInfo::new(0, 0, MAX_ABS_COORD as i32, 0, 0, 443),
        );
        let abs_pressure = UinputAbsSetup::new(
            AbsoluteAxisType::ABS_PRESSURE,
            AbsInfo::new(0, 0, MAX_WACOM_PRESSURE as i32, 0, 0, 0),
        );
        let abs_tilt_x = UinputAbsSetup::new(
            AbsoluteAxisType::ABS_TILT_X,
            AbsInfo::new(0, -90, 90, 0, 0, 57),
        );
        let abs_tilt_y = UinputAbsSetup::new(
            AbsoluteAxisType::ABS_TILT_Y,
            AbsInfo::new(0, -90, 90, 0, 0, 57),
        );
        let abs_distance = UinputAbsSetup::new(
            AbsoluteAxisType::ABS_DISTANCE,
            AbsInfo::new(0, 0, 255, 0, 0, 0),
        );

        let device = VirtualDeviceBuilder::new()
            .context("Failed to open /dev/uinput (verify udev rule / group permissions)")?
            .name("SlateLink S-Pen Digitizer")
            .input_id(InputId::new(BusType::BUS_USB, 0x056A, 0x0357, 1))
            .with_keys(&keys)?
            .with_properties(&props)?
            .with_absolute_axis(&abs_x)?
            .with_absolute_axis(&abs_y)?
            .with_absolute_axis(&abs_pressure)?
            .with_absolute_axis(&abs_tilt_x)?
            .with_absolute_axis(&abs_tilt_y)?
            .with_absolute_axis(&abs_distance)?
            .build()
            .context("Failed to build virtual uinput stylus device")?;

        // Separate tiny keyboard device for the S-Pen button shortcut (only when needed).
        let keyboard = if buttons.action == PenButtonAction::Key
            && !(buttons.press_combo.is_empty() && buttons.release_combo.is_empty())
        {
            let mut kb_keys = AttributeSet::<Key>::new();
            for k in buttons.press_combo.iter().chain(buttons.release_combo.iter()) {
                kb_keys.insert(*k);
            }
            Some(
                VirtualDeviceBuilder::new()
                    .context("Failed to open /dev/uinput for S-Pen button keyboard")?
                    .name("SlateLink S-Pen Button Keys")
                    .input_id(InputId::new(BusType::BUS_VIRTUAL, 0x056A, 0x0358, 1))
                    .with_keys(&kb_keys)?
                    .build()
                    .context("Failed to build S-Pen button keyboard device")?,
            )
        } else {
            None
        };

        Ok(Self {
            device,
            keyboard,
            pointer,
            mouse_active: routing.mode == PenMode::Mouse,
            routing,
            calibration,
            buttons,
            in_range: false,
            touching: false,
            eraser_tool: false,
            button_down: false,
            hold_keys_down: false,
        })
    }

    fn handle_button_edge(&mut self, pressed: bool) -> Result<()> {
        if pressed == self.button_down {
            return Ok(());
        }
        self.button_down = pressed;
        if self.buttons.action != PenButtonAction::Key {
            return Ok(());
        }
        let Some(kb) = self.keyboard.as_mut() else {
            return Ok(());
        };
        match (self.buttons.mode, pressed) {
            (PenKeyMode::Hold, true) => {
                if !self.buttons.press_combo.is_empty() {
                    kb.emit(&key_events(&self.buttons.press_combo, 1))?;
                    self.hold_keys_down = true;
                }
            }
            (PenKeyMode::Hold, false) => {
                if self.hold_keys_down {
                    kb.emit(&key_events(&self.buttons.press_combo, 0))?;
                    self.hold_keys_down = false;
                }
            }
            (PenKeyMode::Tap, true) => {
                if !self.buttons.press_combo.is_empty() {
                    kb.emit(&key_events(&self.buttons.press_combo, 1))?;
                    kb.emit(&key_events(&self.buttons.press_combo, 0))?;
                }
            }
            (PenKeyMode::Tap, false) => {
                if !self.buttons.release_combo.is_empty() {
                    kb.emit(&key_events(&self.buttons.release_combo, 1))?;
                    kb.emit(&key_events(&self.buttons.release_combo, 0))?;
                }
            }
        }
        Ok(())
    }

    fn wants_mouse(&self) -> bool {
        match self.routing.mode {
            PenMode::Tablet => false,
            PenMode::Mouse => true,
            PenMode::Auto => {
                let class = self
                    .routing
                    .hypr
                    .as_ref()
                    .and_then(|h| h.read().ok().map(|s| s.active_class.to_ascii_lowercase()))
                    .unwrap_or_default();
                !(!class.is_empty() && self.routing.tablet_apps.iter().any(|a| class.contains(a.as_str())))
            }
        }
    }

    /// Map normalized tablet coordinates (0..65535) to the absolute pointer's range, which
    /// spans Hyprland's whole layout box, via the target monitor's rectangle.
    fn pointer_coords(&self, x: u16, y: u16) -> (i32, i32) {
        let max = MAX_ABS_COORD as f64;
        let geo = self.routing.hypr.as_ref().and_then(|h| {
            let s = h.read().ok()?;
            Some((s.target_rect(self.routing.output.as_deref())?, s.layout_box()?))
        });
        let (nx, ny) = (x as f64 / max, y as f64 / max);
        let Some(((rx, ry, rw, rh), (bx, by, bw, bh))) = geo else {
            return (x as i32, y as i32);
        };
        let gx = rx + nx * rw;
        let gy = ry + ny * rh;
        (
            (((gx - bx) / bw) * max).round().clamp(0.0, max) as i32,
            (((gy - by) / bh) * max).round().clamp(0.0, max) as i32,
        )
    }

    fn emit_mouse(&mut self, pkt: &PenPacket, touch: bool, right: bool) -> Result<()> {
        let (x, y) = self.pointer_coords(pkt.x, pkt.y);
        if let Some(ptr) = self.pointer.as_mut() {
            if pkt.flags.in_range {
                ptr.update(x, y, touch, right)?;
            } else {
                ptr.release_buttons()?;
            }
        }
        Ok(())
    }

    pub fn emit_packet(&mut self, pkt: &PenPacket) -> Result<()> {
        let in_range = pkt.flags.in_range;
        let touch = in_range && pkt.flags.tip_contact;
        let shaped_pressure = if touch {
            apply_pressure_curve(
                pkt.pressure,
                self.calibration.pressure_preset,
                self.calibration.pressure_gamma,
            )
            .max(1)
        } else {
            0
        };
        let (tilt_x, tilt_y) = self.calibration.map_tilt(pkt.tilt_x, pkt.tilt_y);
        let distance = if touch { 0 } else { pkt.distance as i32 };

        // --- Side button ---
        let raw_button_pressed = in_range && pkt.flags.barrel_primary;
        // Keep barrel-button state independent from pen proximity/contact. Android can clear
        // buttonState on HOVER_EXIT as the pen lifts to reposition; that is not a physical
        // button release and must not send the mapped release shortcut (P).
        let button_pressed = raw_button_pressed || (!in_range && self.button_down);
        self.handle_button_edge(button_pressed)?;
        let (btn_stylus, eraser_requested) = match self.buttons.action {
            PenButtonAction::Stylus => (button_pressed, false),
            PenButtonAction::Eraser => (false, button_pressed),
            PenButtonAction::Key | PenButtonAction::Disabled => (false, false),
        };

        // Only switch pen <-> eraser while the tip is lifted, never mid-stroke.
        if !touch || !self.touching {
            self.eraser_tool = pkt.flags.eraser_active || eraser_requested;
        }

        // --- Tablet vs mouse-style delivery (re-evaluated only between strokes) ---
        if self.pointer.is_some() && !self.touching && !touch {
            let want_mouse = self.wants_mouse();
            if want_mouse != self.mouse_active {
                if self.mouse_active {
                    if let Some(ptr) = self.pointer.as_mut() {
                        ptr.release_buttons()?;
                    }
                } else {
                    self.release_tablet()?;
                }
                self.mouse_active = want_mouse;
            }
        }
        if self.mouse_active && self.pointer.is_some() {
            let right = self.buttons.action == PenButtonAction::Stylus && button_pressed;
            return self.emit_mouse(pkt, touch, right);
        }

        let axes = [
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_X.0, pkt.x as i32),
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_Y.0, pkt.y as i32),
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_TILT_X.0, tilt_x),
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_TILT_Y.0, tilt_y),
        ];

        if !in_range {
            // Leaving proximity: lift the tip in its own frame first, then leave proximity, so
            // every compositor/toolkit sees a clean "up" before "proximity out".
            if self.in_range {
                self.release_tablet()?;
            }
            return Ok(());
        }

        let (tool_pen, tool_rubber) = if self.eraser_tool { (0, 1) } else { (1, 0) };

        if !self.in_range {
            // Entering proximity: announce the tool + position before any contact.
            let prox_frame = [
                axes[0],
                axes[1],
                axes[2],
                axes[3],
                InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_DISTANCE.0, distance.max(1)),
                InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_PRESSURE.0, 0),
                InputEvent::new(EventType::KEY, Key::BTN_TOOL_PEN.0, tool_pen),
                InputEvent::new(EventType::KEY, Key::BTN_TOOL_RUBBER.0, tool_rubber),
            ];
            self.device.emit(&prox_frame)?;
        }

        let sample_frame = [
            axes[0],
            axes[1],
            axes[2],
            axes[3],
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_PRESSURE.0, shaped_pressure as i32),
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_DISTANCE.0, distance),
            InputEvent::new(EventType::KEY, Key::BTN_TOOL_PEN.0, tool_pen),
            InputEvent::new(EventType::KEY, Key::BTN_TOOL_RUBBER.0, tool_rubber),
            InputEvent::new(EventType::KEY, Key::BTN_TOUCH.0, i32::from(touch)),
            InputEvent::new(EventType::KEY, Key::BTN_STYLUS.0, i32::from(btn_stylus)),
            InputEvent::new(
                EventType::KEY,
                Key::BTN_STYLUS2.0,
                i32::from(pkt.flags.barrel_secondary),
            ),
        ];
        self.device.emit(&sample_frame)?;
        self.in_range = true;
        self.touching = touch;
        Ok(())
    }

    /// Lift + leave proximity on every output path (tablet and mouse-style). Invoked on
    /// watchdog timeout, disconnect or shutdown so a dropped link never leaves a button down.
    pub fn release_all(&mut self) -> Result<()> {
        if let Some(ptr) = self.pointer.as_mut() {
            ptr.release_buttons()?;
        }
        // A side-button shortcut held in "hold" mode must not stay pressed when the link drops
        // (no tap-mode release shortcut either: losing the link isn't the user letting go).
        if self.hold_keys_down {
            if let Some(kb) = self.keyboard.as_mut() {
                kb.emit(&key_events(&self.buttons.press_combo, 0))?;
            }
            self.hold_keys_down = false;
        }
        self.button_down = false;
        self.release_tablet()
    }

    fn release_tablet(&mut self) -> Result<()> {
        if !self.in_range {
            return Ok(());
        }
        self.device.emit(&[
            InputEvent::new(EventType::KEY, Key::BTN_TOUCH.0, 0),
            InputEvent::new(EventType::KEY, Key::BTN_STYLUS.0, 0),
            InputEvent::new(EventType::KEY, Key::BTN_STYLUS2.0, 0),
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_PRESSURE.0, 0),
        ])?;
        self.device.emit(&[
            InputEvent::new(EventType::KEY, Key::BTN_TOOL_PEN.0, 0),
            InputEvent::new(EventType::KEY, Key::BTN_TOOL_RUBBER.0, 0),
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_DISTANCE.0, 255),
        ])?;
        self.in_range = false;
        self.touching = false;
        Ok(())
    }
}

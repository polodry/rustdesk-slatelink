//! Raw touchpad forwarding, so the device under the shared pointer gets the touchpad itself:
//! gestures (3/4-finger swipes, pinch), two-finger scrolling, tap-to-click and its own pointer
//! acceleration all work exactly as with a built-in touchpad.
//!
//! Sharing side: while another device is driven, this PC's touchpad is grabbed (EVIOCGRAB: the
//! local compositor sees nothing, so its own gestures can't fire) and every event frame is sent
//! on. Receiving side: a virtual touchpad with the same axes, ranges and resolution replays the
//! frames, and the local libinput interprets them like a real one.

use std::path::PathBuf;

use anyhow::{Context, Result};
use evdev::uinput::{VirtualDevice, VirtualDeviceBuilder};
use evdev::{
    AbsInfo, AbsoluteAxisType, AttributeSet, BusType, Device, EventType, InputEvent, InputId, Key, PropType,
    UinputAbsSetup,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

/// What a receiver needs to build a matching virtual touchpad.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TouchpadDesc {
    /// (axis code, min, max, resolution)
    pub axes: Vec<(u16, i32, i32, i32)>,
    pub keys: Vec<u16>,
    pub props: Vec<u16>,
}

/// One event frame (everything up to a SYN_REPORT): (type, code, value).
pub type Frame = Vec<(u16, u16, i32)>;

/// Find this PC's touchpad (multi-touch, finger tool, pointer property). None if there is
/// none, or it can't be opened (the user needs read access, e.g. the `input` group).
pub fn find_touchpad() -> Option<(PathBuf, TouchpadDesc)> {
    for (path, dev) in evdev::enumerate() {
        let Some(abs) = dev.supported_absolute_axes() else { continue };
        let keys = dev.supported_keys();
        // Never a virtual device (e.g. SlateLink's own "Shared Touchpad" replaying another PC's).
        if dev.input_id().bus_type() == BusType::BUS_VIRTUAL || dev.input_id().vendor() == VENDOR {
            continue;
        }
        let is_touchpad = abs.contains(AbsoluteAxisType::ABS_MT_POSITION_X)
            && keys.is_some_and(|k| k.contains(Key::BTN_TOOL_FINGER))
            && dev.properties().contains(PropType::POINTER);
        if !is_touchpad {
            continue;
        }
        let Ok(state) = dev.get_abs_state() else { continue };
        let axes = abs
            .iter()
            .map(|a| {
                let i = &state[a.0 as usize];
                (a.0, i.minimum, i.maximum, i.resolution)
            })
            .collect();
        let keys = keys.map(|k| k.iter().map(|k| k.code()).collect()).unwrap_or_default();
        let props = dev.properties().iter().map(|p| p.0).collect();
        info!(device = dev.name().unwrap_or("?"), path = %path.display(), "Touchpad found: gestures can be shared");
        return Some((path, TouchpadDesc { axes, keys, props }));
    }
    None
}

/// EBUSY retries (20 ms apart) while a previous grab winds down.
const GRAB_RETRIES: u32 = 50;

/// A running grab of the touchpad: frames arrive on the receiver until it's dropped/stopped.
pub struct Grab {
    stop: Option<oneshot::Sender<()>>,
}

impl Grab {
    /// Grab `path` and stream its frames. The grab ends when this is dropped. If a finger is
    /// on the touchpad right now (the stroke that carried the pointer across), the grab waits
    /// until it lifts: grabbing mid-touch would leave the local compositor thinking a finger
    /// is still down. That stroke keeps moving the shared pointer the normal way meanwhile.
    pub fn start(path: PathBuf, frames: mpsc::Sender<Frame>) -> Result<Self> {
        let dev = Device::open(&path).with_context(|| format!("opening {}", path.display()))?;
        let touching = dev.get_key_state().map(|k| k.contains(Key::BTN_TOUCH)).unwrap_or(false);
        let mut stream = dev.into_event_stream().context("touchpad event stream")?;
        let mut grabbed = false;
        // The previous grab (another peer) may still be letting go (it waits up to 100 ms, or
        // for a finger to lift): EBUSY then means "try again shortly", not failure.
        let mut busy_retries = 0u32;
        if !touching {
            match stream.device_mut().grab() {
                Ok(()) => grabbed = true,
                Err(e) if e.raw_os_error() == Some(libc::EBUSY) => busy_retries = GRAB_RETRIES,
                Err(e) => return Err(e).context("grabbing the touchpad"),
            }
        }
        let (stop_tx, mut stop_rx) = oneshot::channel();
        tokio::spawn(async move {
            let mut frame: Frame = Vec::with_capacity(32);
            let mut lifted = false;
            // A finger is on the pad (as forwarded); and once told to stop: forward nothing more
            // but keep the grab until that finger lifts (at most 30 s), so the local compositor
            // never gets the middle of a touch it didn't see start.
            let mut touching = false;
            let mut stopping: Option<tokio::time::Instant> = None;
            loop {
                if let Some(deadline) = stopping {
                    if !touching || tokio::time::Instant::now() >= deadline {
                        break;
                    }
                }
                tokio::select! {
                    _ = &mut stop_rx, if stopping.is_none() => {
                        // Keep the touchpad until every finger is up: released mid-touch, the
                        // compositor sees fingers it never saw land and its gesture tracking
                        // breaks (all gestures dead until the device is reset). The bound only
                        // covers a sensor that never reports the lift.
                        stopping = Some(tokio::time::Instant::now() + std::time::Duration::from_secs(30));
                        if !grabbed { break; }
                        continue;
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(100)), if stopping.is_some() => continue,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(20)), if !grabbed && busy_retries > 0 => {
                        busy_retries -= 1;
                        let finger = stream.device().get_key_state().map(|k| k.contains(Key::BTN_TOUCH)).unwrap_or(false);
                        if finger {
                            busy_retries = 0; // a finger landed meanwhile: grab once it lifts
                            continue;
                        }
                        match stream.device_mut().grab() {
                            Ok(()) => { grabbed = true; busy_retries = 0; }
                            Err(e) if e.raw_os_error() == Some(libc::EBUSY) && busy_retries > 0 => {}
                            Err(e) => {
                                warn!("Grabbing the touchpad failed: {e}");
                                break;
                            }
                        }
                    }
                    ev = stream.next_event() => match ev {
                        Ok(ev) if ev.event_type() == EventType::SYNCHRONIZATION => {
                            if ev.code() == 3 {
                                frame.clear(); // SYN_DROPPED: the partial frame is unreliable
                                // The lift may have been among the dropped events: read the
                                // real state, or the grab could be held until the 30 s bound.
                                let finger = stream.device().get_key_state().map(|k| k.contains(Key::BTN_TOUCH)).unwrap_or(touching);
                                if grabbed {
                                    touching = finger;
                                } else if !finger {
                                    // Already up: no further event may come until the next
                                    // touch, so grab now (via the retry timer) instead.
                                    busy_retries = GRAB_RETRIES;
                                }
                                continue;
                            }
                            if ev.code() != 0 {
                                continue;
                            }
                            if !grabbed {
                                // Waiting for the finger to lift; then take the touchpad.
                                if lifted {
                                    lifted = false; // a retry re-checks for a finger itself
                                    match stream.device_mut().grab() {
                                        Ok(()) => grabbed = true,
                                        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => busy_retries = GRAB_RETRIES,
                                        Err(e) => {
                                            warn!("Grabbing the touchpad failed: {e}");
                                            break;
                                        }
                                    }
                                }
                                frame.clear();
                                continue;
                            }
                            if stopping.is_some() {
                                frame.clear(); // winding down: nothing is forwarded any more
                                continue;
                            }
                            if !frame.is_empty() && frames.send(std::mem::take(&mut frame)).await.is_err() {
                                break;
                            }
                        }
                        Ok(ev) => {
                            if !grabbed {
                                if ev.event_type() == EventType::KEY && ev.code() == Key::BTN_TOUCH.code() && ev.value() == 0 {
                                    lifted = true;
                                }
                                continue;
                            }
                            if ev.event_type() == EventType::KEY && ev.code() == Key::BTN_TOUCH.code() {
                                touching = ev.value() != 0;
                            }
                            frame.push((ev.event_type().0, ev.code(), ev.value()));
                        }
                        Err(e) => {
                            warn!("Touchpad read failed: {e}");
                            break;
                        }
                    },
                }
            }
            if grabbed {
                let _ = stream.device_mut().ungrab();
            }
            debug!("Touchpad released");
        });
        Ok(Self { stop: Some(stop_tx) })
    }
}

impl Drop for Grab {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
    }
}

/// Receiving side: replays a remote touchpad.
pub struct VirtualTouchpad {
    dev: VirtualDevice,
    desc: TouchpadDesc,
    slots: i32,
    touching: bool,
}

const VENDOR: u16 = 0x1209;

impl VirtualTouchpad {
    pub fn new(desc: &TouchpadDesc) -> Result<Self> {
        // From the network: an out-of-range code would panic (abort) inside AttributeSet, and a
        // huge slot count would make reset() build billions of events.
        anyhow::ensure!(
            desc.keys.len() <= 64 && desc.props.len() <= 32 && desc.axes.len() <= 64,
            "touchpad description too large"
        );
        anyhow::ensure!(desc.keys.iter().all(|&k| k < 0x300), "touchpad key code out of range");
        anyhow::ensure!(desc.props.iter().all(|&p| p < 0x20), "touchpad property out of range");
        for &(code, min, max, _) in &desc.axes {
            anyhow::ensure!(code < 0x40 && min <= max, "touchpad axis out of range");
            if code == AbsoluteAxisType::ABS_MT_SLOT.0 {
                anyhow::ensure!((0..64).contains(&max), "too many touchpad slots");
            }
        }
        let mut keys = AttributeSet::<Key>::new();
        for &k in &desc.keys {
            keys.insert(Key::new(k));
        }
        let mut props = AttributeSet::<PropType>::new();
        for &p in &desc.props {
            props.insert(PropType(p));
        }
        let mut b = VirtualDeviceBuilder::new()
            .context("opening /dev/uinput")?
            .name("SlateLink Shared Touchpad")
            .input_id(InputId::new(BusType::BUS_VIRTUAL, VENDOR, 0x0363, 1))
            .with_keys(&keys)?
            .with_properties(&props)?;
        let mut slots = 1;
        for &(code, min, max, res) in &desc.axes {
            if code == AbsoluteAxisType::ABS_MT_SLOT.0 {
                slots = max + 1;
            }
            b = b.with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisType(code), AbsInfo::new(0, min, max, 0, 0, res)))?;
        }
        let dev = b.build().context("creating the shared touchpad")?;
        Ok(Self { dev, desc: desc.clone(), slots, touching: false })
    }

    pub fn desc(&self) -> &TouchpadDesc {
        &self.desc
    }

    pub fn frame(&mut self, frame: &[(u16, u16, i32)]) -> Result<()> {
        let evs: Vec<InputEvent> = frame.iter().map(|&(t, c, v)| InputEvent::new(EventType(t), c, v)).collect();
        for &(t, c, v) in frame {
            if t == EventType::KEY.0 && c == Key::BTN_TOUCH.code() {
                self.touching = v != 0;
            }
        }
        self.dev.emit(&evs)?;
        Ok(())
    }

    /// Lift every finger and release every button (the pointer left, or the sender went quiet).
    pub fn reset(&mut self) -> Result<()> {
        let mut evs = Vec::new();
        for s in 0..self.slots.max(1) {
            evs.push(InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_MT_SLOT.0, s));
            evs.push(InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_MT_TRACKING_ID.0, -1));
        }
        // Back on slot 0, so the next frame's first touch isn't applied to the last slot.
        evs.push(InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_MT_SLOT.0, 0));
        for &k in &self.desc.keys {
            evs.push(InputEvent::new(EventType::KEY, k, 0));
        }
        self.touching = false;
        self.dev.emit(&evs)?;
        Ok(())
    }

    pub fn touching(&self) -> bool {
        self.touching
    }
}

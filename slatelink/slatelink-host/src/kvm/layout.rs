//! Geometry of the shared device arrangement. Pure functions, no I/O (unit-tested below).
//!
//! Every device reports its monitors in its own logical layout coordinates. The arrangement
//! places each device's bounding box in one shared "world" space through *anchors*: "device B
//! sits right of device A, 200 px down". Positions are recomputed from the anchors every time a
//! device's monitors change (e.g. game mode shrinks the desktop from 2560 to 1280 wide), so
//! devices that were touching keep touching instead of leaving a gap.

use std::collections::{BTreeMap, HashMap, VecDeque};

use serde::{Deserialize, Serialize};

/// Smallest shared edge (logical px) that counts as two devices touching.
pub const MIN_CONTACT: f64 = 32.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(&self) -> f64 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }
    /// Half-open: the right and bottom edges belong to the neighbour.
    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }
    pub fn offset(&self, dx: f64, dy: f64) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }
    /// Nearest point inside (the right/bottom edge itself is outside, so stop just short).
    pub fn clamp(&self, px: f64, py: f64) -> (f64, f64) {
        // max/min, not f64::clamp: that panics on a degenerate (w or h <= 0) or NaN rect.
        let hx = (self.right() - EDGE_INSET).max(self.x);
        let hy = (self.bottom() - EDGE_INSET).max(self.y);
        (px.max(self.x).min(hx), py.max(self.y).min(hy))
    }

    /// A monitor a peer may report: finite, at least a pixel, at most 64k in size and position.
    pub fn plausible(&self) -> bool {
        let ok = |v: f64, lo: f64| v.is_finite() && (lo..=65536.0).contains(&v);
        ok(self.x.abs(), 0.0) && ok(self.y.abs(), 0.0) && ok(self.w, 1.0) && ok(self.h, 1.0)
    }
    pub fn overlaps(&self, o: &Rect) -> bool {
        self.x < o.right() - 0.5 && o.x < self.right() - 0.5 && self.y < o.bottom() - 0.5 && o.y < self.bottom() - 0.5
    }
}

/// How far inside the right/bottom edge a clamped cursor stops.
const EDGE_INSET: f64 = 0.01;

/// Bounding box of `rects` (None if empty).
pub fn bbox(rects: &[Rect]) -> Option<Rect> {
    let first = rects.first()?;
    let (mut x0, mut y0, mut x1, mut y1) = (first.x, first.y, first.right(), first.bottom());
    for r in &rects[1..] {
        x0 = x0.min(r.x);
        y0 = y0.min(r.y);
        x1 = x1.max(r.right());
        y1 = y1.max(r.bottom());
    }
    Some(Rect::new(x0, y0, x1 - x0, y1 - y0))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

impl Side {
    pub fn opposite(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
            Side::Top => Side::Bottom,
            Side::Bottom => Side::Top,
        }
    }
    /// Unit step across this side, outwards.
    pub fn outward(self) -> (f64, f64) {
        match self {
            Side::Left => (-1.0, 0.0),
            Side::Right => (1.0, 0.0),
            Side::Top => (0.0, -1.0),
            Side::Bottom => (0.0, 1.0),
        }
    }
}

/// Where a device sits relative to another one (or, if it touches nothing, to the root).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Anchor {
    /// Beside device `to` on `side`; `offset` = this device's start along the shared side
    /// minus `to`'s start (top edges for left/right, left edges for top/bottom).
    Beside { to: String, side: Side, offset: f64 },
    /// Touches nothing: kept at (dx, dy) from the root device's top-left (unreachable).
    Free { dx: f64, dy: f64 },
}

/// The replicated arrangement: anchors for every device except the root (the smallest id).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    /// Last change, ms since the epoch: the newest layout wins when devices sync.
    pub version: u64,
    pub anchors: BTreeMap<String, Anchor>,
}

impl Layout {
    /// Version for a change made here: always newer than the layout it replaces, even when that
    /// one came from a device whose clock runs ahead (its edits would otherwise win forever).
    pub fn next_version(&self, now_ms: u64) -> u64 {
        now_ms.max(self.version.saturating_add(1))
    }
}

/// One device's monitors (its own logical coordinates).
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceMonitors {
    pub id: String,
    pub monitors: Vec<Rect>,
}

/// A device placed in world space.
#[derive(Debug, Clone, PartialEq)]
pub struct PlacedDevice {
    pub id: String,
    /// World position of the device's bounding box top-left.
    pub origin: (f64, f64),
    /// Bounding box minimum in the device's own coordinates.
    pub local_min: (f64, f64),
    /// Monitors in world coordinates.
    pub monitors: Vec<Rect>,
    pub bbox: Rect,
}

impl PlacedDevice {
    /// World point -> this device's own logical coordinates.
    pub fn to_local(&self, x: f64, y: f64) -> (f64, f64) {
        (x - self.origin.0 + self.local_min.0, y - self.origin.1 + self.local_min.1)
    }
    /// This device's own coordinates -> world.
    pub fn to_world(&self, x: f64, y: f64) -> (f64, f64) {
        (x - self.local_min.0 + self.origin.0, y - self.local_min.1 + self.origin.1)
    }
}

/// Placeholder size for a device whose monitors are not known yet.
const UNKNOWN_SIZE: (f64, f64) = (1920.0, 1080.0);

fn device_box(d: &DeviceMonitors) -> Rect {
    bbox(&d.monitors).unwrap_or(Rect::new(0.0, 0.0, UNKNOWN_SIZE.0, UNKNOWN_SIZE.1))
}

/// Keep at least MIN_CONTACT of overlap along the shared side (sizes may have changed).
fn clamp_offset(offset: f64, child_len: f64, parent_len: f64) -> f64 {
    let lo = -(child_len - MIN_CONTACT.min(child_len));
    let hi = parent_len - MIN_CONTACT.min(parent_len);
    offset.clamp(lo.min(hi), hi.max(lo))
}

/// Root of the arrangement: the smallest device id (the same on every device).
pub fn root_id<'a>(ids: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    ids.min()
}

/// Place every device in world space from `layout`. Devices without a (valid) anchor chain to
/// the root are placed right of everything else, top-aligned, so they are still visible.
pub fn place(devices: &[DeviceMonitors], layout: &Layout) -> Vec<PlacedDevice> {
    let by_id: HashMap<&str, &DeviceMonitors> = devices.iter().map(|d| (d.id.as_str(), d)).collect();
    let Some(root) = root_id(by_id.keys().copied()) else {
        return Vec::new();
    };
    let mut origin: HashMap<&str, (f64, f64)> = HashMap::new();
    origin.insert(root, (0.0, 0.0));

    // Children per parent (Beside anchors whose target exists).
    let mut children: HashMap<&str, Vec<(&str, Side, f64)>> = HashMap::new();
    let mut free: Vec<(&str, f64, f64)> = Vec::new();
    for d in devices {
        if d.id == root {
            continue;
        }
        match layout.anchors.get(&d.id) {
            Some(Anchor::Beside { to, side, offset }) if by_id.contains_key(to.as_str()) && to != &d.id => {
                children.entry(by_id[to.as_str()].id.as_str()).or_default().push((d.id.as_str(), *side, *offset));
            }
            Some(Anchor::Free { dx, dy }) => free.push((d.id.as_str(), *dx, *dy)),
            _ => {}
        }
    }
    let mut queue = VecDeque::from([root]);
    while let Some(p) = queue.pop_front() {
        let pb = device_box(by_id[p]);
        let po = origin[p];
        let mut kids = children.get(p).cloned().unwrap_or_default();
        kids.sort_by(|a, b| a.0.cmp(b.0));
        for (c, side, offset) in kids {
            if origin.contains_key(c) {
                continue; // cycle or duplicate: first placement wins
            }
            let cb = device_box(by_id[c]);
            let o = match side {
                Side::Right => (po.0 + pb.w, po.1 + clamp_offset(offset, cb.h, pb.h)),
                Side::Left => (po.0 - cb.w, po.1 + clamp_offset(offset, cb.h, pb.h)),
                Side::Bottom => (po.0 + clamp_offset(offset, cb.w, pb.w), po.1 + pb.h),
                Side::Top => (po.0 + clamp_offset(offset, cb.w, pb.w), po.1 - cb.h),
            };
            origin.insert(c, o);
            queue.push_back(c);
        }
    }
    for (id, dx, dy) in free {
        origin.entry(id).or_insert((dx, dy));
    }
    // Anything still unplaced: right of everything, top-aligned.
    let mut placed_right = origin
        .iter()
        .map(|(id, o)| o.0 + device_box(by_id[id]).w)
        .fold(0.0_f64, f64::max);
    let mut ids: Vec<&str> = by_id.keys().copied().collect();
    ids.sort();
    for id in &ids {
        if !origin.contains_key(id) {
            origin.insert(id, (placed_right, 0.0));
            placed_right += device_box(by_id[id]).w;
        }
    }

    ids.iter()
        .map(|id| {
            let d = by_id[id];
            let b = device_box(d);
            let o = origin[id];
            let monitors: Vec<Rect> = if d.monitors.is_empty() {
                vec![Rect::new(o.0, o.1, b.w, b.h)]
            } else {
                d.monitors.iter().map(|m| m.offset(o.0 - b.x, o.1 - b.y)).collect()
            };
            PlacedDevice {
                id: id.to_string(),
                origin: o,
                local_min: (b.x, b.y),
                bbox: Rect::new(o.0, o.1, b.w, b.h),
                monitors,
            }
        })
        .collect()
}

/// Length two bounding boxes share along a touching side (`side` = where `b` sits relative to
/// `a`), or None when they don't touch there.
fn contact(a: &Rect, b: &Rect, side: Side) -> Option<f64> {
    const TOL: f64 = 0.5;
    let (touch, lo, hi) = match side {
        Side::Right => ((b.x - a.right()).abs() < TOL, a.y.max(b.y), a.bottom().min(b.bottom())),
        Side::Left => ((a.x - b.right()).abs() < TOL, a.y.max(b.y), a.bottom().min(b.bottom())),
        Side::Bottom => ((b.y - a.bottom()).abs() < TOL, a.x.max(b.x), a.right().min(b.right())),
        Side::Top => ((a.y - b.bottom()).abs() < TOL, a.x.max(b.x), a.right().min(b.right())),
    };
    (touch && hi - lo >= MIN_CONTACT - TOL).then_some(hi - lo)
}

/// Rebuild anchors from world positions of device bounding boxes (what the arrangement editor
/// sends after a drag). Breadth-first from the root over touching devices, preferring the
/// longest shared edge; devices touching nothing get a Free anchor relative to the root.
pub fn anchors_from_positions(boxes: &BTreeMap<String, Rect>) -> BTreeMap<String, Anchor> {
    let mut anchors = BTreeMap::new();
    let Some(root) = root_id(boxes.keys().map(String::as_str)).map(str::to_owned) else {
        return anchors;
    };
    let root_box = boxes[&root];
    let mut reached: Vec<String> = vec![root.clone()];
    let mut queue = VecDeque::from([root.clone()]);
    while let Some(p) = queue.pop_front() {
        let pb = boxes[&p];
        // Best (longest contact) side for every unreached neighbour of p.
        let mut found: Vec<(String, Side, f64)> = Vec::new();
        for (id, b) in boxes {
            if reached.contains(id) {
                continue;
            }
            let best = [Side::Right, Side::Left, Side::Bottom, Side::Top]
                .into_iter()
                .filter_map(|s| contact(&pb, b, s).map(|len| (s, len)))
                .max_by(|x, y| x.1.total_cmp(&y.1));
            if let Some((side, _)) = best {
                found.push((id.clone(), side, 0.0));
            }
        }
        for (id, side, _) in found {
            let b = boxes[&id];
            let offset = match side {
                Side::Left | Side::Right => b.y - pb.y,
                Side::Top | Side::Bottom => b.x - pb.x,
            };
            anchors.insert(id.clone(), Anchor::Beside { to: p.clone(), side, offset });
            reached.push(id.clone());
            queue.push_back(id);
        }
    }
    for (id, b) in boxes {
        if !reached.contains(id) {
            anchors.insert(id.clone(), Anchor::Free { dx: b.x - root_box.x, dy: b.y - root_box.y });
        }
    }
    anchors
}

/// Where another device touches part of a barrier: the stretch `lo..hi` (world coordinates,
/// along the edge) leads to `peer`.
#[derive(Debug, Clone, PartialEq)]
pub struct Contact {
    pub peer: String,
    pub lo: f64,
    pub hi: f64,
}

/// One full edge of a local monitor that touches at least one other device. Portals want
/// barriers on whole monitor edges (Hyprland rejects a partial one with a protocol error that
/// kills its portal), so the barrier spans the edge and `contacts` say which parts lead where;
/// pushing against the rest behaves like a normal screen edge.
#[derive(Debug, Clone, PartialEq)]
pub struct EdgeSegment {
    pub side: Side,
    /// Barrier in the local device's own coordinates, portal convention: x1,y1,x2,y2 on the
    /// monitor's first column/row for left/top, one past its last for right/bottom.
    pub barrier: (i32, i32, i32, i32),
    pub contacts: Vec<Contact>,
}

impl EdgeSegment {
    /// The device this edge leads to at world position `along` (y for left/right edges, x for
    /// top/bottom), if any.
    pub fn peer_at(&self, along: f64) -> Option<&str> {
        self.contacts.iter().find(|c| along >= c.lo - 0.5 && along < c.hi + 0.5).map(|c| c.peer.as_str())
    }
}

/// Monitor edges of `local` that touch monitors of other devices (>= 1 px shared). An edge
/// another of `local`'s own monitors also touches is skipped: a barrier there would sit
/// between two local monitors, which portals refuse.
pub fn edge_segments(placed: &[PlacedDevice], local: &str) -> Vec<EdgeSegment> {
    const TOL: f64 = 0.5;
    let Some(me) = placed.iter().find(|d| d.id == local) else {
        return Vec::new();
    };
    // (touches along this side?, overlap lo, overlap hi) of monitor n against m's `side`.
    let touch = |m: &Rect, n: &Rect, side: Side| -> Option<(f64, f64)> {
        let (t, lo, hi) = match side {
            Side::Right => ((n.x - m.right()).abs() < TOL, m.y.max(n.y), m.bottom().min(n.bottom())),
            Side::Left => ((n.right() - m.x).abs() < TOL, m.y.max(n.y), m.bottom().min(n.bottom())),
            Side::Bottom => ((n.y - m.bottom()).abs() < TOL, m.x.max(n.x), m.right().min(n.right())),
            Side::Top => ((n.bottom() - m.y).abs() < TOL, m.x.max(n.x), m.right().min(n.right())),
        };
        (t && hi - lo >= 1.0).then_some((lo, hi))
    };
    let mut out = Vec::new();
    for (i, m) in me.monitors.iter().enumerate() {
        for side in [Side::Left, Side::Right, Side::Top, Side::Bottom] {
            let shared_locally = me.monitors.iter().enumerate().any(|(j, n)| j != i && touch(m, n, side).is_some());
            if shared_locally {
                continue;
            }
            let contacts: Vec<Contact> = placed
                .iter()
                .filter(|d| d.id != local)
                .flat_map(|d| d.monitors.iter().filter_map(move |n| touch(m, n, side).map(|(lo, hi)| (d, lo, hi))))
                .map(|(d, lo, hi)| Contact { peer: d.id.clone(), lo, hi })
                .collect();
            if contacts.is_empty() {
                continue;
            }
            let (lx, ly) = me.to_local(m.x, m.y);
            let (x, y, w, h) = (lx.round() as i32, ly.round() as i32, m.w.round() as i32, m.h.round() as i32);
            let barrier = match side {
                Side::Left => (x, y, x, y + h - 1),
                Side::Right => (x + w, y, x + w, y + h - 1),
                Side::Top => (x, y, x + w - 1, y),
                Side::Bottom => (x, y + h, x + w - 1, y + h),
            };
            out.push(EdgeSegment { side, barrier, contacts });
        }
    }
    out
}

/// Index of the device whose monitor contains the world point, preferring `prefer`.
pub fn device_at(placed: &[PlacedDevice], x: f64, y: f64, prefer: Option<usize>) -> Option<usize> {
    if let Some(p) = prefer {
        if placed.get(p).is_some_and(|d| d.monitors.iter().any(|m| m.contains(x, y))) {
            return Some(p);
        }
    }
    placed.iter().position(|d| d.monitors.iter().any(|m| m.contains(x, y)))
}

/// Nearest point on any of the device's monitors (what a compositor does at a screen edge).
pub fn clamp_to_device(dev: &PlacedDevice, x: f64, y: f64) -> (f64, f64) {
    dev.monitors
        .iter()
        .map(|m| m.clamp(x, y))
        .min_by(|a, b| {
            let da = (a.0 - x).powi(2) + (a.1 - y).powi(2);
            let db = (b.0 - x).powi(2) + (b.1 - y).powi(2);
            da.total_cmp(&db)
        })
        .unwrap_or((x, y))
}

/// Nearest point at least `inset` px inside one of the device's monitors (portals want a
/// released cursor position inside a zone, not on a barrier line).
pub fn clamp_inset(dev: &PlacedDevice, x: f64, y: f64, inset: f64) -> (f64, f64) {
    dev.monitors
        .iter()
        .map(|m| {
            let i = inset.min(m.w / 2.0).min(m.h / 2.0).max(0.0);
            // max/min, not f64::clamp: that panics on a degenerate (w or h <= 0) or NaN monitor.
            let hx = (m.right() - i).max(m.x + i);
            let hy = (m.bottom() - i).max(m.y + i);
            (x.max(m.x + i).min(hx), y.max(m.y + i).min(hy))
        })
        .min_by(|a, b| {
            let da = (a.0 - x).powi(2) + (a.1 - y).powi(2);
            let db = (b.0 - x).powi(2) + (b.1 - y).powi(2);
            da.total_cmp(&db)
        })
        .unwrap_or((x, y))
}

/// Move the shared cursor from `pos` (on device `current`) by `delta`. Returns the device the
/// cursor is on afterwards and its world position. The pointer only changes device when the
/// new point lies on another device's monitor; otherwise it is held at the current device's
/// edge, exactly like a single-machine desktop. `locked`: stay on `current` (a button is held).
pub fn step(
    placed: &[PlacedDevice],
    current: usize,
    pos: (f64, f64),
    delta: (f64, f64),
    locked: bool,
) -> (usize, (f64, f64)) {
    let to = (pos.0 + delta.0, pos.1 + delta.1);
    match device_at(placed, to.0, to.1, Some(current)) {
        Some(d) if d == current || !locked => (d, to),
        _ => (current, clamp_to_device(&placed[current], to.0, to.1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(id: &str, mons: &[(f64, f64, f64, f64)]) -> DeviceMonitors {
        DeviceMonitors { id: id.into(), monitors: mons.iter().map(|m| Rect::new(m.0, m.1, m.2, m.3)).collect() }
    }

    fn layout(anchors: &[(&str, Anchor)]) -> Layout {
        Layout { version: 1, anchors: anchors.iter().map(|(k, v)| (k.to_string(), v.clone())).collect() }
    }

    #[test]
    fn beside_anchor_places_and_keeps_contact_when_sizes_change() {
        let l = layout(&[("b", Anchor::Beside { to: "a".into(), side: Side::Right, offset: 100.0 })]);
        let p = place(&[dev("a", &[(0.0, 0.0, 2560.0, 1600.0)]), dev("b", &[(0.0, 0.0, 1920.0, 1200.0)])], &l);
        assert_eq!(p[1].origin, (2560.0, 100.0));
        // Device a shrinks (game mode): b follows its edge instead of leaving a gap.
        let p = place(&[dev("a", &[(0.0, 0.0, 1280.0, 800.0)]), dev("b", &[(0.0, 0.0, 1920.0, 1200.0)])], &l);
        assert_eq!(p[1].origin, (1280.0, 100.0));
    }

    #[test]
    fn offset_is_clamped_to_keep_contact() {
        let l = layout(&[("b", Anchor::Beside { to: "a".into(), side: Side::Right, offset: 5000.0 })]);
        let p = place(&[dev("a", &[(0.0, 0.0, 1000.0, 800.0)]), dev("b", &[(0.0, 0.0, 500.0, 500.0)])], &l);
        assert_eq!(p[1].origin, (1000.0, 800.0 - MIN_CONTACT));
    }

    #[test]
    fn device_own_offset_maps_back_to_local() {
        // Device b's monitors start at (100, 50) in its own coordinates.
        let l = layout(&[("b", Anchor::Beside { to: "a".into(), side: Side::Right, offset: 0.0 })]);
        let p = place(&[dev("a", &[(0.0, 0.0, 1000.0, 800.0)]), dev("b", &[(100.0, 50.0, 800.0, 600.0)])], &l);
        assert_eq!(p[1].monitors[0], Rect::new(1000.0, 0.0, 800.0, 600.0));
        assert_eq!(p[1].to_local(1000.0, 0.0), (100.0, 50.0));
        assert_eq!(p[1].to_world(100.0, 50.0), (1000.0, 0.0));
    }

    #[test]
    fn anchors_round_trip_from_positions() {
        let boxes: BTreeMap<String, Rect> = [
            ("a".to_string(), Rect::new(0.0, 0.0, 1000.0, 800.0)),
            ("b".to_string(), Rect::new(1000.0, 200.0, 500.0, 500.0)),
            ("c".to_string(), Rect::new(100.0, 800.0, 600.0, 400.0)),
            ("d".to_string(), Rect::new(5000.0, 5000.0, 100.0, 100.0)),
        ]
        .into();
        let anchors = anchors_from_positions(&boxes);
        assert_eq!(anchors["b"], Anchor::Beside { to: "a".into(), side: Side::Right, offset: 200.0 });
        assert_eq!(anchors["c"], Anchor::Beside { to: "a".into(), side: Side::Bottom, offset: 100.0 });
        assert_eq!(anchors["d"], Anchor::Free { dx: 5000.0, dy: 5000.0 });
        let devs = vec![
            dev("a", &[(0.0, 0.0, 1000.0, 800.0)]),
            dev("b", &[(0.0, 0.0, 500.0, 500.0)]),
            dev("c", &[(0.0, 0.0, 600.0, 400.0)]),
            dev("d", &[(0.0, 0.0, 100.0, 100.0)]),
        ];
        let p = place(&devs, &Layout { version: 1, anchors });
        for d in &p {
            assert_eq!(d.bbox, boxes[&d.id], "{}", d.id);
        }
    }

    #[test]
    fn barely_touching_is_not_contact() {
        let boxes: BTreeMap<String, Rect> = [
            ("a".to_string(), Rect::new(0.0, 0.0, 1000.0, 800.0)),
            ("b".to_string(), Rect::new(1000.0, 790.0, 500.0, 500.0)), // 10 px shared
        ]
        .into();
        assert!(matches!(anchors_from_positions(&boxes)["b"], Anchor::Free { .. }));
    }

    #[test]
    fn chain_cycle_and_missing_targets_do_not_hang() {
        let l = layout(&[
            ("b", Anchor::Beside { to: "c".into(), side: Side::Right, offset: 0.0 }),
            ("c", Anchor::Beside { to: "b".into(), side: Side::Left, offset: 0.0 }),
            ("d", Anchor::Beside { to: "zzz".into(), side: Side::Left, offset: 0.0 }),
        ]);
        let p = place(
            &[dev("a", &[(0.0, 0.0, 100.0, 100.0)]), dev("b", &[(0.0, 0.0, 100.0, 100.0)]),
              dev("c", &[(0.0, 0.0, 100.0, 100.0)]), dev("d", &[(0.0, 0.0, 100.0, 100.0)])],
            &l,
        );
        assert_eq!(p.len(), 4);
        // Unreachable devices are lined up to the right without overlapping.
        for i in 0..p.len() {
            for j in i + 1..p.len() {
                assert!(!p[i].bbox.overlaps(&p[j].bbox), "{} overlaps {}", p[i].id, p[j].id);
            }
        }
    }

    #[test]
    fn edge_barriers_span_the_whole_edge_and_contacts_say_where() {
        // Local "b" (own coords start at 0,0) sits right of "a", 200 px lower.
        let l = layout(&[("b", Anchor::Beside { to: "a".into(), side: Side::Right, offset: 200.0 })]);
        let p = place(&[dev("a", &[(0.0, 0.0, 1000.0, 800.0)]), dev("b", &[(0.0, 0.0, 500.0, 1000.0)])], &l);
        let segs = edge_segments(&p, "b");
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].side, Side::Left);
        assert_eq!(segs[0].barrier, (0, 0, 0, 999)); // the whole left edge
        assert_eq!(segs[0].peer_at(300.0), Some("a")); // world y 300: beside a
        assert_eq!(segs[0].peer_at(900.0), None); // below a: a plain screen edge
        let segs = edge_segments(&p, "a");
        assert_eq!(segs[0].barrier, (1000, 0, 1000, 799));
        assert_eq!(segs[0].contacts, vec![Contact { peer: "b".into(), lo: 200.0, hi: 800.0 }]);
    }

    #[test]
    fn edges_shared_with_another_local_monitor_get_no_barrier() {
        // a has two monitors side by side; b sits right of a's first monitor's top only...
        // a's first monitor's right edge is shared with a's second monitor: no barrier there.
        let devs = [dev("a", &[(0.0, 0.0, 1000.0, 800.0), (1000.0, 400.0, 1000.0, 800.0)]), dev("b", &[(0.0, 0.0, 500.0, 300.0)])];
        let boxes: BTreeMap<String, Rect> = [
            ("a".to_string(), Rect::new(0.0, 0.0, 2000.0, 1200.0)),
            ("b".to_string(), Rect::new(2000.0, 400.0, 500.0, 300.0)),
        ]
        .into();
        let p = place(&devs, &Layout { version: 1, anchors: anchors_from_positions(&boxes) });
        let segs = edge_segments(&p, "a");
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].barrier, (2000, 400, 2000, 1199)); // second monitor's right edge
    }

    #[test]
    fn step_crosses_only_onto_monitors_and_clamps_in_gaps() {
        let l = layout(&[("b", Anchor::Beside { to: "a".into(), side: Side::Right, offset: 200.0 })]);
        let p = place(&[dev("a", &[(0.0, 0.0, 1000.0, 800.0)]), dev("b", &[(0.0, 0.0, 500.0, 400.0)])], &l);
        // Across the shared stretch: onto b.
        assert_eq!(step(&p, 0, (999.0, 300.0), (5.0, 0.0), false), (1, (1004.0, 300.0)));
        // Beside the shared stretch (y=700 is below b): held at a's edge.
        let (d, (x, y)) = step(&p, 0, (999.0, 700.0), (5.0, 0.0), false);
        assert_eq!(d, 0);
        assert!((x - (1000.0 - EDGE_INSET)).abs() < 1e-9 && y == 700.0);
        // A held button keeps the pointer on its device.
        assert_eq!(step(&p, 0, (999.0, 300.0), (5.0, 0.0), true).0, 0);
        // Back from b onto a.
        assert_eq!(step(&p, 1, (1001.0, 300.0), (-5.0, 0.0), false), (0, (996.0, 300.0)));
    }

    #[test]
    fn clamp_inset_keeps_points_off_the_edges() {
        let p = place(&[dev("a", &[(0.0, 0.0, 1000.0, 800.0)])], &Layout::default());
        assert_eq!(clamp_inset(&p[0], -5.0, 300.0, 1.0), (1.0, 300.0));
        assert_eq!(clamp_inset(&p[0], 1000.0, 900.0, 1.0), (999.0, 799.0));
        assert_eq!(clamp_inset(&p[0], 500.0, 400.0, 1.0), (500.0, 400.0));
    }

    #[test]
    fn a_local_edit_beats_a_layout_from_a_fast_clock() {
        let mut l = Layout { version: 5_000, ..Default::default() };
        assert_eq!(l.next_version(4_000), 5_001);
        assert_eq!(l.next_version(6_000), 6_000);
        l.version = u64::MAX;
        assert_eq!(l.next_version(1), u64::MAX);
    }

    #[test]
    fn clamp_inset_survives_degenerate_monitors() {
        let p = place(&[dev("a", &[(0.0, 0.0, 0.0, 0.0)])], &Layout::default());
        let _ = clamp_inset(&p[0], 5.0, 5.0, 1.0); // must not panic
        let p = place(&[dev("b", &[(0.0, 0.0, f64::NAN, 10.0)])], &Layout::default());
        let _ = clamp_inset(&p[0], 5.0, 5.0, 1.0);
    }

    #[test]
    fn unknown_monitors_get_a_placeholder() {
        let p = place(&[dev("a", &[(0.0, 0.0, 1000.0, 800.0)]), dev("b", &[])], &Layout::default());
        assert_eq!(p[1].bbox, Rect::new(1000.0, 0.0, UNKNOWN_SIZE.0, UNKNOWN_SIZE.1));
    }

    #[test]
    fn degenerate_rects_clamp_without_panicking() {
        let r = Rect::new(10.0, 10.0, 0.0, -5.0);
        assert_eq!(r.clamp(50.0, 0.0), (10.0, 10.0));
        let n = Rect::new(0.0, 0.0, f64::NAN, 100.0);
        let _ = n.clamp(5.0, 5.0);
        assert!(!r.plausible() && !n.plausible());
        assert!(Rect::new(-1920.0, 0.0, 1920.0, 1080.0).plausible());
    }
}

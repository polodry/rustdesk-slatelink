"""Control center "Devices" tab: share this PC's mouse and keyboard with other SlateLink PCs.

Talks to the slatelink-kvm user service over $XDG_RUNTIME_DIR/slatelink-kvm.sock (one JSON
request per line). The arrangement editor shows every device's screens in one space; drag a
device and it snaps edge-to-edge onto the others (never overlapping). Green edges are where the
pointer crosses over.
"""
from __future__ import annotations

import html
import json
import os
import socket
import subprocess

from PySide6.QtCore import QPointF, QRectF, Qt, QTimer
from PySide6.QtGui import QBrush, QColor, QFont, QPainter, QPen
from PySide6.QtWidgets import (
    QCheckBox,
    QGroupBox,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QMessageBox,
    QPushButton,
    QSizePolicy,
    QVBoxLayout,
    QWidget,
)

SOCKET = os.path.join(os.environ.get("XDG_RUNTIME_DIR", "/tmp"), "slatelink-kvm.sock")
MIN_CONTACT = 32.0  # logical px two devices must share to count as touching (same as the daemon)


def kvm_request(req: dict, timeout: float = 1.5) -> dict | None:
    """One request to the local slatelink-kvm service; None if it isn't running."""
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(timeout)
            s.connect(SOCKET)
            s.sendall((json.dumps(req) + "\n").encode())
            buf = b""
            while not buf.endswith(b"\n"):
                chunk = s.recv(65536)
                if not chunk:
                    break
                buf += chunk
        res = json.loads(buf or b"null")
        return res if isinstance(res, dict) else None
    except (OSError, ValueError):
        return None


def _overlaps(a: tuple, b: tuple) -> bool:
    ax, ay, aw, ah = a
    bx, by, bw, bh = b
    return ax < bx + bw - 0.5 and bx < ax + aw - 0.5 and ay < by + bh - 0.5 and by < ay + ah - 0.5


def _touching(a: list, b: list) -> bool:
    """Two monitor rects share at least MIN_CONTACT of an edge."""
    ax, ay, aw, ah = a
    bx, by, bw, bh = b
    tol = 0.5
    vert = min(ay + ah, by + bh) - max(ay, by)
    horz = min(ax + aw, bx + bw) - max(ax, bx)
    if (abs(ax + aw - bx) < tol or abs(bx + bw - ax) < tol) and vert >= MIN_CONTACT - tol:
        return True
    return (abs(ay + ah - by) < tol or abs(by + bh - ay) < tol) and horz >= MIN_CONTACT - tol


def reachable(monitors: dict[str, list], start: str) -> set[str]:
    """Devices the pointer can reach from `start` by crossing touching screens."""
    seen, todo = {start}, [start]
    while todo:
        cur = todo.pop()
        for other, mons in monitors.items():
            if other in seen:
                continue
            if any(_touching(a, b) for a in monitors[cur] for b in mons):
                seen.add(other)
                todo.append(other)
    return seen


def snap_position(boxes: dict[str, tuple], drag_id: str, raw: tuple[float, float], align: float,
                  monitors: dict[str, list] | None = None, anchor_id: str | None = None) -> tuple[float, float] | None:
    """Nearest spot to `raw` where device `drag_id` touches another device edge-to-edge (at
    least MIN_CONTACT shared between real monitors) without overlapping any. Edges within
    `align` snap flush (tops, bottoms, lefts, rights, centres). None if there's nowhere to
    put it. `monitors` (world rects per device) makes the contact test use actual screens, so
    a device can't snap into the empty corner of an L-shaped setup."""
    w, h = boxes[drag_id][2], boxes[drag_id][3]
    others = {k: v for k, v in boxes.items() if k != drag_id}
    if not others:
        return raw
    mons = monitors or {k: [list(v)] for k, v in boxes.items()}
    dx0, dy0 = boxes[drag_id][0], boxes[drag_id][1]
    # The dragged device's monitors relative to its bounding-box corner.
    mine = [(m[0] - dx0, m[1] - dy0, m[2], m[3]) for m in mons.get(drag_id, [[dx0, dy0, w, h]])]
    rx, ry = raw
    cands: list[tuple[float, float]] = []

    def along(r: float, lo: float, hi: float, aligns: list[float]) -> float:
        v = min(max(r, lo), hi)
        best = None
        for a in aligns:
            if lo <= a <= hi and abs(r - a) <= align and (best is None or abs(r - a) < abs(r - best)):
                best = a
        return v if best is None else best

    # Every way one of my monitors can sit flush against one of theirs.
    for oid in others:
        for ox, oy, ow, oh in mons.get(oid, [others[oid]]):
            for mx, my, mw, mh in mine:
                ys = along(ry + my, oy - mh + MIN_CONTACT, oy + oh - MIN_CONTACT, [oy, oy + oh - mh, oy + (oh - mh) / 2]) - my
                xs = along(rx + mx, ox - mw + MIN_CONTACT, ox + ow - MIN_CONTACT, [ox, ox + ow - mw, ox + (ow - mw) / 2]) - mx
                cands += [(ox + ow - mx, ys), (ox - mw - mx, ys), (xs, oy + oh - my), (xs, oy - mh - my)]
    valid = [c for c in cands if not any(_overlaps((c[0], c[1], w, h), o) for o in others.values())]
    if anchor_id is not None and monitors is not None:
        # Never strand a device: everything reachable from this PC before the move must stay
        # reachable after it (dragging the middle of a chain away can't cut off its far end).
        before = reachable(monitors, anchor_id)

        def keeps_everyone(c: tuple[float, float]) -> bool:
            moved = dict(monitors)
            moved[drag_id] = [[c[0] + m[0], c[1] + m[1], m[2], m[3]] for m in mine]
            return before <= reachable(moved, anchor_id) | ({drag_id} if drag_id == anchor_id else set())

        valid = [c for c in valid if keeps_everyone(c)]
    if not valid:
        return None
    return min(valid, key=lambda c: (c[0] - rx) ** 2 + (c[1] - ry) ** 2)


class ArrangementView(QWidget):
    """Every device's screens in one space; drag a device to move it (snaps to the others)."""

    def __init__(self, tab: "DevicesTab") -> None:
        super().__init__()
        self.tab = tab
        self.devices: list[dict] = []
        self.edges: list[list[float]] = []
        self.positions: dict[str, tuple] = {}  # id -> (x, y, w, h) in world coordinates
        self.drag_id: str | None = None
        self.drag_grab = QPointF()
        self.drag_raw: tuple[float, float] | None = None
        self.drag_snap: tuple[float, float] | None = None
        self.scale = 0.1
        self.origin = QPointF()
        self.setMinimumHeight(260)
        self.setSizePolicy(QSizePolicy.Expanding, QSizePolicy.Expanding)
        self.setMouseTracking(True)

    def set_state(self, devices: list[dict], edges: list[list[float]]) -> None:
        if self.drag_id is not None:
            return  # don't move things under the user's hand
        self.devices = devices
        self.edges = edges
        self.positions = {d["id"]: tuple(d["bbox"]) for d in devices}
        self.update()

    # ---- geometry
    def _fit(self) -> None:
        if not self.positions:
            return
        boxes = list(self.positions.values())
        x0 = min(b[0] for b in boxes)
        y0 = min(b[1] for b in boxes)
        x1 = max(b[0] + b[2] for b in boxes)
        y1 = max(b[1] + b[3] for b in boxes)
        # Room around the arrangement to drag a device to any side.
        span_w = max(x1 - x0, 1.0)
        span_h = max(y1 - y0, 1.0)
        pad = max(max(b[2] for b in boxes), max(b[3] for b in boxes)) * 0.6
        margin = 16
        sw = (self.width() - 2 * margin) / (span_w + 2 * pad)
        sh = (self.height() - 2 * margin) / (span_h + 2 * pad)
        self.scale = max(min(sw, sh), 0.01)
        cx = (x0 + x1) / 2
        cy = (y0 + y1) / 2
        self.origin = QPointF(self.width() / 2 - cx * self.scale, self.height() / 2 - cy * self.scale)

    def _to_screen(self, x: float, y: float) -> QPointF:
        return QPointF(self.origin.x() + x * self.scale, self.origin.y() + y * self.scale)

    def _to_world(self, p: QPointF) -> tuple[float, float]:
        return ((p.x() - self.origin.x()) / self.scale, (p.y() - self.origin.y()) / self.scale)

    def _device_box(self, d: dict) -> tuple:
        if self.drag_id == d["id"] and self.drag_raw is not None:
            pos = self.drag_snap or self.drag_raw
            return (pos[0], pos[1], d["bbox"][2], d["bbox"][3])
        return self.positions.get(d["id"], tuple(d["bbox"]))

    # ---- painting
    def paintEvent(self, _ev) -> None:
        p = QPainter(self)
        p.setRenderHint(QPainter.Antialiasing)
        p.fillRect(self.rect(), QColor("#0d1117"))
        if not self.devices:
            p.setPen(QColor("#8b949e"))
            p.drawText(self.rect(), Qt.AlignCenter, "Device sharing isn't running")
            return
        if self.drag_id is None:
            self._fit()
        if len(self.devices) == 1:
            p.setPen(QColor("#8b949e"))
            p.drawText(self.rect().adjusted(0, 0, 0, -8), Qt.AlignBottom | Qt.AlignHCenter,
                       "Pair a device below, then drag it to where it sits on your desk")
        for d in self.devices:
            bx, by, bw, bh = self._device_box(d)
            ox, oy = bx - d["bbox"][0], by - d["bbox"][1]
            dragging = d["id"] == self.drag_id
            if d["me"]:
                fill, border = QColor("#1d4ed8"), QColor("#60a5fa")
            elif d["online"] and (not d.get("allow_input", True) or not d.get("peer_accepts", True)):
                fill, border = QColor("#334155"), QColor("#94a3b8")
            elif d["online"]:
                fill, border = QColor("#0f766e"), QColor("#2dd4bf")
            else:
                fill, border = QColor("#30363d"), QColor("#6e7681")
            if dragging and self.drag_snap is None:
                border = QColor("#f85149")  # nowhere valid to drop it here
            fill.setAlpha(200 if not dragging else 150)
            for m in d["monitors"]:
                tl = self._to_screen(m[0] + ox, m[1] + oy)
                r = QRectF(tl.x(), tl.y(), m[2] * self.scale, m[3] * self.scale).adjusted(1, 1, -1, -1)
                p.setPen(QPen(border, 2 if dragging else 1.5))
                p.setBrush(QBrush(fill))
                p.drawRoundedRect(r, 4, 4)
            tl = self._to_screen(bx, by)
            box = QRectF(tl.x(), tl.y(), bw * self.scale, bh * self.scale)
            p.setPen(QColor("#ffffff"))
            f = QFont()
            f.setBold(True)
            f.setPointSize(max(8, min(13, int(box.height() / 8))))
            p.setFont(f)
            label = d["name"] + (" (this PC)" if d["me"] else "")
            sub = []
            paused_local = not d["me"] and not d.get("allow_input", True)
            paused_remote = not d["me"] and d.get("allow_input", True) and not d.get("peer_accepts", True)
            if not d["me"] and not d["online"]:
                sub.append("offline")
            elif paused_local:
                sub.append("input paused")
            elif paused_remote:
                sub.append("paused on other PC")
            if not d["me"] and not d.get("known_size", True):
                sub.append("size unknown until it connects")
            if not d.get("reachable", True) and not dragging and not paused_local and not paused_remote:
                sub.append("not touching this PC's screens")
            text = label + ("\n" + " · ".join(sub) if sub else "")
            p.drawText(box, Qt.AlignCenter | Qt.TextWordWrap, text)
        if self.drag_id is None:
            p.setPen(QPen(QColor("#3fb950"), 4, Qt.SolidLine, Qt.RoundCap))
            for e in self.edges:
                p.drawLine(self._to_screen(e[0], e[1]), self._to_screen(e[2], e[3]))

    # ---- dragging
    def _device_at(self, pos: QPointF) -> dict | None:
        wx, wy = self._to_world(pos)
        for d in reversed(self.devices):
            x, y, w, h = self.positions[d["id"]]
            if x <= wx < x + w and y <= wy < y + h:
                return d
        return None

    def mousePressEvent(self, ev) -> None:
        if ev.button() != Qt.LeftButton or len(self.devices) < 2:
            return
        d = self._device_at(ev.position())
        if d is None:
            return
        self.drag_id = d["id"]
        x, y, _, _ = self.positions[d["id"]]
        wx, wy = self._to_world(ev.position())
        self.drag_grab = QPointF(wx - x, wy - y)
        self.drag_raw = (x, y)
        self.drag_snap = (x, y)
        self.setCursor(Qt.ClosedHandCursor)

    def mouseMoveEvent(self, ev) -> None:
        if self.drag_id is None:
            self.setCursor(Qt.OpenHandCursor if len(self.devices) > 1 and self._device_at(ev.position()) else Qt.ArrowCursor)
            return
        wx, wy = self._to_world(ev.position())
        self.drag_raw = (wx - self.drag_grab.x(), wy - self.drag_grab.y())
        world_mons = {d["id"]: [list(m) for m in d["monitors"]] for d in self.devices}
        me = next((d["id"] for d in self.devices if d["me"]), None)
        self.drag_snap = snap_position(self.positions, self.drag_id, self.drag_raw, align=24 / self.scale,
                                       monitors=world_mons, anchor_id=me)
        self.update()

    def mouseReleaseEvent(self, ev) -> None:
        if self.drag_id is None or ev.button() != Qt.LeftButton:
            return
        drag_id, snap = self.drag_id, self.drag_snap
        self.drag_id = None
        self.drag_raw = None
        self.drag_snap = None
        self.setCursor(Qt.ArrowCursor)
        if snap is not None:
            x, y, w, h = self.positions[drag_id]
            if abs(snap[0] - x) > 0.5 or abs(snap[1] - y) > 0.5:
                self.positions[drag_id] = (round(snap[0]), round(snap[1]), w, h)
                self.tab.commit_positions({k: [v[0], v[1]] for k, v in self.positions.items()})
        self.update()


class DevicesTab(QWidget):
    def __init__(self) -> None:
        super().__init__()
        self.status: dict | None = None
        root = QVBoxLayout(self)
        root.setSpacing(10)

        top = QHBoxLayout()
        self.title = QLabel("This PC")
        self.title.setStyleSheet("font-size: 15px; font-weight: 700;")
        self.share = QCheckBox("Share this PC's mouse & keyboard")
        self.share.setToolTip("Allow moving this PC's cursor across edges onto paired devices")
        self.share.toggled.connect(self._on_share)
        self.accept = QCheckBox("Accept from paired PCs")
        self.accept.setToolTip("Allow paired devices to move their mouse and keyboard onto this PC (uncheck to pause without unpairing)")
        self.accept.toggled.connect(self._on_accept)
        self.state = QLabel("")
        self.state.setStyleSheet("color: #8b949e;")
        top.addWidget(self.title)
        top.addSpacing(12)
        top.addWidget(self.share)
        top.addSpacing(10)
        top.addWidget(self.accept)
        top.addStretch(1)
        top.addWidget(self.state)
        root.addLayout(top)

        arr_box = QGroupBox("Arrangement — drag a device to where it sits; the pointer crosses at the green edges")
        arr_l = QVBoxLayout(arr_box)
        self.view = ArrangementView(self)
        arr_l.addWidget(self.view)
        hint = QLabel("Ctrl+Alt+Shift+Esc always brings the pointer back to this PC.")
        hint.setStyleSheet("color: #8b949e;")
        arr_l.addWidget(hint)
        root.addWidget(arr_box, 3)

        # Pairing prompt (incoming code / outgoing code entry)
        self.pair_box = QGroupBox("Pairing")
        pl = QVBoxLayout(self.pair_box)
        self.pair_label = QLabel("")
        self.pair_label.setWordWrap(True)
        self.pair_label.setTextFormat(Qt.RichText)
        self.pair_label.setStyleSheet("font-size: 14px;")
        pl.addWidget(self.pair_label)
        code_row = QHBoxLayout()
        self.code_edit = QLineEdit()
        self.code_edit.setPlaceholderText("6-digit code shown on the other PC")
        self.code_edit.setMaxLength(7)
        self.code_edit.returnPressed.connect(self._submit_code)
        self.code_btn = QPushButton("Pair")
        self.code_btn.clicked.connect(self._submit_code)
        self.cancel_btn = QPushButton("Cancel")
        self.cancel_btn.clicked.connect(lambda: self._req({"cmd": "pair_cancel"}))
        self.dismiss_btn = QPushButton("OK")
        self.dismiss_btn.clicked.connect(lambda: self._req({"cmd": "pair_cancel"}))
        code_row.addWidget(self.code_edit, 1)
        code_row.addWidget(self.code_btn)
        code_row.addWidget(self.cancel_btn)
        code_row.addWidget(self.dismiss_btn)
        pl.addLayout(code_row)
        root.addWidget(self.pair_box)

        lists = QHBoxLayout()
        self.paired_box = QGroupBox("Paired devices")
        self.paired_l = QVBoxLayout(self.paired_box)
        self.nearby_box = QGroupBox("Other SlateLink PCs nearby")
        nb = QVBoxLayout(self.nearby_box)
        self.nearby_l = QVBoxLayout()
        nb.addLayout(self.nearby_l)
        add_row = QHBoxLayout()
        self.addr_edit = QLineEdit()
        self.addr_edit.setPlaceholderText("…or its address, e.g. 192.168.1.20")
        self.addr_edit.returnPressed.connect(self._pair_addr)
        add_btn = QPushButton("Pair")
        add_btn.clicked.connect(self._pair_addr)
        add_row.addWidget(self.addr_edit, 1)
        add_row.addWidget(add_btn)
        nb.addLayout(add_row)
        lists.addWidget(self.paired_box, 1)
        lists.addWidget(self.nearby_box, 1)
        root.addLayout(lists, 1)

        self.offline_row = QWidget()
        orow = QHBoxLayout(self.offline_row)
        orow.setContentsMargins(0, 0, 0, 0)
        olbl = QLabel("The device-sharing service (slatelink-kvm) isn't running.")
        obtn = QPushButton("Start it")
        obtn.clicked.connect(self._start_service)
        orow.addWidget(olbl)
        orow.addWidget(obtn)
        orow.addStretch(1)
        root.addWidget(self.offline_row)

        self._list_sig: tuple = ()
        self.timer = QTimer(self)
        self.timer.setInterval(700)
        self.timer.timeout.connect(self.refresh)
        self.timer.start()
        self.refresh()

    # ---- service calls
    def _req(self, req: dict) -> dict | None:
        r = kvm_request(req)
        if r is not None and not r.get("ok", False) and r.get("error"):
            QMessageBox.warning(self, "SlateLink devices", r["error"])
        self.refresh()
        return r

    def _start_service(self) -> None:
        try:
            subprocess.run(["systemctl", "--user", "start", "slatelink-kvm.service"], check=False, timeout=10)
        except (OSError, subprocess.SubprocessError):
            pass
        QTimer.singleShot(800, self.refresh)

    def _on_share(self, on: bool) -> None:
        if self.status is not None and bool(self.status.get("share_input")) != on:
            self._req({"cmd": "set_share", "on": on})

    def _on_accept(self, on: bool) -> None:
        if self.status is not None and bool(self.status.get("accept_input", True)) != on:
            self._req({"cmd": "set_accept", "on": on})

    def _on_peer_input(self, dev_id: str, on: bool) -> None:
        self._req({"cmd": "set_peer_input", "id": dev_id, "on": on})

    def _submit_code(self) -> None:
        code = "".join(c for c in self.code_edit.text() if c.isdigit())
        if len(code) != 6:
            QMessageBox.information(self, "SlateLink devices", "Type the 6-digit code shown on the other PC.")
            return
        self.code_edit.clear()
        self._req({"cmd": "pair_code", "code": code})

    def _pair_addr(self) -> None:
        addr = self.addr_edit.text().strip()
        if addr:
            self.addr_edit.clear()
            self._req({"cmd": "pair", "addr": addr})

    def commit_positions(self, positions: dict) -> None:
        self._req({"cmd": "set_positions", "positions": positions})

    # ---- refresh
    def refresh(self) -> None:
        if not self.isVisible():
            return  # hidden tab: no polling (showEvent refreshes at once)
        st = kvm_request({"cmd": "status"}, timeout=0.8)
        self.status = st if st and st.get("ok") else None
        self.offline_row.setVisible(self.status is None)
        if self.status is None:
            self.view.set_state([], [])
            self.state.setText("")
            self.pair_box.setVisible(False)
            self._fill_lists([], [])
            return
        st = self.status
        self.title.setText(f"This PC: {st['name']}")
        self.share.blockSignals(True)
        self.share.setChecked(bool(st["share_input"]))
        self.share.blockSignals(False)
        self.accept.blockSignals(True)
        self.accept.setChecked(bool(st.get("accept_input", True)))
        self.accept.blockSignals(False)
        if st.get("controlling"):
            state = f"Your mouse and keyboard are on {st['controlling']}"
        elif st.get("controlled_by"):
            state = f"{st['controlled_by']} is using this PC"
        elif not st.get("share_input", True) and not st.get("accept_input", True):
            state = "Mouse & keyboard passthrough paused (clipboard still active)"
        else:
            cap = st.get("capture", "")
            state = "Ready" if cap.startswith("ready") else f"Edge capture: {cap}"
        self.state.setText(state)
        self.view.set_state(st["devices"], [e["line"] for e in st.get("edges", [])])

        pairing = st.get("pairing", {})
        incoming, outgoing, msg = pairing.get("incoming"), pairing.get("outgoing"), pairing.get("message", "")
        show_code_entry = bool(outgoing and outgoing.get("state") == "enter_code")
        if incoming:
            name = html.escape(incoming["name"])
            text = (
                f"<b>{name}</b> wants to pair. Type this code on {name}:"
                f"<br><span style='font-size:28px; font-weight:800; letter-spacing:4px'>{html.escape(str(incoming['code']))}</span>"
            )
            if outgoing:  # both started pairing at once: show this side's step too
                text += "<br><br>" + html.escape(msg or "Pairing…")
            self.pair_label.setText(text)
        elif outgoing:
            self.pair_label.setText(html.escape(msg or "Pairing…"))
        else:
            self.pair_label.setText(html.escape(msg))
        self.pair_box.setVisible(bool(incoming or outgoing or msg))
        for w in (self.code_edit, self.code_btn):
            w.setVisible(show_code_entry)
        self.cancel_btn.setVisible(bool(incoming or outgoing))
        self.dismiss_btn.setVisible(bool(msg) and not (incoming or outgoing))
        self._fill_lists([d for d in st["devices"] if not d["me"]], st.get("discovered", []))

    def _fill_lists(self, paired: list[dict], nearby: list[dict]) -> None:
        sig = (
            tuple((d["id"], d["name"], d["online"], d.get("addr"), d.get("allow_input", True), d.get("peer_accepts", True)) for d in paired),
            tuple((d["id"], d["name"], d["addr"]) for d in nearby),
        )
        if sig == self._list_sig:
            return
        self._list_sig = sig
        for layout in (self.paired_l, self.nearby_l):
            while layout.count():
                item = layout.takeAt(0)
                if item.widget():
                    item.widget().deleteLater()
        for d in paired:
            row = QWidget()
            h = QHBoxLayout(row)
            h.setContentsMargins(0, 0, 0, 0)
            allow = bool(d.get("allow_input", True))
            peer_ok = bool(d.get("peer_accepts", True))
            dot = "🟢" if d["online"] and allow and peer_ok else ("🟡" if d["online"] else "⚪")
            note = ""
            if not allow:
                note = "  <span style='color:#d29922'>(input paused)</span>"
            elif not peer_ok:
                note = "  <span style='color:#d29922'>(paused on remote)</span>"
            h.addWidget(
                QLabel(f"{dot} <b>{html.escape(d['name'])}</b>  <span style='color:#8b949e'>{html.escape(d.get('addr') or '')}</span>{note}"),
                1,
            )
            inp = QCheckBox("Mouse & keyboard")
            inp.setChecked(allow)
            inp.setToolTip("Enable or pause mouse/keyboard passthrough with this PC without unpairing (clipboard sharing stays active)")
            inp.toggled.connect(lambda checked, i=d["id"]: self._on_peer_input(i, checked))
            h.addWidget(inp)
            rm = QPushButton("Remove")
            rm.clicked.connect(lambda _=False, i=d["id"], n=d["name"]: self._confirm_unpair(i, n))
            h.addWidget(rm)
            self.paired_l.addWidget(row)
        if not paired:
            self.paired_l.addWidget(QLabel("<span style='color:#8b949e'>None yet</span>"))
        for d in nearby:
            row = QWidget()
            h = QHBoxLayout(row)
            h.setContentsMargins(0, 0, 0, 0)
            h.addWidget(QLabel(f"<b>{html.escape(d['name'])}</b>  <span style='color:#8b949e'>{html.escape(d['addr'])}</span>"), 1)
            b = QPushButton("Pair")
            b.clicked.connect(lambda _=False, i=d["id"]: self._req({"cmd": "pair", "id": i}))
            h.addWidget(b)
            self.nearby_l.addWidget(row)
        if not nearby:
            self.nearby_l.addWidget(QLabel("<span style='color:#8b949e'>None found on this network</span>"))

    def _confirm_unpair(self, dev_id: str, name: str) -> None:
        if QMessageBox.question(self, "Remove device", f"Stop sharing with {name}? You can pair again later.") == QMessageBox.Yes:
            self._req({"cmd": "unpair", "id": dev_id})

    def showEvent(self, ev) -> None:
        super().showEvent(ev)
        self.refresh()

#!/usr/bin/env python3
"""
SlateLink Control Panel for Linux (Hyprland, GNOME, KDE) + Samsung Galaxy Tab S9.
Provides monitor topology (Mirror Main / Extend Virtual / Mirror Virtual / Pen Only),
resolution & aspect-ratio presets, encoder/transport tuning, S-Pen calibration,
and live ADB + host daemon management.
"""

from __future__ import annotations

import json
import math
import os
import subprocess
import sys
from pathlib import Path

from PySide6.QtCore import QTimer, Qt
from PySide6.QtGui import QFont, QGuiApplication
from PySide6.QtWidgets import (
    QApplication,
    QCheckBox,
    QComboBox,
    QDoubleSpinBox,
    QFormLayout,
    QGroupBox,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QMainWindow,
    QScrollArea,
    QTabWidget,
    QMessageBox,
    QPlainTextEdit,
    QPushButton,
    QSlider,
    QSpinBox,
    QVBoxLayout,
    QWidget,
)

from slatelink_common import (
    AUDIO_PORT,
    CACHE_DIR,
    CONFIG_PATH,
    CONTROL_PORT,
    DEFAULT_TABLET_APPS,
    INPUT_PORT,
    VIDEO_PORT,
    adb_binary,
    agent_request,
    save_config,
    build_host_args,
    compositor_gpu,
    desktop_name,
    host_binary,
    is_hyprland,
    resolved_pen_output,
    user_monitor_rule_file,
)

OBSIDIAN_FLAGS_PATH = Path.home() / ".config" / "obsidian" / "user-flags.conf"
OBSIDIAN_FLAG_MARKER = "# slatelink-xwayland-pen-fix"

ASPECT_PRESETS = [
    ("16:10 — 2560×1600 (Tab S9 Native)", 2560, 1600),
    ("16:10 — 1920×1200 (Crisp)", 1920, 1200),
    ("16:10 — 1280×800 (Lowest Latency)", 1280, 800),
    ("16:9 — 2560×1440 (QHD)", 2560, 1440),
    ("16:9 — 1920×1080 (FHD)", 1920, 1080),
    ("3:2 — 2160×1440", 2160, 1440),
    ("4:3 — 1600×1200", 1600, 1200),
    ("Match Selected Monitor", 0, 0),
    ("Custom", -1, -1),
]


class SlateLinkWindow(QMainWindow):
    def __init__(self) -> None:
        super().__init__()
        self.hyprland = is_hyprland()
        self.setWindowTitle(f"SlateLink Control Panel — {desktop_name()} + Galaxy Tab S9")
        self._fit_to_screen()

        self.host_bin = host_binary()
        self.adb_bin = adb_binary()

        self.agent_status = "stopped"   # from the SlateLink agent (the one place that runs SlateLink)
        self.agent_owner = "-"
        self.log_pos = (0, 0)           # (inode, offset) in the host log being shown
        self.monitors_info: list[dict] = []

        self._build_ui()
        self._apply_dark_style()
        self._refresh_monitors()
        self._load_config()
        self._refresh_adb_status()

        # Every setting applies right away: saved, and pushed to a running session (debounced).
        self.apply_timer = QTimer(self)
        self.apply_timer.setSingleShot(True)
        self.apply_timer.setInterval(700)
        self.apply_timer.timeout.connect(self._apply_settings_now)
        self._connect_settings_widgets()

        self.poll_timer = QTimer(self)
        self.poll_timer.setInterval(2500)
        self.poll_timer.timeout.connect(self._refresh_adb_status)
        self.poll_timer.start()

    def _build_ui(self) -> None:
        central = QWidget()
        root = QVBoxLayout(central)
        root.setSpacing(10)

        # Status bar row
        status_row = QHBoxLayout()
        self.adb_badge = QLabel("Tab S9: Checking...")
        self.daemon_badge = QLabel("Daemon: Stopped")
        self.monitor_badge = QLabel("Monitors: ...")
        for lbl in (self.adb_badge, self.daemon_badge, self.monitor_badge):
            lbl.setStyleSheet(
                "padding: 6px 10px; border-radius: 6px; background: #1e2430; font-weight: 600;"
            )
            status_row.addWidget(lbl)
        status_row.addStretch(1)
        root.addLayout(status_row)

        # Two main columns
        cols = QHBoxLayout()
        cols.setSpacing(12)

        # Left column: Monitor & Aspect
        mon_box = QGroupBox("Monitor Topology, Aspect & Resolution")
        mon_form = QFormLayout(mon_box)

        self.mode_combo = QComboBox()
        self.mode_combo.addItem("Mirror — tablet shows the laptop screen", "mirror_direct")
        self.mode_combo.addItem(
            "Extend — tablet is a second monitor" + (" (SLATELINK-1)" if self.hyprland else ""), "extend"
        )
        self.mode_combo.addItem("Pen Tablet Only (No Video Stream)", "pen_only")
        self.mode_combo.currentIndexChanged.connect(self._on_mode_changed)
        mon_form.addRow("Display Mode:", self.mode_combo)

        src_row = QHBoxLayout()
        self.source_mon_combo = QComboBox()
        self.refresh_mon_btn = QPushButton("Refresh")
        self.refresh_mon_btn.clicked.connect(self._refresh_monitors)
        src_row.addWidget(self.source_mon_combo, 1)
        src_row.addWidget(self.refresh_mon_btn)
        mon_form.addRow("Main / Source Monitor:", src_row)

        self.pos_combo = QComboBox()
        for label, val in [
            ("Right of Main", "right"),
            ("Left of Main", "left"),
            ("Above Main", "above"),
            ("Below Main", "below"),
            ("Auto", "auto"),
        ]:
            self.pos_combo.addItem(label, val)
        mon_form.addRow("Virtual Placement:", self.pos_combo)

        self.scale_spin = QDoubleSpinBox()
        self.scale_spin.setRange(0.5, 3.0)
        self.scale_spin.setSingleStep(0.05)
        self.scale_spin.setValue(1.0)
        mon_form.addRow("Virtual Scale:", self.scale_spin)
        self.rule_note = QLabel()
        self.rule_note.setWordWrap(True)
        self.rule_note.setStyleSheet("color: #93c5fd;")
        mon_form.addRow("", self.rule_note)

        self.aspect_preset_combo = QComboBox()
        for label, w, h in ASPECT_PRESETS:
            self.aspect_preset_combo.addItem(label, (w, h))
        self.aspect_preset_combo.currentIndexChanged.connect(self._on_aspect_preset_changed)
        mon_form.addRow("Aspect / Resolution:", self.aspect_preset_combo)

        res_row = QHBoxLayout()
        self.width_spin = QSpinBox()
        self.width_spin.setRange(640, 4096)
        self.width_spin.setSingleStep(16)
        self.width_spin.setValue(2560)
        self.height_spin = QSpinBox()
        self.height_spin.setRange(480, 2560)
        self.height_spin.setSingleStep(16)
        self.height_spin.setValue(1600)
        self.aspect_readout = QLabel("16:10 (1.60)")
        self.width_spin.valueChanged.connect(self._update_aspect_readout)
        self.height_spin.valueChanged.connect(self._update_aspect_readout)
        res_row.addWidget(self.width_spin)
        res_row.addWidget(QLabel("×"))
        res_row.addWidget(self.height_spin)
        res_row.addWidget(self.aspect_readout)
        mon_form.addRow("Stream Size:", res_row)

        self.fps_combo = QComboBox()
        for label, fps in (
            ("90 Hz — locked & stable (recommended)", 90),
            ("60 Hz — locked, lowest load", 60),
            ("120 Hz — smoothest (integrated GPUs may not sustain it)", 120),
        ):
            self.fps_combo.addItem(label, fps)
        mon_form.addRow("Refresh Rate:", self.fps_combo)

        self.aspect_borders_chk = QCheckBox("Preserve source aspect borders on GPU (--aspect-borders)")
        self.aspect_borders_chk.setChecked(True)
        mon_form.addRow("", self.aspect_borders_chk)

        cols.addWidget(mon_box, 1)

        # Right column: Transport, Encoder & S-Pen
        pen_box = QGroupBox("Transport, Encoder & S-Pen Mapping")
        pen_form = QFormLayout(pen_box)

        self.transport_combo = QComboBox()
        self.transport_combo.addItem("USB-C ADB Reverse (Lowest Latency)", "usb")
        self.transport_combo.addItem("Wi-Fi 6E (UDP / RTP)", "wifi")
        self.transport_combo.currentIndexChanged.connect(self._on_transport_changed)
        pen_form.addRow("Transport:", self.transport_combo)

        self.tablet_ip_edit = QLineEdit("192.168.1.50")
        pen_form.addRow("Tablet IP (Wi-Fi):", self.tablet_ip_edit)

        pen_form.addRow("Ports:", QLabel(
            f"{VIDEO_PORT} video · {INPUT_PORT} input · {AUDIO_PORT} audio · {CONTROL_PORT} control (fixed)"
        ))

        self.encoder_combo = QComboBox()
        gpu = compositor_gpu()
        auto_pick = "NVIDIA NVENC" if gpu == "nvidia" else "VA-API"
        gpu_label = {"nvidia": "NVIDIA", "intel": "Intel"}.get(gpu, "this GPU")
        self.encoder_combo.addItem(f"Auto — {desktop_name()} is on {gpu_label} → {auto_pick}", "auto")
        self.encoder_combo.addItem("VA-API — Intel / AMD (vah265enc)", "vaapi")
        self.encoder_combo.addItem("NVIDIA NVENC (nvh265enc)", "nvenc")
        self.encoder_combo.setToolTip("Auto uses the hardware encoder of the GPU the desktop renders on.")
        pen_form.addRow("Hardware Encoder:", self.encoder_combo)

        br_row = QHBoxLayout()
        self.bitrate_slider = QSlider(Qt.Orientation.Horizontal)
        self.bitrate_slider.setRange(8, 80)
        self.bitrate_slider.setValue(32)
        self.bitrate_lbl = QLabel("32 Mbps")
        self.bitrate_slider.valueChanged.connect(
            lambda v: self.bitrate_lbl.setText(f"{v} Mbps")
        )
        br_row.addWidget(self.bitrate_slider, 1)
        br_row.addWidget(self.bitrate_lbl)
        pen_form.addRow("Bitrate:", br_row)

        pen_target_row = QHBoxLayout()
        self.pen_target_combo = QComboBox()
        self.apply_pen_map_btn = QPushButton("Apply Now")
        self.apply_pen_map_btn.clicked.connect(self._apply_live_tablet_mapping)
        pen_target_row.addWidget(self.pen_target_combo, 1)
        pen_target_row.addWidget(self.apply_pen_map_btn)
        pen_form.addRow("S-Pen Maps To:", pen_target_row)

        self.pressure_combo = QComboBox()
        for label, val in [
            ("Linear", "linear"),
            ("Soft", "soft"),
            ("Firm", "firm"),
            ("S-Curve", "s-curve"),
            ("Custom Gamma", "custom"),
        ]:
            self.pressure_combo.addItem(label, val)
        pen_form.addRow("Pressure Curve:", self.pressure_combo)

        self.gamma_spin = QDoubleSpinBox()
        self.gamma_spin.setRange(0.35, 2.50)
        self.gamma_spin.setSingleStep(0.05)
        self.gamma_spin.setValue(1.0)
        pen_form.addRow("Custom Gamma:", self.gamma_spin)

        tilt_row = QHBoxLayout()
        self.tilt_scale_spin = QDoubleSpinBox()
        self.tilt_scale_spin.setRange(0.25, 2.50)
        self.tilt_scale_spin.setSingleStep(0.05)
        self.tilt_scale_spin.setValue(1.0)
        self.inv_tilt_x = QCheckBox("Invert X")
        self.inv_tilt_y = QCheckBox("Invert Y")
        tilt_row.addWidget(self.tilt_scale_spin)
        tilt_row.addWidget(self.inv_tilt_x)
        tilt_row.addWidget(self.inv_tilt_y)
        pen_form.addRow("Tilt Scale / Flip:", tilt_row)

        cols.addWidget(pen_box, 1)
        root.addLayout(cols)

        # S-Pen side button + app compatibility
        btn_box = QGroupBox("Pen, Touch, Keyboard & Mouse")
        btn_form = QFormLayout(btn_box)

        self.pen_btn_action = QComboBox()
        self.pen_btn_action.addItem("Stylus button (apps treat it as right-click)", "stylus")
        self.pen_btn_action.addItem("Keyboard shortcut (map it to Eraser in your app)", "key")
        self.pen_btn_action.addItem("Eraser while held (Krita / GIMP / Xournal++)", "eraser")
        self.pen_btn_action.addItem("Disabled", "disabled")
        self.pen_btn_action.currentIndexChanged.connect(self._on_pen_btn_changed)
        btn_preset_row = QHBoxLayout()
        btn_preset_row.addWidget(self.pen_btn_action, 1)
        self.excalidraw_preset_btn = QPushButton("Excalidraw Eraser Preset")
        self.excalidraw_preset_btn.setToolTip("Press side button → E (eraser); release → P (back to the pen)")
        self.excalidraw_preset_btn.clicked.connect(self._apply_excalidraw_preset)
        btn_preset_row.addWidget(self.excalidraw_preset_btn)
        btn_form.addRow("Side Button Does:", btn_preset_row)

        key_row = QHBoxLayout()
        self.pen_btn_key = QLineEdit("e")
        self.pen_btn_key.setPlaceholderText("e.g.  e   ctrl+z   shift+F5")
        self.pen_btn_mode = QComboBox()
        self.pen_btn_mode.addItem("Tap on press", "tap")
        self.pen_btn_mode.addItem("Hold while pressed", "hold")
        self.pen_btn_mode.currentIndexChanged.connect(self._on_pen_btn_changed)
        self.pen_btn_release_key = QLineEdit("p")
        self.pen_btn_release_key.setPlaceholderText("optional, e.g.  p")
        key_row.addWidget(QLabel("Press:"))
        key_row.addWidget(self.pen_btn_key, 1)
        key_row.addWidget(self.pen_btn_mode)
        key_row.addWidget(QLabel("On release:"))
        key_row.addWidget(self.pen_btn_release_key, 1)
        btn_form.addRow("Shortcut:", key_row)

        self.pen_mode_combo = QComboBox()
        self.pen_mode_combo.addItem("Auto — drawing tablet in drawing apps, taps click everywhere else", "auto")
        self.pen_mode_combo.addItem("Drawing tablet always (pressure/tilt; taps only click in tablet-aware apps)", "tablet")
        self.pen_mode_combo.addItem("Mouse always (taps click everywhere, no pressure)", "mouse")
        self.pen_mode_combo.currentIndexChanged.connect(self._on_pen_mode_changed)
        btn_form.addRow("Pen Mode:", self.pen_mode_combo)

        self.tablet_apps_edit = QLineEdit(DEFAULT_TABLET_APPS)
        self.tablet_apps_edit.setToolTip(
            "Window-class fragments (comma separated) that get the pressure tablet in Auto mode.\n"
            "Find a class with: hyprctl activewindow | grep class (Hyprland only)"
        )
        btn_form.addRow("Drawing Apps:", self.tablet_apps_edit)

        fwd_row = QHBoxLayout()
        self.touch_chk = QCheckBox("Finger touch")
        self.keyboard_chk = QCheckBox("Keyboard")
        self.mouse_chk = QCheckBox("Mouse / touchpad")
        self.gamepad_chk = QCheckBox("Game controllers")
        for chk in (self.touch_chk, self.keyboard_chk, self.mouse_chk, self.gamepad_chk):
            chk.setChecked(True)
            fwd_row.addWidget(chk)
        fwd_row.addStretch(1)
        btn_form.addRow("Forward from Tablet:", fwd_row)

        self.audio_chk = QCheckBox(
            "Play this PC's audio on the tablet (whatever is playing; raw PCM, ~30 ms delay)"
        )
        self.audio_chk.setChecked(True)
        btn_form.addRow("Audio:", self.audio_chk)

        obs_row = QHBoxLayout()
        self.obsidian_fix_chk = QCheckBox(
            "Run Obsidian under XWayland — fixes mouse clicks being ignored after using the pen (restart Obsidian)"
        )
        self.obsidian_fix_chk.setChecked(self._obsidian_fix_enabled())
        self.obsidian_fix_chk.toggled.connect(self._set_obsidian_fix)
        obs_row.addWidget(self.obsidian_fix_chk, 1)
        btn_form.addRow("Obsidian:", obs_row)

        root.addWidget(btn_box)

        # Action buttons
        btn_row = QHBoxLayout()
        self.start_btn = QPushButton("▶  Start SlateLink")
        self.start_btn.setMinimumHeight(40)
        self.start_btn.clicked.connect(self._toggle_running)

        self.launch_app_btn = QPushButton("Open App on Tab S9")
        self.launch_app_btn.setMinimumHeight(40)
        self.launch_app_btn.clicked.connect(self._launch_tablet_app)

        self.reset_token_btn = QPushButton("Reset Portal Picker Cache")
        self.reset_token_btn.setMinimumHeight(40)
        self.reset_token_btn.clicked.connect(self._reset_portal_tokens)

        self.save_btn = QPushButton("Save Settings")
        self.save_btn.setMinimumHeight(40)
        self.save_btn.clicked.connect(lambda: self._save_config(notify=True))

        btn_row.addWidget(self.start_btn, 2)
        btn_row.addWidget(self.launch_app_btn, 1)
        btn_row.addWidget(self.reset_token_btn, 1)
        btn_row.addWidget(self.save_btn, 1)
        root.addLayout(btn_row)

        # Live logs
        self.log_view = QPlainTextEdit()
        self.log_view.setReadOnly(True)
        self.log_view.setMaximumBlockCount(400)
        self.log_view.setFont(QFont("monospace", 9))
        root.addWidget(self.log_view, 1)

        # Tabs: the tablet settings above, and sharing this PC's mouse/keyboard with other PCs.
        tabs = QTabWidget()
        tabs.addTab(self._scrollable(central), "Tablet")
        try:
            from slatelink_devices import DevicesTab

            tabs.addTab(self._scrollable(DevicesTab()), "Devices")
        except Exception as e:  # the tablet panel must keep working whatever happens here
            print(f"Devices tab unavailable: {e}", file=sys.stderr)
        self.setCentralWidget(tabs)
        self._on_mode_changed()
        self._on_transport_changed()
        self._on_pen_btn_changed()

    @staticmethod
    def _scrollable(page: QWidget) -> QScrollArea:
        """A tab page that scrolls instead of clipping when the screen is small (game mode's
        1280x800, scaled displays)."""
        area = QScrollArea()
        area.setWidget(page)
        area.setWidgetResizable(True)
        area.setFrameShape(QScrollArea.NoFrame)
        area.setHorizontalScrollBarPolicy(Qt.ScrollBarAsNeeded)
        return area

    def _fit_to_screen(self) -> None:
        """Open at a comfortable size that never exceeds the screen it's on."""
        screen = QGuiApplication.primaryScreen()
        avail = screen.availableGeometry() if screen else None
        if avail is None:
            self.resize(980, 860)
            return
        w = min(980, int(avail.width() * 0.95))
        h = min(860, int(avail.height() * 0.92))
        self.resize(w, h)
        self.setMinimumSize(min(560, w), min(420, h))

    def _apply_dark_style(self) -> None:
        self.setStyleSheet(
            """
            QWidget { background: #12161f; color: #e6edf3; font-size: 13px; }
            QGroupBox { border: 1px solid #2b3344; border-radius: 8px; margin-top: 10px; padding-top: 10px; font-weight: 600; }
            QGroupBox::title { subcontrol-origin: margin; left: 10px; padding: 0 4px; color: #7dd3fc; }
            QComboBox, QSpinBox, QDoubleSpinBox, QLineEdit, QPlainTextEdit {
                background: #1a202c; border: 1px solid #303a4f; border-radius: 5px; padding: 5px 8px;
            }
            QPushButton {
                background: #232b3b; border: 1px solid #38445c; border-radius: 6px; padding: 6px 12px; font-weight: 600;
            }
            QPushButton:hover { background: #2d384d; }
            QTabWidget::pane { border: 1px solid #2b3344; border-radius: 6px; top: -1px; }
            QTabBar::tab { background: #1a202c; border: 1px solid #2b3344; padding: 7px 18px; margin-right: 2px;
                           border-top-left-radius: 6px; border-top-right-radius: 6px; }
            QTabBar::tab:selected { background: #232b3b; color: #7dd3fc; }
            """
        )
        self.start_btn.setStyleSheet(
            "background: #1d4ed8; border: 1px solid #3b82f6; border-radius: 6px; font-weight: 700;"
        )

    def _log(self, msg: str) -> None:
        self.log_view.appendPlainText(msg.rstrip())

    def _refresh_monitors(self) -> None:
        # Repopulating the monitor lists is not a settings change.
        was_loading = getattr(self, "_loading", False)
        self._loading = True
        try:
            self._refresh_monitors_lists()
        finally:
            self._loading = was_loading

    def _query_monitors(self) -> list[dict]:
        """Monitors as Hyprland reports them (hyprctl -j); elsewhere from Qt (Wayland outputs:
        connector names like DP-1, physical pixels)."""
        if self.hyprland:
            try:
                raw = subprocess.check_output(["hyprctl", "monitors", "-j"], text=True, timeout=2)
                return json.loads(raw)
            except Exception as exc:
                self._log(f"[GUI] Failed to query hyprctl monitors: {exc}")
                return []
        primary = QGuiApplication.primaryScreen()
        mons = []
        for scr in QGuiApplication.screens():
            g = scr.geometry()
            dpr = scr.devicePixelRatio()
            mons.append({
                "name": scr.name(),
                "width": round(g.width() * dpr),
                "height": round(g.height() * dpr),
                "refreshRate": scr.refreshRate(),
                "scale": dpr,
                "focused": scr == primary,
            })
        return mons

    def _refresh_monitors_lists(self) -> None:
        prev_src = self.source_mon_combo.currentData()
        prev_pen = self.pen_target_combo.currentData()
        self.source_mon_combo.clear()
        self.pen_target_combo.clear()
        self.pen_target_combo.addItem("Follow Display Mode (Recommended)", "auto")
        self.pen_target_combo.addItem("All Monitors (Span)", "all")
        if self.hyprland:
            self.pen_target_combo.addItem("SLATELINK-1 (Virtual)", "SLATELINK-1")
        self.monitors_info = self._query_monitors()

        summaries = []
        for mon in self.monitors_info:
            name = mon.get("name", "")
            w = mon.get("width", 0)
            h = mon.get("height", 0)
            hz = mon.get("refreshRate", 0.0)
            summaries.append(f"{name} {w}×{h}@{hz:.0f}")
            if name != "SLATELINK-1":
                self.source_mon_combo.addItem(f"{name} ({w}×{h} @ {hz:.0f}Hz)", name)
            self.pen_target_combo.addItem(f"{name} ({w}×{h})", name)

        if self.source_mon_combo.count() == 0:
            self.source_mon_combo.addItem("Main monitor", "")

        if prev_src:
            idx = self.source_mon_combo.findData(prev_src)
            if idx >= 0:
                self.source_mon_combo.setCurrentIndex(idx)
        if prev_pen:
            idx = self.pen_target_combo.findData(prev_pen)
            if idx >= 0:
                self.pen_target_combo.setCurrentIndex(idx)

        self.monitor_badge.setText(
            "Monitors: " + (", ".join(summaries) if summaries else "Unknown")
        )

    def _refresh_adb_status(self) -> None:
        try:
            out = subprocess.check_output([self.adb_bin, "devices", "-l"], text=True, timeout=2)
            lines = [ln.strip() for ln in out.splitlines()[1:] if ln.strip()]
            if not lines:
                self.adb_badge.setText("Tab S9: Not plugged in")
                self.adb_badge.setStyleSheet(
                    "padding: 6px 10px; border-radius: 6px; background: #3b2323; font-weight: 600;"
                )
            elif any("unauthorized" in ln for ln in lines):
                self.adb_badge.setText("Tab S9: Unauthorized (tap Allow)")
                self.adb_badge.setStyleSheet(
                    "padding: 6px 10px; border-radius: 6px; background: #4b3b18; font-weight: 600;"
                )
            else:
                self.adb_badge.setText("Tab S9: ADB Ready")
                self.adb_badge.setStyleSheet(
                    "padding: 6px 10px; border-radius: 6px; background: #183d2b; font-weight: 600;"
                )
        except Exception:
            self.adb_badge.setText("Tab S9: adb missing")
        self._refresh_daemon_badge()

    def _refresh_daemon_badge(self) -> None:
        """Ask the agent what's running (whoever started it: panel or tablet)."""
        try:
            reply = agent_request("STATUS", timeout=3)[0].split()
            self.agent_status = reply[1] if len(reply) > 1 else "stopped"
            fields = dict(p.split("=", 1) for p in reply[2:] if "=" in p)
            self.agent_owner = fields.get("owner", "-")
            transport = fields.get("transport", "-")
            running = self.agent_status == "running"
            text = (f"Daemon: Running ({'tablet' if self.agent_owner == 'tablet' else 'panel'}, {transport})"
                    if running else "Daemon: Stopped")
        except (OSError, IndexError, ValueError):
            self.agent_status = "stopped"
            running = False
            text = "Daemon: agent not running (systemctl --user start slatelink-agent)"
        self.daemon_badge.setText(text)
        self.daemon_badge.setStyleSheet(
            "padding: 6px 10px; border-radius: 6px; background: %s; font-weight: 600;"
            % ("#183d2b" if running else "#1e2430")
        )
        if running:
            self.start_btn.setText("■  Stop SlateLink")
            self.start_btn.setStyleSheet(
                "background: #b91c1c; border: 1px solid #ef4444; border-radius: 6px; font-weight: 700;"
            )
        else:
            self.start_btn.setText("▶  Start SlateLink")
            self.start_btn.setStyleSheet(
                "background: #1d4ed8; border: 1px solid #3b82f6; border-radius: 6px; font-weight: 700;"
            )
        self._tail_host_log()

    def _tail_host_log(self) -> None:
        """Show what slatelink-host prints (the agent writes it to ~/.cache/slatelink/host.log)."""
        path = CACHE_DIR / "host.log"
        try:
            st = path.stat()
        except OSError:
            return
        inode, pos = self.log_pos
        if st.st_ino != inode or st.st_size < pos:
            pos = max(0, st.st_size - 4000) if inode == 0 else 0  # new session's log
        if st.st_size == pos:
            self.log_pos = (st.st_ino, pos)
            return
        try:  # rotated/removed between stat() and open(): try again next tick
            with open(path, "rb") as f:
                f.seek(pos)
                data = f.read(64_000)
        except OSError:
            return
        self.log_pos = (st.st_ino, pos + len(data))
        lines = [ln for ln in data.decode("utf-8", "replace").splitlines()
                 if "Error sending UDP packets" not in ln and "gstmultiudpsink.c" not in ln]
        if lines:
            self._log("\n".join(lines))

    def _on_mode_changed(self) -> None:
        mode = self.mode_combo.currentData()
        is_extend = mode == "extend"
        is_pen_only = mode == "pen_only"
        rule_file = user_monitor_rule_file() if self.hyprland else None
        own_rule = is_extend and rule_file is not None
        hypr = self.hyprland
        self.pos_combo.setEnabled(hypr and is_extend and not own_rule)
        self.scale_spin.setEnabled(hypr and is_extend and not own_rule)
        # Off Hyprland the desktop decides these: the screen-share dialog picks the mirrored
        # monitor, the desktop maps the pen, and the pen is a standard drawing tablet everywhere.
        self.source_mon_combo.setEnabled(hypr)
        self.pen_target_combo.setEnabled(hypr)
        self.apply_pen_map_btn.setEnabled(hypr)
        self.pen_mode_combo.setEnabled(hypr)
        self.tablet_apps_edit.setEnabled(hypr and self.pen_mode_combo.currentData() == "auto")
        if not hypr:
            name = desktop_name()
            if is_extend:
                note = (f"{name} adds the tablet as a real monitor while SlateLink runs (size = Stream Size "
                        "below). Arrange, scale or rotate it in the system's display settings.")
            elif is_pen_only:
                note = f"{name} maps the pen and touch to your monitors."
            else:
                note = (f"{name} asks which screen to share the first time (tick “Remember”); "
                        "“Reset Portal Picker Cache” asks again. Pen and touch follow the shared screen.")
            self.rule_note.setText(note + " Per-app pen mode needs Hyprland; here the pen is a "
                                   "drawing tablet everywhere.")
            self.rule_note.show()
        elif rule_file is not None:
            self.rule_note.setText(
                f"Virtual display (SLATELINK-1) is set by your Hyprland rule in {rule_file.name} "
                "(HyprMod / config): its resolution, refresh, position, scale and rotation are used "
                "in Extend mode, live. Resolution below applies to Mirror only."
            )
            self.rule_note.show()
        else:
            self.rule_note.hide()
        self.aspect_preset_combo.setEnabled(not is_pen_only and not own_rule)
        self.width_spin.setEnabled(not is_pen_only and not own_rule)
        self.height_spin.setEnabled(not is_pen_only and not own_rule)
        self.fps_combo.setEnabled(not is_pen_only)
        self.aspect_borders_chk.setEnabled(not is_pen_only)

    def _on_pen_btn_changed(self) -> None:
        is_key = self.pen_btn_action.currentData() == "key"
        self.pen_btn_key.setEnabled(is_key)
        self.pen_btn_mode.setEnabled(is_key)
        self.pen_btn_release_key.setEnabled(is_key and self.pen_btn_mode.currentData() == "tap")

    def _on_pen_mode_changed(self) -> None:
        self.tablet_apps_edit.setEnabled(self.hyprland and self.pen_mode_combo.currentData() == "auto")

    def _apply_excalidraw_preset(self) -> None:
        idx = self.pen_btn_action.findData("key")
        self.pen_btn_action.setCurrentIndex(idx)
        self.pen_btn_key.setText("e")
        self.pen_btn_mode.setCurrentIndex(self.pen_btn_mode.findData("tap"))
        self.pen_btn_release_key.setText("p")
        self._log("[GUI] Side button: press → E (Excalidraw eraser), release → P (pen). Restart SlateLink to apply.")

    def _obsidian_fix_enabled(self) -> bool:
        try:
            return OBSIDIAN_FLAG_MARKER in OBSIDIAN_FLAGS_PATH.read_text()
        except OSError:
            return False

    def _current_scale(self) -> float:
        for mon in self.monitors_info:
            if mon.get("name") != "SLATELINK-1" and mon.get("focused", True):
                try:
                    return float(mon.get("scale", 1.0))
                except (TypeError, ValueError):
                    pass
        return 1.0

    def _set_obsidian_fix(self, enabled: bool) -> None:
        try:
            lines = OBSIDIAN_FLAGS_PATH.read_text().splitlines() if OBSIDIAN_FLAGS_PATH.exists() else []
            # Drop our previous block (marker line + the flag lines that follow it).
            kept: list[str] = []
            skip = 0
            for ln in lines:
                if ln.strip() == OBSIDIAN_FLAG_MARKER:
                    skip = 2
                    continue
                if skip:
                    skip -= 1
                    continue
                kept.append(ln)
            if enabled:
                kept += [
                    OBSIDIAN_FLAG_MARKER,
                    "--ozone-platform=x11",
                    f"--force-device-scale-factor={self._current_scale():.4g}",
                ]
            if kept:
                OBSIDIAN_FLAGS_PATH.parent.mkdir(parents=True, exist_ok=True)
                OBSIDIAN_FLAGS_PATH.write_text("\n".join(kept) + "\n")
            elif OBSIDIAN_FLAGS_PATH.exists():
                OBSIDIAN_FLAGS_PATH.unlink()
            state = "enabled" if enabled else "disabled"
            self._log(f"[GUI] Obsidian XWayland pen fix {state} ({OBSIDIAN_FLAGS_PATH}). Restart Obsidian to apply.")
        except OSError as exc:
            self._log(f"[GUI] Could not update {OBSIDIAN_FLAGS_PATH}: {exc}")

    def _on_transport_changed(self) -> None:
        is_wifi = self.transport_combo.currentData() == "wifi"
        self.tablet_ip_edit.setEnabled(is_wifi)

    def _on_aspect_preset_changed(self) -> None:
        data = self.aspect_preset_combo.currentData()
        if not data:
            return
        w, h = data
        if w == 0 and h == 0:
            src = self.source_mon_combo.currentData()
            for mon in self.monitors_info:
                if mon.get("name") == src:
                    w, h = int(mon["width"]), int(mon["height"])
                    break
        if w > 0 and h > 0:
            self.width_spin.setValue(w)
            self.height_spin.setValue(h)

    def _update_aspect_readout(self) -> None:
        w = max(1, self.width_spin.value())
        h = max(1, self.height_spin.value())
        g = math.gcd(w, h)
        self.aspect_readout.setText(f"{w // g}:{h // g} ({w / h:.2f})")

    def _resolved_pen_output(self) -> str:
        return resolved_pen_output(self._collect_config())

    def _apply_live_tablet_mapping(self) -> None:
        if not self.hyprland:
            return
        target = self._resolved_pen_output()
        mapped = "" if target == "all" else target
        expr = f'hl.device({{ name = "slatelink-s-pen-digitizer", output = "{mapped}" }})'
        try:
            subprocess.run(["hyprctl", "eval", expr], check=False, timeout=2)
            self._log(f"[GUI] Mapped S-Pen digitizer to output: {target}")
        except Exception as exc:
            self._log(f"[GUI] Failed to map S-Pen: {exc}")

    def _build_host_args(self) -> list[str]:
        return build_host_args(self._collect_config(), log=self._log)

    def _is_running(self) -> bool:
        return self.agent_status == "running"

    def _connect_settings_widgets(self) -> None:
        from PySide6.QtWidgets import QAbstractSlider
        names = [
            "mode_combo", "source_mon_combo", "pos_combo", "scale_spin", "aspect_preset_combo",
            "width_spin", "height_spin", "fps_combo", "aspect_borders_chk", "transport_combo",
            "tablet_ip_edit", "encoder_combo", "bitrate_slider", "pen_target_combo", "pressure_combo",
            "gamma_spin", "tilt_scale_spin", "inv_tilt_x", "inv_tilt_y", "pen_mode_combo",
            "tablet_apps_edit", "touch_chk", "keyboard_chk", "mouse_chk", "gamepad_chk", "audio_chk",
            "pen_btn_action", "pen_btn_key", "pen_btn_mode", "pen_btn_release_key",
        ]
        for name in names:
            w = getattr(self, name, None)
            if w is None:
                continue
            if isinstance(w, QComboBox):
                w.currentIndexChanged.connect(self._on_setting_changed)
            elif isinstance(w, QCheckBox):
                w.toggled.connect(self._on_setting_changed)
            elif isinstance(w, QLineEdit):
                w.editingFinished.connect(self._on_setting_changed)
            elif isinstance(w, QAbstractSlider):
                w.sliderReleased.connect(self._on_setting_changed)
                w.valueChanged.connect(lambda _v, sl=w: None if sl.isSliderDown() else self._on_setting_changed())
            else:  # spin boxes
                w.valueChanged.connect(self._on_setting_changed)

    def _on_setting_changed(self, *_args) -> None:
        if getattr(self, "_loading", False):
            return
        self.apply_timer.start()  # restart the debounce

    def _apply_settings_now(self) -> None:
        self._save_config(notify=False)
        if not self._is_running():
            return
        try:
            reply = agent_request("APPLY")[0]
            self._log(f"[GUI] Settings applied: {reply}")
        except (OSError, IndexError) as exc:
            self._log(f"[GUI] Could not apply settings (agent not reachable): {exc}")
        self._refresh_daemon_badge()
        QTimer.singleShot(900, self._refresh_monitors)

    def _toggle_running(self) -> None:
        if self._is_running():
            self._stop_daemon()
        else:
            self._start_daemon()

    def _agent(self, *lines: str) -> list[str] | None:
        try:
            return agent_request(*lines)
        except OSError as exc:
            QMessageBox.warning(
                self, "SlateLink agent not running",
                f"The SlateLink agent (which runs SlateLink) isn't reachable:\n{exc}\n\n"
                "Start it with:  systemctl --user enable --now slatelink-agent",
            )
            return None

    def _start_daemon(self) -> None:
        self._save_config(notify=False)
        self._log(f"[GUI] Starting: slatelink-host {' '.join(self._build_host_args())}")
        replies = self._agent("START source=panel")
        if replies:
            self._log(f"[GUI] Agent: {replies[0]}")
        self._refresh_daemon_badge()
        QTimer.singleShot(900, self._refresh_monitors)

    def _stop_daemon(self) -> None:
        replies = self._agent("STOP source=panel")
        if replies:
            self._log(f"[GUI] Agent: {replies[0]}")
        self._refresh_daemon_badge()
        QTimer.singleShot(400, self._refresh_monitors)

    def _launch_tablet_app(self) -> None:
        try:
            subprocess.run(
                [self.adb_bin, "shell", "am", "start", "-n", "dev.slatelink.rustdesk/com.carriez.flutter_hbb.MainActivity"],
                check=True,
                timeout=5,
            )
            self._log("[GUI] Launched SlateLink S9 on Galaxy Tab S9")
        except Exception as exc:
            self._log(f"[GUI] Failed to launch tablet app: {exc}")

    def _reset_portal_tokens(self) -> None:
        removed = 0
        if CACHE_DIR.exists():
            for p in CACHE_DIR.glob("screencast-token*"):
                p.unlink(missing_ok=True)
                removed += 1
        self._log(f"[GUI] Cleared {removed} cached portal restore token(s)")

    def _collect_config(self) -> dict:
        return {
            "mode": self.mode_combo.currentData(),
            "source_mon": self.source_mon_combo.currentData(),
            "position": self.pos_combo.currentData(),
            "scale": self.scale_spin.value(),
            "aspect_preset": self.aspect_preset_combo.currentIndex(),
            "width": self.width_spin.value(),
            "height": self.height_spin.value(),
            "fps": self.fps_combo.currentData(),
            "aspect_borders": self.aspect_borders_chk.isChecked(),
            "transport": self.transport_combo.currentData(),
            "tablet_ip": self.tablet_ip_edit.text().strip(),
            "encoder": self.encoder_combo.currentData(),
            "bitrate_mbps": self.bitrate_slider.value(),
            "pen_target": self.pen_target_combo.currentData(),
            "pressure_preset": self.pressure_combo.currentData(),
            "gamma": self.gamma_spin.value(),
            "tilt_scale": self.tilt_scale_spin.value(),
            "invert_tilt_x": self.inv_tilt_x.isChecked(),
            "invert_tilt_y": self.inv_tilt_y.isChecked(),
            "pen_mode": self.pen_mode_combo.currentData(),
            "tablet_apps": self.tablet_apps_edit.text().strip(),
            "forward_touch": self.touch_chk.isChecked(),
            "forward_keyboard": self.keyboard_chk.isChecked(),
            "forward_mouse": self.mouse_chk.isChecked(),
            "forward_gamepad": self.gamepad_chk.isChecked(),
            "audio": self.audio_chk.isChecked(),
            "pen_button": self.pen_btn_action.currentData(),
            "pen_button_key": self.pen_btn_key.text().strip(),
            "pen_button_mode": self.pen_btn_mode.currentData(),
            "pen_button_release_key": self.pen_btn_release_key.text().strip(),
        }

    def _save_config(self, notify: bool = False) -> None:
        data = self._collect_config()
        # Keys the panel doesn't edit (e.g. the tablet agent's pairing token) are kept.
        try:
            old = json.loads(CONFIG_PATH.read_text())
            if isinstance(old, dict):
                data = {**old, **data}
        except (OSError, ValueError):
            pass
        save_config(data)
        if notify:
            self._log(f"[GUI] Saved configuration to {CONFIG_PATH}")

    def _load_config(self) -> None:
        if not CONFIG_PATH.exists():
            return
        try:
            data = json.loads(CONFIG_PATH.read_text())
        except Exception:
            return
        if not isinstance(data, dict):
            return  # corrupt / hand-edited: keep the defaults

        def set_combo(combo: QComboBox, val) -> None:
            idx = combo.findData(val)
            if idx >= 0:
                combo.setCurrentIndex(idx)

        saved_mode = data.get("mode", "mirror_direct")
        if saved_mode == "mirror_virtual":  # removed mode; Mirror does the same, scaled
            saved_mode = "mirror_direct"
        self._loading = True
        set_combo(self.mode_combo, saved_mode)
        self._loading = False
        set_combo(self.source_mon_combo, data.get("source_mon"))
        set_combo(self.pos_combo, data.get("position", "right"))
        self.scale_spin.setValue(float(data.get("scale", 1.0)))
        idx = int(data.get("aspect_preset", 0))
        if 0 <= idx < self.aspect_preset_combo.count():
            self.aspect_preset_combo.setCurrentIndex(idx)
        self.width_spin.setValue(int(data.get("width", 2560)))
        self.height_spin.setValue(int(data.get("height", 1600)))
        set_combo(self.fps_combo, data.get("fps", 90))
        self.aspect_borders_chk.setChecked(bool(data.get("aspect_borders", True)))
        set_combo(self.transport_combo, data.get("transport", "usb"))
        self.tablet_ip_edit.setText(str(data.get("tablet_ip", "192.168.1.50")))
        set_combo(self.encoder_combo, data.get("encoder", "auto"))
        self.bitrate_slider.setValue(int(data.get("bitrate_mbps", 32)))
        set_combo(self.pen_target_combo, data.get("pen_target", "auto"))
        set_combo(self.pressure_combo, data.get("pressure_preset", "linear"))
        self.gamma_spin.setValue(float(data.get("gamma", 1.0)))
        self.tilt_scale_spin.setValue(float(data.get("tilt_scale", 1.0)))
        self.inv_tilt_x.setChecked(bool(data.get("invert_tilt_x", False)))
        self.inv_tilt_y.setChecked(bool(data.get("invert_tilt_y", False)))
        set_combo(self.pen_mode_combo, data.get("pen_mode", "auto"))
        self.tablet_apps_edit.setText(str(data.get("tablet_apps", DEFAULT_TABLET_APPS)) or DEFAULT_TABLET_APPS)
        self.touch_chk.setChecked(bool(data.get("forward_touch", True)))
        self.keyboard_chk.setChecked(bool(data.get("forward_keyboard", True)))
        self.mouse_chk.setChecked(bool(data.get("forward_mouse", True)))
        self.gamepad_chk.setChecked(bool(data.get("forward_gamepad", True)))
        self._loading = True
        self.audio_chk.setChecked(bool(data.get("audio", True)))
        self._loading = False
        self._on_pen_mode_changed()
        set_combo(self.pen_btn_action, data.get("pen_button", "stylus"))
        self.pen_btn_key.setText(str(data.get("pen_button_key", "e")))
        set_combo(self.pen_btn_mode, data.get("pen_button_mode", "tap"))
        self.pen_btn_release_key.setText(str(data.get("pen_button_release_key", "p")))
        self._on_pen_btn_changed()

    def closeEvent(self, event) -> None:
        self._save_config(notify=False)
        # Closing the panel stops what the panel started; a session started from the tablet
        # keeps running and is stopped from the tablet.
        self._refresh_daemon_badge()
        if self._is_running() and self.agent_owner == "panel":
            self._stop_daemon()
        super().closeEvent(event)


def main() -> int:
    app = QApplication(sys.argv)
    win = SlateLinkWindow()
    win.show()
    return app.exec()


if __name__ == "__main__":
    raise SystemExit(main())

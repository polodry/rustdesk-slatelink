"""Shared by the Control Panel (slatelink_gui.py) and the tablet agent (slatelink_agent.py):
config location, binary lookup and the config.json -> slatelink-host command line mapping,
so a session started from the tablet behaves exactly like one started from the panel."""

from __future__ import annotations

import json
import re
import os
import shutil
from pathlib import Path

CONFIG_PATH = Path.home() / ".config" / "slatelink" / "config.json"
CACHE_DIR = Path.home() / ".cache" / "slatelink"
# Fixed ports, mirrored in the tablet app (SlateLinkConst.kt) and checked by the host tests.
VIDEO_PORT = 7420
INPUT_PORT = 7421
AUDIO_PORT = 7422
CONTROL_PORT = 7423   # agent control connection (TCP)
BEACON_PORT = 7424    # agent discovery beacons (UDP broadcast)
MIC_PORT = 7428       # tablet microphone -> PC (USB: TCP via adb reverse; Wi-Fi: UDP)
DIRECT_SSID = "DIRECT-SL-SlateLink"  # the tablet's Wi-Fi Direct network
VIRTUAL_OUTPUT = "SLATELINK-1"
DEFAULT_TABLET_APPS = (
    "krita,gimp,inkscape,xournal,rnote,mypaint,blender,obsidian,pinta,drawpile,aseprite,"
    "libresprite,pencil2d,opentoonz,synfig,godot,darktable"
)
_PROJECT_DIR = Path(__file__).resolve().parent.parent


def find_binary(name: str, fallback: Path | None = None) -> str:
    found = shutil.which(name)
    if found:
        return found
    local_bin = Path.home() / ".local" / "bin" / name
    if local_bin.exists():
        return str(local_bin)
    if fallback and fallback.exists():
        return str(fallback)
    return name


def host_binary() -> str:
    return find_binary(
        "slatelink-host", _PROJECT_DIR / "slatelink-host" / "target" / "release" / "slatelink-host"
    )


def adb_binary() -> str:
    return find_binary(
        "adb",
        Path.home() / ".local" / "share" / "slatelink-toolchain" / "android-sdk" / "platform-tools" / "adb",
    )


def load_config() -> dict:
    try:
        data = json.loads(CONFIG_PATH.read_text())
        return data if isinstance(data, dict) else {}
    except (OSError, ValueError):
        return {}


def save_config(data: dict) -> None:
    """Atomic write (the agent reads the file at any moment)."""
    CONFIG_PATH.parent.mkdir(parents=True, exist_ok=True)
    tmp = CONFIG_PATH.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(data, indent=2))
    os.replace(tmp, CONFIG_PATH)


def normalize_mode(mode: str | None) -> str:
    if mode == "mirror_virtual":  # removed mode; Mirror does the same, scaled
        return "mirror_direct"
    return mode if mode in ("mirror_direct", "extend", "pen_only") else "mirror_direct"


def resolved_pen_output(cfg: dict) -> str:
    chosen = cfg.get("pen_target") or "auto"
    if chosen != "auto":
        return str(chosen)
    mode = normalize_mode(cfg.get("mode"))
    if mode == "extend":
        return VIRTUAL_OUTPUT
    if mode == "mirror_direct":
        src = str(cfg.get("source_mon") or "").strip()
        return src if src else "auto"
    return "all"


def build_host_args(cfg: dict, log=lambda _msg: None) -> list[str]:
    """config.json dict -> slatelink-host arguments (same defaults as the panel)."""
    mode = normalize_mode(cfg.get("mode"))
    args = [
        "--mode", str(cfg.get("transport") or "usb"),
        "--tablet-ip", str(cfg.get("tablet_ip") or "").strip() or "192.168.1.50",
        "--video-port", str(VIDEO_PORT),
        "--input-port", str(INPUT_PORT),
        "--width", str(int(cfg.get("width", 2560))),
        "--height", str(int(cfg.get("height", 1600))),
        "--fps", str(int(cfg.get("fps", 90))),
        "--bitrate-kbps", str(int(cfg.get("bitrate_mbps", 32)) * 1000),
        "--encoder", str(cfg.get("encoder") or "auto"),
        "--output", VIRTUAL_OUTPUT,
        "--tablet-output", resolved_pen_output(cfg),
        "--pressure-preset", str(cfg.get("pressure_preset") or "linear"),
        "--pressure-gamma", f"{float(cfg.get('gamma', 1.0)):.2f}",
        "--tilt-scale", f"{float(cfg.get('tilt_scale', 1.0)):.2f}",
    ]
    if cfg.get("invert_tilt_x"):
        args.append("--invert-tilt-x")
    if cfg.get("invert_tilt_y"):
        args.append("--invert-tilt-y")
    if cfg.get("aspect_borders", True):
        args.append("--aspect-borders")

    btn_action = str(cfg.get("pen_button") or "stylus")
    press_key = str(cfg.get("pen_button_key") or "").strip()
    release_key = str(cfg.get("pen_button_release_key") or "").strip()
    if btn_action == "key" and not (press_key or release_key):
        log("[SlateLink] Side button set to 'Keyboard shortcut' but no key given; using stylus button.")
        btn_action = "stylus"
    args += ["--pen-mode", str(cfg.get("pen_mode") or "auto")]
    apps = str(cfg.get("tablet_apps") or DEFAULT_TABLET_APPS).strip()
    if apps:
        args += ["--tablet-apps", apps]
    if not cfg.get("forward_touch", True):
        args.append("--no-touch")
    if not cfg.get("forward_keyboard", True):
        args.append("--no-keyboard")
    if not cfg.get("forward_mouse", True):
        args.append("--no-mouse")
    if not cfg.get("forward_gamepad", True):
        args.append("--no-gamepad")
    if cfg.get("game_lowres"):
        args.append("--game-lowres")  # the tablet's game mode: stream scaled to 1280x800
    if cfg.get("audio", True):
        args += ["--audio", "--audio-port", str(AUDIO_PORT)]
    if cfg.get("mic", True):
        args += ["--mic", "--mic-port", str(MIC_PORT)]
    args += ["--pen-button", btn_action]
    if btn_action == "key":
        key_mode = str(cfg.get("pen_button_mode") or "tap")
        args += ["--pen-button-key", press_key, "--pen-button-mode", key_mode]
        if key_mode == "tap" and release_key:
            args += ["--pen-button-release-key", release_key]

    if mode == "mirror_direct":
        args.append("--no-headless")
    elif mode == "extend":
        args += [
            "--position", str(cfg.get("position") or "right"),
            "--scale", f"{float(cfg.get('scale', 1.0)):.2f}",
        ]
    elif mode == "pen_only":
        args.append("--pen-only")
    return args


def running_host_pids() -> list[int]:
    """slatelink-host processes of this user, whoever started them (panel, agent, script)."""
    pids: list[int] = []
    uid = os.getuid()
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            if (entry / "comm").read_text().strip() != "slatelink-host":
                continue
            if entry.stat().st_uid != uid:
                continue
            # The agent's one-shot display-policy helper is not a session: never stop it.
            if b"--display-policy" in (entry / "cmdline").read_bytes().split(b"\0"):
                continue
            pids.append(int(entry.name))
        except OSError:
            continue
    return sorted(pids)


def is_hyprland() -> bool:
    return bool(os.environ.get("HYPRLAND_INSTANCE_SIGNATURE"))


def desktop_name() -> str:
    """'Hyprland', 'GNOME', 'KDE'... (for labels)."""
    if is_hyprland():
        return "Hyprland"
    return next((d for d in os.environ.get("XDG_CURRENT_DESKTOP", "").split(":") if d), "desktop")


def _card_is_vkms(card_name: str) -> bool:
    dev = Path("/sys/class/drm") / card_name / "device"
    try:
        return dev.resolve().name == "vkms" or (dev / "driver").resolve().name == "vkms"
    except OSError:
        return False


def compositor_gpu() -> str:
    """'intel' | 'nvidia' | 'other': the GPU the desktop renders on (same rule as the host)."""
    first = next((x for x in os.environ.get("AQ_DRM_DEVICES", "").split(":") if x.strip()), "")
    if first:
        try:
            card = Path(first).resolve(strict=True).name
            drv = Path(f"/sys/class/drm/{card}/device/driver").resolve(strict=True).name
            return "nvidia" if drv == "nvidia" else "intel" if drv in ("i915", "xe") else "other"
        except OSError:
            pass
    if os.environ.get("LIBVA_DRIVER_NAME") == "nvidia":
        return "nvidia"
    connected_cards = set()
    for status in Path("/sys/class/drm").glob("card*-*/status"):
        card_name = status.parent.name.split("-")[0]
        if _card_is_vkms(card_name):
            continue
        try:
            if status.read_text().strip() == "connected":
                connected_cards.add(card_name)
        except OSError:
            pass
    for only_connected, only_boot in ((True, False), (False, True), (False, False)):
        drivers = set()
        for card in Path("/sys/class/drm").glob("card*"):
            if "-" in card.name or _card_is_vkms(card.name):
                continue
            if only_connected and card.name not in connected_cards:
                continue
            if only_boot:
                try:
                    if (card / "device" / "boot_vga").read_text().strip() != "1":
                        continue
                except OSError:
                    continue
            try:
                drivers.add((card / "device" / "driver").resolve(strict=True).name)
            except OSError:
                pass
        if drivers:
            if drivers & {"i915", "xe"}:
                return "intel"
            return "nvidia" if "nvidia" in drivers else "other"
    return "intel"


def user_monitor_rule_file(output: str = VIRTUAL_OUTPUT) -> Path | None:
    """Hyprland config file (HyprMod's or hand-written) that has a monitor rule for `output`.
    When one exists, slatelink-host leaves the virtual display's settings to it."""
    base = Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config")) / "hypr"
    name = re.escape(output)
    lua = re.compile(r"hl\.monitor\(\s*\{[^}]*?\boutput\s*=\s*[\"']" + name + r"[\"']", re.S)
    conf = re.compile(r"^\s*monitor\s*=\s*" + name + r"\s*,", re.M)
    for path in sorted(base.rglob("*")):
        if path.suffix not in (".lua", ".conf") or not path.is_file():
            continue
        try:
            text = path.read_text(errors="replace")
        except OSError:
            continue
        code = "\n".join(re.sub(r"--.*$", "", ln) for ln in text.splitlines())
        if lua.search(code) or conf.search(text):
            return path
    return None


def remove_leftover_monitor() -> bool:
    """Remove a SLATELINK-1 output nobody owns any more (host force-killed). True if removed."""
    import subprocess
    if not os.environ.get("HYPRLAND_INSTANCE_SIGNATURE"):
        return False  # only Hyprland has outputs SlateLink creates itself
    try:
        out = subprocess.check_output(["hyprctl", "monitors", "all"], text=True, timeout=2)
        if any(ln.startswith(f"Monitor {VIRTUAL_OUTPUT} ") for ln in out.splitlines()):
            subprocess.run(["hyprctl", "output", "remove", VIRTUAL_OUTPUT], check=False, timeout=2)
            return True
    except (OSError, subprocess.SubprocessError):
        pass
    return False


def agent_request(*lines: str, timeout: float = 15.0) -> list[str]:
    """Send requests to the local SlateLink agent; returns one reply per line.
    Raises OSError when the agent isn't running."""
    import socket
    with socket.create_connection(("127.0.0.1", CONTROL_PORT), timeout=2) as sock:
        sock.settimeout(timeout)
        f = sock.makefile("rw", encoding="utf-8", newline="\n")
        replies = []
        for line in ("HELLO 1", *lines):
            f.write(line + "\n")
            f.flush()
            reply = f.readline()
            if not reply:
                raise ConnectionError("agent closed the connection")
            replies.append(reply.strip())
        return replies[1:]


if __name__ == "__main__":
    import sys
    # Used by slatelink-toggle-virtual: exit 0 if the user has their own SLATELINK-1 rule.
    if sys.argv[1:] == ["has-monitor-rule"]:
        raise SystemExit(0 if user_monitor_rule_file() else 1)
    raise SystemExit("usage: slatelink_common.py has-monitor-rule")

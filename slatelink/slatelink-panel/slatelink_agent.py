#!/usr/bin/env python3
"""
SlateLink agent: the one place that runs SlateLink on the PC.

Every way of starting SlateLink goes through here: the tablet app (USB tunnel / Wi-Fi /
direct link), the Control Panel and `slatelink-usb`. So there is exactly one session, one
slatelink-host process and one owner of the adb tunnels and the direct-link Wi-Fi switch.

  - Listens on TCP :7423 (USB: through `adb reverse`, kept up while the tablet is plugged in;
    Wi-Fi: on the LAN / direct link).
  - Broadcasts "SLATELINK-PC 1 <host>" on UDP :7424 every second on each network, so the tablet
    finds the PC's current address by itself.
  - Starts slatelink-host with ~/.config/slatelink/config.json; a tablet's request overrides
    the transport (and, for Wi-Fi, the tablet address) with how the tablet is actually connected.

Session ownership:
  - started by the tablet: leased. It ends a few seconds after the tablet app goes away
    (closed, killed, unplugged) or after 5 minutes without any message (app frozen in background).
  - started by the panel / slatelink-usb: runs until STOP.
  - STOP from anyone ends it; the tablet then does not restart it until the app is reopened.

Protocol (one text line per request, one reply line each):
  HELLO 1 [token=<t>]                    -> OK [token=<t>] host=<name> [mac=<a,b>] | ERR unauthorized
                                            (mac: this PC's network cards, so the tablet can wake it)
  START transport=usb|wifi [mode=pc|mirror|extend|pen_only]       (tablet)
  START source=panel                                              (panel/script, loopback only)
                                         -> OK running | ERR <reason>
  APPLY                                  -> OK running|stopped  (settings changed in the panel:
                                            re-apply them, keeping who owns the session)
  STOP                                   -> OK stopped
  PING                                   -> OK running [locked] | OK stopped | OK stopped-by-user,
                                            optionally followed by " note=<why, for the user>"
                                            ("locked": the PC's screen is locked; the tablet offers
                                            to type the password into the lock screen)
  STATUS                                 -> OK running|stopped owner=<o> transport=<t> pid=<n>
  DIRECT ssid=<s> psk=<p>                -> OK joining | OK joined   (join the tablet's Wi-Fi Direct)
  UNDIRECT                               -> OK                       (leave it, back to normal Wi-Fi)
  CLIPBOARD 1                            -> OK, then the connection becomes a clipboard stream:
      both directions send frames "CLIP <mime> <length>\n<bytes>" (text and images)
Security: loopback (this PC / USB tunnel) is trusted; anyone else must present the pairing token,
which is only ever handed out over loopback (i.e. once the tablet was connected by USB).
"""

from __future__ import annotations

import base64
import hashlib
import hmac
import json
import ipaddress
import os
import re
import secrets
import shutil
import signal
import socket
import socketserver
import subprocess
import sys
import threading
import time
from pathlib import Path
from urllib.parse import quote, unquote, urlparse

sys.path.insert(0, str(Path(__file__).resolve().parent))
from slatelink_pairing import RustDeskPairs
from slatelink_common import (  # noqa: E402
    AUDIO_PORT,
    MIC_PORT,
    BEACON_PORT,
    CACHE_DIR,
    CONTROL_PORT,
    DIRECT_SSID,
    INPUT_PORT,
    VIDEO_PORT,
    adb_binary,
    build_host_args,
    host_binary,
    is_hyprland,
    load_config,
    remove_leftover_monitor,
    running_host_pids,
)

TOKEN_PATH = Path.home() / ".config" / "slatelink" / "agent-token"
LOG_PATH = CACHE_DIR / "host.log"
HOME_CON_PATH = Path(os.environ.get("XDG_RUNTIME_DIR", "/tmp")) / "slatelink-agent-home-wifi"
OWNER_GRACE_S = 20.0      # tablet connection dropped: keep the session through short Wi-Fi stalls
DIRECT_GRACE_S = 45.0     # ...while the laptop is switching networks (the connection must move)
OWNER_SILENCE_S = 300.0   # no message at all (app frozen in background / screen off)
ADB_POLL_S = 3.0

MODE_ALIASES = {"mirror": "mirror_direct", "mirror_direct": "mirror_direct",
                "extend": "extend", "pen_only": "pen_only"}


def apply_tablet_request(cfg: dict, transport: str, mode: str | None, peer: str,
                         fps: int | None, lowres: bool) -> dict:
    """The PC settings with what the tablet asked for on top."""
    cfg["transport"] = transport
    if transport == "wifi":
        cfg["tablet_ip"] = peer
    if mode in MODE_ALIASES:
        cfg["mode"] = MODE_ALIASES[mode]
    # The tablet asks for its screen's rate (120 Hz). Hyprland keeps the PC panel's rate: its
    # headless output is created at that rate, and this laptop's Intel GPU can't hold 120.
    if fps and not is_hyprland() and "hyprland" not in os.environ.get("XDG_CURRENT_DESKTOP", "").lower():
        cfg["fps"] = fps
    cfg["game_lowres"] = bool(lowres)  # game mode: stream scaled to 1280x800
    return cfg


def log(msg: str) -> None:
    print(f"[agent] {msg}", flush=True)


def load_token() -> str:
    try:
        tok = TOKEN_PATH.read_text().strip()
        if len(tok) >= 16:
            return tok
    except OSError:
        pass
    tok = secrets.token_urlsafe(24)
    try:
        TOKEN_PATH.parent.mkdir(parents=True, exist_ok=True)
        fd = os.open(TOKEN_PATH, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w") as f:
            f.write(tok + "\n")
    except OSError as exc:  # read-only/full home: run anyway (pairing lasts until restart)
        log(f"Could not save the pairing token ({exc}); it changes when the agent restarts")
    return tok


def nmcli(*args: str, timeout: float = 30) -> subprocess.CompletedProcess:
    if shutil.which("nmcli") is None:  # (iwd/networkd systems: no direct link, but no crash)
        return subprocess.CompletedProcess(["nmcli", *args], 127, "", "NetworkManager (nmcli) is not installed")
    # Never raises: a timeout or a failed start is an ordinary failure, so callers' state (e.g.
    # DirectLink.joining) is always cleaned up and Wi-Fi is always restored.
    try:
        return subprocess.run(["nmcli", *args], capture_output=True, text=True, timeout=timeout)
    except subprocess.TimeoutExpired:
        return subprocess.CompletedProcess(["nmcli", *args], 124, "", f"nmcli timed out after {timeout:g} s")
    except (OSError, subprocess.SubprocessError) as exc:
        return subprocess.CompletedProcess(["nmcli", *args], 1, "", str(exc))


def nmcli_active_wifi() -> str | None:
    try:
        out = nmcli("-t", "-f", "NAME,TYPE", "con", "show", "--active", timeout=5).stdout
    except (OSError, subprocess.SubprocessError):
        return None
    for line in out.splitlines():
        name, _, kind = line.rpartition(":")
        if kind == "802-11-wireless":
            return name.replace("\\:", ":")
    return None


def valid_wpa_psk(psk: str) -> bool:
    """WPA-PSK accepts 8-63 printable ASCII chars or a 64-digit hex PMK."""
    if len(psk) == 64:
        return all(c in "0123456789abcdefABCDEF" for c in psk)
    return 8 <= len(psk) <= 63 and all(32 <= ord(c) <= 126 for c in psk)


# ------------------------------------------------------------------------------------ direct link

def direct_credentials(line: str) -> tuple[str, str]:
    # The tablet sends psk last. Spaces and "=" may be part of its value.
    match = re.fullmatch(r"DIRECT ssid=(\S+) psk=(.*)", line, re.IGNORECASE)
    return match.groups() if match else ("", "")


class DirectLink:
    """Laptop side of the tablet-hosted Wi-Fi Direct network. Joins/leaves are serialized and
    each one cancels the previous (generation counter), so they can't undo each other."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.gen = 0
        self.joining = False
        self.switch_at = 0.0
        try:
            self.home: str | None = HOME_CON_PATH.read_text().strip() or None
        except OSError:
            self.home = None

    def _set_home(self, name: str | None) -> None:
        self.home = name
        try:
            if name:
                HOME_CON_PATH.write_text(name)
            else:
                HOME_CON_PATH.unlink(missing_ok=True)
        except OSError:
            pass

    def switching(self) -> bool:
        return time.monotonic() - self.switch_at < DIRECT_GRACE_S

    def active(self) -> bool:
        return nmcli_active_wifi() == DIRECT_SSID

    def join(self, ssid: str, psk: str) -> str:
        if ssid != DIRECT_SSID or not valid_wpa_psk(psk):
            return "ERR bad direct-link credentials"
        with self.lock:
            if self.joining:
                return "OK joining"
            current = nmcli_active_wifi()
            if current == DIRECT_SSID:
                return "OK joined"
            if current:
                self._set_home(current)
            self.gen += 1
            gen = self.gen
            self.joining = True
            self.switch_at = time.monotonic()
        # Saved with a low autoconnect priority: away from every known network the laptop also
        # joins the tablet's direct link by itself.
        exists = nmcli("-t", "-f", "NAME", "con", "show", timeout=5).stdout.splitlines()
        verb = ["con", "modify", DIRECT_SSID] if DIRECT_SSID in exists else \
            ["con", "add", "type", "wifi", "con-name", DIRECT_SSID, "ssid", DIRECT_SSID]
        r = nmcli(*verb, "connection.autoconnect", "yes", "connection.autoconnect-priority", "-10",
                  "wifi-sec.key-mgmt", "wpa-psk", "wifi-sec.psk", psk, "ipv6.method", "disabled", timeout=10)
        if r.returncode != 0:
            with self.lock:
                self.joining = False
            return f"ERR nmcli: {r.stderr.strip()[:80]}"
        log(f"Joining the tablet's direct link (back to {self.home or 'best Wi-Fi'} afterwards)")

        def up() -> None:
            try:
                for _ in range(3):
                    if self.gen != gen:
                        return  # cancelled by a leave
                    if nmcli("--wait", "25", "con", "up", "id", DIRECT_SSID).returncode == 0:
                        if self.gen != gen:  # left while we were joining
                            nmcli("con", "down", "id", DIRECT_SSID)
                            return
                        log("Direct link joined")
                        return
                    time.sleep(2)
                log("Could not join the direct link; returning to normal Wi-Fi")
            finally:
                with self.lock:
                    self.joining = False
            if self.gen == gen:
                self.leave(blocking=False)

        threading.Thread(target=up, daemon=True).start()
        return "OK joining"

    def leave(self, blocking: bool = False) -> None:
        with self.lock:
            self.gen += 1
            home = self.home
            if not self.joining and not self.active() and home is None:
                return
            self._set_home(None)
            self.switch_at = time.monotonic()
        log(f"Leaving the direct link (back to {home or 'best available Wi-Fi'})")

        def back() -> None:
            nmcli("con", "down", "id", DIRECT_SSID, timeout=10)
            if home:  # restored even if taking the direct link down failed
                nmcli("--wait", "20", "con", "up", "id", home, timeout=25)

        if blocking:
            back()
        else:
            threading.Thread(target=back, daemon=True).start()


# ------------------------------------------------------------------------------------ clipboard

CLIP_MAX = 25 * 1024 * 1024
CLIP_IMAGE_TYPES = ("image/png", "image/jpeg", "image/webp", "image/gif", "image/bmp")
CLIP_TEXT_TYPES = ("text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "STRING", "TEXT")
# Password managers (KeePassXC, KWallet...) tag secrets with this; never send those to the tablet.
CLIP_SECRET_HINT = "x-kde-passwordManagerHint"
# Copied files: GNOME Files uses its own type, everything else text/uri-list.
CLIP_FILE_TYPES = ("x-special/gnome-copied-files", "text/uri-list")
FILES_TO_TABLET_MAX = 512 * 1024 * 1024    # copied files bigger than this stay on the PC
DROP_MAX = 4 * 1024 * 1024 * 1024          # one file dropped on the tablet app
CLIP_SOCK = Path(os.environ.get("XDG_RUNTIME_DIR", "/tmp")) / "slatelink-clip.sock"
KVM_CONFIG = Path(os.environ.get("XDG_CONFIG_HOME", str(Path.home() / ".config"))) / "slatelink" / "kvm.json"
RECEIVED_DIR = Path.home() / "Downloads" / "SlateLink"


def _peers_paired() -> bool:
    """Another PC is paired for device sharing (then the clipboard is shared with it too)."""
    try:
        return bool(json.loads(KVM_CONFIG.read_text()).get("peers"))
    except (OSError, ValueError, AttributeError):
        return False


def _files_hash(paths: list[str]) -> str:
    return hashlib.sha256(("files\0" + "\n".join(sorted(paths))).encode()).hexdigest()


def _walk_files(paths: list[str]) -> list[tuple[Path, str, int]]:
    """Every regular file under `paths` with its relative name on the other side."""
    out: list[tuple[Path, str, int]] = []
    for top in paths:
        p = Path(top)
        if p.is_file():
            out.append((p, p.name, p.stat().st_size))
        elif p.is_dir():
            for f in sorted(p.rglob("*")):
                if f.is_file() and not f.is_symlink():
                    out.append((f, str(Path(p.name) / f.relative_to(p)), f.stat().st_size))
    return out


def _safe_rel(rel: str) -> Path | None:
    if "\0" in rel or any(ord(c) < 32 for c in rel):
        return None  # no NUL (open() would fail mid-stream) or control characters in names
    parts = [x for x in rel.replace("\\", "/").split("/") if x not in ("", ".")]
    if not parts or ".." in parts:
        return None
    return Path(*parts)


def _unique(dirpath: Path, name: str) -> str:
    if not (dirpath / name).exists():
        return name
    stem, dot, ext = name.rpartition(".")
    if not stem:
        stem, dot, ext = name, "", ""
    i = 2
    while (dirpath / f"{stem} ({i}){dot}{ext}").exists():
        i += 1
    return f"{stem} ({i}){dot}{ext}"


def _notify(title: str, body: str) -> None:
    try:
        subprocess.Popen(["notify-send", "-a", "SlateLink", title, body],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    except OSError:
        pass


class ReceivedBatch:
    """Files arriving from the tablet, saved under ~/Downloads/SlateLink."""

    def __init__(self) -> None:
        self.batch = ""
        self.tops: dict[str, str] = {}   # top-level name -> unique local name

    def target(self, batch: str, rel: str) -> Path | None:
        if batch != self.batch:
            self.batch, self.tops = batch, {}
        safe = _safe_rel(rel)
        if safe is None:
            return None
        RECEIVED_DIR.mkdir(parents=True, exist_ok=True)
        top = safe.parts[0]
        if top not in self.tops:
            self.tops[top] = _unique(RECEIVED_DIR, top)
        dest = RECEIVED_DIR / self.tops[top] / Path(*safe.parts[1:]) if len(safe.parts) > 1 \
            else RECEIVED_DIR / self.tops[top]
        dest.parent.mkdir(parents=True, exist_ok=True)
        return dest

    def paths(self) -> list[str]:
        return [str(RECEIVED_DIR / n) for n in self.tops.values()]


class ClipNet(threading.Thread):
    """The link to the other paired PCs (through slatelink-kvm, which encrypts and transfers)."""

    def __init__(self, clipboard: "Clipboard") -> None:
        super().__init__(daemon=True)
        self.clipboard = clipboard
        self.sock: socket.socket | None = None
        self.lock = threading.Lock()

    def send(self, msg: dict) -> None:
        line = (json.dumps(msg) + "\n").encode()
        with self.lock:
            if self.sock is None:
                return
            try:
                self.sock.sendall(line)
            except OSError:
                self.sock = None

    def send_clip(self, mime: str, data: bytes) -> None:
        self.send({"send": "clip", "mime": mime, "data": base64.b64encode(data).decode()})

    def send_files(self, paths: list[str]) -> None:
        self.send({"send": "files", "paths": paths})

    def run(self) -> None:
        while True:
            try:
                s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                s.connect(str(CLIP_SOCK))
            except OSError:
                time.sleep(5)  # slatelink-kvm not running (no device sharing): fine
                continue
            with self.lock:
                self.sock = s
            try:
                buf = b""
                while True:
                    chunk = s.recv(1 << 20)
                    if not chunk:
                        break
                    buf += chunk
                    while b"\n" in buf:
                        line, buf = buf.split(b"\n", 1)
                        try:
                            ev = json.loads(line)
                        except ValueError:
                            continue
                        if isinstance(ev, dict):
                            try:
                                self.clipboard.from_peer(ev)
                            except Exception as exc:  # one bad event must not end the relay
                                log(f"Clipboard: could not apply a clip from the other PC: {exc!r}")
            except OSError:
                pass
            with self.lock:
                self.sock = None
            s.close()
            time.sleep(2)


def _use_x11_clipboard() -> bool:
    """GNOME (Mutter) has no Wayland data-control protocol, so wl-paste can't watch or read the
    clipboard in the background there. Mutter mirrors the clipboard to XWayland, though, and X11
    clipboard tools work without focus: use xclip on GNOME."""
    desktop = os.environ.get("XDG_CURRENT_DESKTOP", "").lower().split(":")
    return "gnome" in desktop and bool(os.environ.get("DISPLAY")) and shutil.which("xclip") is not None


class Clipboard:
    """PC clipboard <-> tablet. Text and images. Backend: wl-clipboard (Wayland data-control:
    Hyprland, KDE, Sway...) or xclip through XWayland (GNOME). Each side remembers the last
    content it got from the other, so nothing echoes back."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.clients: list[socketserver.StreamRequestHandler] = []
        self.last_hash = ""
        self.x11 = _use_x11_clipboard()
        self.net = ClipNet(self)
        self.peers = _peers_paired()
        self.peers_checked = time.monotonic()

    # -- backend
    def _types(self) -> list[str]:
        cmd = (["xclip", "-selection", "clipboard", "-o", "-t", "TARGETS"] if self.x11
               else ["wl-paste", "--list-types"])
        try:
            return subprocess.run(cmd, capture_output=True, text=True, timeout=3).stdout.split()
        except (OSError, subprocess.SubprocessError):
            return []

    def _read(self, mime: str) -> bytes:
        cmd = (["xclip", "-selection", "clipboard", "-o", "-t", mime] if self.x11
               else ["wl-paste", "--no-newline", "--type", mime])
        try:
            return subprocess.run(cmd, capture_output=True, timeout=5).stdout
        except (OSError, subprocess.SubprocessError):
            return b""

    def _write(self, mime: str, data: bytes) -> None:
        if self.x11:
            # xclip keeps serving the selection from a background child; Mutter hands it to
            # Wayland apps.
            subprocess.run(["xclip", "-selection", "clipboard", "-t", mime, "-i"], input=data,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5)
        else:
            subprocess.run(["wl-copy", "--type", mime], input=data, timeout=5)

    @staticmethod
    def _hash(mime: str, data: bytes) -> str:
        return hashlib.sha256(mime.split("/")[0].encode() + b"\0" + data).hexdigest()

    def active(self) -> bool:
        """Someone to share with: a connected tablet or a paired PC."""
        if time.monotonic() - self.peers_checked > 10:
            self.peers, self.peers_checked = _peers_paired(), time.monotonic()
        return bool(self.clients) or self.peers

    def read_files(self, types: list[str]) -> list[str] | None:
        """Local paths of copied files (file managers' copy), or None."""
        mime = next((t for t in CLIP_FILE_TYPES if t in types), None)
        if mime is None:
            return None
        paths = []
        for ln in self._read(mime).decode("utf-8", "replace").splitlines():
            ln = ln.strip()
            if not ln.startswith("file://"):
                continue  # ("copy"/"cut" first line of GNOME's type, comments)
            u = urlparse(ln)
            if u.netloc not in ("", "localhost"):
                continue
            p = unquote(u.path)
            if os.path.exists(p):
                paths.append(p)
        return paths or None

    def read_pc(self) -> tuple[str, bytes] | None:
        types = self._types()
        if not types or any(t.startswith(CLIP_SECRET_HINT) for t in types):
            return None
        mime = next((t for t in CLIP_IMAGE_TYPES if t in types), None) or \
            next((t for t in CLIP_TEXT_TYPES if t in types), None)
        if mime is None:
            return None
        data = self._read(mime)
        if not data or len(data) > CLIP_MAX:
            return None
        return ("text/plain" if mime in CLIP_TEXT_TYPES else mime), data

    def on_pc_change(self) -> None:
        if not self.active():
            return  # nobody to share with: don't read every copy for nothing
        types = self._types()
        if types and not any(t.startswith(CLIP_SECRET_HINT) for t in types):
            files = self.read_files(types)
            if files:
                h = _files_hash(files)
                with self.lock:
                    if h == self.last_hash:
                        return  # what we were just given
                    self.last_hash = h
                    clients = list(self.clients)
                log(f"Clipboard: {len(files)} copied item(s) -> tablet/other PC")
                self.net.send_files(files)
                for c in clients:
                    threading.Thread(target=self.send_files_to, args=(c, files), daemon=True).start()
                return
        item = self.read_pc()
        if item is None:
            return
        h = self._hash(*item)
        with self.lock:
            if h == self.last_hash:
                return  # what the tablet / other PC just gave us
            self.last_hash = h
            clients = list(self.clients)
        if clients:
            log(f"Clipboard -> tablet ({item[0]}, {len(item[1])} bytes)")
        for c in clients:
            self.send_to(c, *item)
        self.net.send_clip(*item)

    def set_pc_files(self, paths: list[str]) -> None:
        """Put files on the PC clipboard (as a file manager's copy: paste drops them there)."""
        with self.lock:
            self.last_hash = _files_hash(paths)
        try:
            uris = [Path(p).as_uri() for p in paths]  # (ValueError on a relative path)
            if self.x11:
                self._write("x-special/gnome-copied-files", ("copy\n" + "\n".join(uris)).encode())
            else:
                self._write("text/uri-list", ("\r\n".join(uris) + "\r\n").encode())
        except (OSError, subprocess.SubprocessError, ValueError) as exc:
            log(f"Could not put the files on the PC clipboard: {exc}")

    def from_peer(self, ev: dict) -> None:
        """Something copied on another paired PC (via slatelink-kvm)."""
        who = str(ev.get("from", "the other PC"))
        if ev.get("event") == "clip":
            mime = str(ev.get("mime", ""))
            raw = str(ev.get("data", ""))
            try:  # (slatelink-kvm sends base64 without '=' padding)
                data = base64.b64decode(raw + "=" * (-len(raw) % 4), validate=True)
            except ValueError:
                log("Clipboard: undecodable data from the other PC")
                return
            if not (mime.startswith("text/") or mime in CLIP_IMAGE_TYPES) or len(data) > CLIP_MAX:
                return
            self.set_pc(mime, data, source=who)
            with self.lock:
                clients = list(self.clients)
            for c in clients:
                self.send_to(c, mime, data)
        elif ev.get("event") == "files":
            paths = [str(p) for p in ev.get("paths", []) if isinstance(p, str) and os.path.exists(p)]
            if not paths:
                return
            log(f"Clipboard <- {who}: {len(paths)} copied item(s) saved in {RECEIVED_DIR}")
            self.set_pc_files(paths)
            with self.lock:
                clients = list(self.clients)
            for c in clients:
                threading.Thread(target=self.send_files_to, args=(c, paths), daemon=True).start()

    def send_files_to(self, client, paths: list[str]) -> None:
        """Copied files -> the tablet (it saves them in Download/SlateLink and copies them)."""
        files = _walk_files(paths)
        total = sum(f[2] for f in files)
        if not files or total > FILES_TO_TABLET_MAX:
            if files:
                log(f"Copied files too large for the tablet ({total >> 20} MB); not sent")
            return
        batch = secrets.token_hex(6)
        try:
            with client.write_lock:
                for i, (path, rel, size) in enumerate(files):
                    # Opened before its header goes out: a file that vanished can't leave the
                    # tablet waiting for bytes that never come.
                    with open(path, "rb") as f:
                        client.wfile.write(f"FILE {batch} {i} {len(files)} {quote(rel)} {size}\n".encode())
                        left = size
                        while left > 0:
                            chunk = f.read(min(left, 1 << 20))
                            if not chunk:
                                raise OSError("file shrank while sending")
                            client.wfile.write(chunk)
                            left -= len(chunk)
                client.wfile.flush()
            log(f"Clipboard -> tablet ({len(files)} file(s), {total} bytes)")
        except OSError as exc:
            # Mid-batch: the stream is out of step now. Close it; the tablet reconnects clean.
            log(f"Sending copied files to the tablet failed: {exc}")
            self.remove(client)
            try:
                client.request.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def set_pc(self, mime: str, data: bytes, source: str = "tablet") -> None:
        with self.lock:
            self.last_hash = self._hash(mime, data)
        pc_type = ("UTF8_STRING" if self.x11 else "text/plain;charset=utf-8") \
            if mime.startswith("text/") else mime
        try:
            self._write(pc_type, data)
            log(f"Clipboard <- {source} ({mime}, {len(data)} bytes)")
        except (OSError, subprocess.SubprocessError) as exc:
            log(f"Could not set the PC clipboard: {exc}")
        if source == "tablet":
            self.net.send_clip(mime, data)  # one clipboard across the tablet and every PC

    def send_to(self, client, mime: str, data: bytes) -> None:
        try:
            with client.write_lock:
                client.wfile.write(f"CLIP {mime} {len(data)}\n".encode() + data)
                client.wfile.flush()
        except OSError:
            self.remove(client)

    def add(self, client) -> None:
        with self.lock:
            self.clients.append(client)

    def remove(self, client) -> None:
        with self.lock:
            if client in self.clients:
                self.clients.remove(client)

    def _poll_x11(self, stop: threading.Event) -> None:
        """X11 has no change events through xclip: poll (only while a tablet is connected).
        The owner's TIMESTAMP changes on every copy; content hash as fallback for text."""
        log("Clipboard: using xclip (XWayland) on GNOME")
        last = None
        while not stop.wait(0.5):
            if not self.active():
                last = None
                continue
            stamp = self._read("TIMESTAMP").strip()
            if not stamp:
                types = self._types()
                text = next((t for t in CLIP_TEXT_TYPES if t in types), None)
                stamp = b" ".join(t.encode() for t in types) + (self._read(text) if text else b"")
            key = hashlib.sha256(stamp).hexdigest()
            if last is not None and key != last:
                self.on_pc_change()
            last = key

    def watch(self, stop: threading.Event) -> None:
        """`wl-paste --watch` prints a line on every clipboard change (restarted if it dies)."""
        self.net.start()
        if self.x11:
            self._poll_x11(stop)
            return
        while not stop.is_set():
            try:
                proc = subprocess.Popen(["wl-paste", "--watch", "echo", "changed"],
                                        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
            except OSError as exc:
                log(f"Clipboard sync unavailable (wl-paste): {exc}")
                return
            first = True
            for _line in proc.stdout:  # type: ignore[union-attr]
                if stop.is_set():
                    break
                if first:  # the watch reports the current content once at start: not a change
                    first = False
                    continue
                self.on_pc_change()
            proc.kill()
            try:  # reap it and free its pipe (a restarted watch must not leak either)
                proc.wait(2)
            except subprocess.TimeoutExpired:
                pass
            if proc.stdout:
                proc.stdout.close()
            stop.wait(2)


# ------------------------------------------------------------------------------------ seat guard

def _loginctl(*args: str) -> str:
    try:
        return subprocess.run(["loginctl", *args], capture_output=True, text=True, timeout=2).stdout.strip()
    except (OSError, subprocess.SubprocessError):
        return ""


def _is_vkms(card: str) -> bool:
    """The kernel's virtual display driver (fedora-setup/slatelink-vkms.sh): nobody sees it."""
    dev = Path("/sys/class/drm") / card / "device"
    try:  # the device is /sys/devices/faux/vkms (its driver may be called "faux_driver")
        return dev.resolve().name == "vkms" or (dev / "driver").resolve().name == "vkms"
    except OSError:
        return False


def _monitor_connected(include_virtual: bool = False) -> bool:
    """A screen plugged into the PC. Real ones only by default (someone could see a login
    screen); include_virtual also counts vkms (GNOME has a monitor, e.g. for its lock screen)."""
    for status in Path("/sys/class/drm").glob("card*-*/status"):
        try:
            if status.read_text().strip() != "connected":
                continue
        except OSError:
            continue
        if include_virtual or not _is_vkms(status.parent.name.split("-")[0]):
            return True
    return False


HOST_STATE = Path(os.environ.get("XDG_RUNTIME_DIR", "/tmp")) / "slatelink-host-state"


def host_note() -> str:
    """What the running host says it is waiting for ("" while streaming)."""
    try:
        state, _, message = HOST_STATE.read_text().strip().partition("\t")
    except OSError:
        return ""
    return "" if state == "streaming" else message


def session_note() -> str:
    """Problems with the user's desktop session itself (no session / login screen active)."""
    if "gnome" not in os.environ.get("XDG_CURRENT_DESKTOP", "").lower():
        return ""
    sid = _loginctl("show-user", os.environ.get("USER", ""), "-p", "Display", "--value")
    if not sid:
        return "The PC has no desktop session right now (it logs back in automatically)"
    props = _loginctl("show-session", sid, "-p", "Active", "-p", "Remote")
    if "Remote=no" in props and "Active=no" in props:
        return "The PC's login screen took over; switching back to your session"
    return ""


_lock_cache = (0.0, False)


def pc_locked() -> bool:
    """The user's screen is locked (GNOME's lock screen up). Cached for 1 s: PING asks often."""
    global _lock_cache
    now = time.monotonic()
    if now - _lock_cache[0] < 1.0:
        return _lock_cache[1]
    # logind's LockedHint (set by the desktop when it locks) is the reliable signal; GNOME's
    # ScreenSaver.GetActive turns false again once the lock screen blanks to its curtain.
    sid = _loginctl("show-user", os.environ.get("USER", ""), "-p", "Display", "--value")
    locked = bool(sid) and _loginctl("show-session", sid, "-p", "LockedHint", "--value") == "yes"
    if not locked and "gnome" in os.environ.get("XDG_CURRENT_DESKTOP", "").lower():
        try:
            out = subprocess.run(
                ["gdbus", "call", "--session", "--dest", "org.gnome.ScreenSaver", "--object-path",
                 "/org/gnome/ScreenSaver", "--method", "org.gnome.ScreenSaver.GetActive"],
                capture_output=True, text=True, timeout=1).stdout
            locked = "true" in out
        except (OSError, subprocess.SubprocessError):
            pass
    _lock_cache = (now, locked)
    return locked


_desktop_state_lock = threading.Lock()
_desktop_state = {"locked": False, "note": "", "started": False}


def _desktop_state_loop() -> None:
    """Refresh lock/session state off the control handler threads. loginctl/gdbus can take
    seconds (or hang) when logind/DBus is busy; a PING must never wait for them or the
    tablet's control socket times out and the agent thinks the app closed."""
    while True:
        try:
            locked = pc_locked()
            note = session_note()
        except Exception:
            locked, note = False, ""
        with _desktop_state_lock:
            _desktop_state["locked"] = locked
            _desktop_state["note"] = note
        time.sleep(1.0)


def readiness(token: str, challenge: str, proof: str) -> str:
    """Read-only probe. No session lease or input rights are granted."""
    def sign(value):
        return hmac.digest(token.encode(), value.encode(), "sha256").hex()
    if not re.fullmatch("[0-9a-f]{32}", challenge) or not proof.isascii() or not secrets.compare_digest(
            sign("probe:" + challenge), proof):
        return "ERR unauthorized"
    sid = _loginctl("show-user", os.environ.get("USER", ""), "-p", "Display", "--value")
    ready = (sid and _loginctl("show-session", sid, "-p", "Active", "--value") == "yes"
             and _loginctl("show-session", sid, "-p", "LockedHint", "--value") == "no"
             and not pc_locked())
    state = "ready" if ready else "locked"
    name = socket.gethostname()
    return f"{state} {name} " + sign(f"{state}:{challenge}:{name}")


def desktop_state() -> tuple[bool, str]:
    """Cached (locked, session_note) for PING: instant, refreshed in the background."""
    with _desktop_state_lock:
        if not _desktop_state["started"]:
            _desktop_state["started"] = True
            threading.Thread(target=_desktop_state_loop, name="slatelink-desktop-state",
                             daemon=True).start()
        return _desktop_state["locked"], _desktop_state["note"]


def last_error_line() -> str:
    """The host's own error message from its log (its last "Error:" line, or the last warning)."""
    try:  # only the end of the log (it can be large; this runs under the agent lock)
        with LOG_PATH.open("rb") as f:
            f.seek(0, os.SEEK_END)
            f.seek(max(0, f.tell() - 64 * 1024))
            lines = f.read().decode("utf-8", "replace").splitlines()[-200:]
    except OSError:
        return ""
    for ln in reversed(lines):
        if ln.startswith("Error:"):
            return "SlateLink stopped: " + ln[6:].strip()[:140]
    for ln in reversed(lines):
        if " WARN " in ln or " ERROR " in ln:
            return "SlateLink stopped: " + ln.split(": ", 1)[-1][:140]
    return ""


def _connector_set() -> tuple:
    """Connected screens (real and virtual), for noticing hot-plug."""
    out = []
    for status in Path("/sys/class/drm").glob("card*-*/status"):
        try:
            if status.read_text().strip() == "connected":
                out.append(status.parent.name.split("-", 1)[1])
        except (OSError, IndexError):
            pass
    return tuple(sorted(out))


def display_guard(stop: threading.Event) -> None:
    """GNOME: whenever no tablet session runs, keep a monitor a person can see as the primary one
    (all real monitors on, the virtual display off; the virtual display alone if nothing is
    plugged in). Applied at login, after every session (crashed ones too) and on hot-plug; a
    running session manages the screens itself. The work is done by
    `slatelink-host --display-policy idle`."""
    if "gnome" not in os.environ.get("XDG_CURRENT_DESKTOP", "").lower():
        return
    last_key = None
    while not stop.wait(3):
        try:
            last_key = _display_guard_step(last_key)
        except Exception as exc:  # the guard must outlive any one bad pass
            log(f"Display guard: {exc!r}")


def _display_guard_step(last_key):
    """One pass of display_guard; returns the connector set it applied the policy for."""
    if AGENT.running():
        return None  # re-apply once the session ends
    key = _connector_set()
    if key == last_key:
        return last_key
    time.sleep(1.5)  # let GNOME finish adding/removing a monitor first
    # Hold the lock so a session can't start while this rearranges the displays under it.
    with AGENT.lock:
        if AGENT.running():
            return last_key
        try:
            r = subprocess.run([AGENT.host_bin, "--display-policy", "idle"], capture_output=True, text=True,
                               timeout=10, env=dict(os.environ, NO_COLOR="1"))
        except (OSError, subprocess.SubprocessError) as exc:
            log(f"Display policy failed: {exc}")
            return last_key
    for ln in (r.stdout + r.stderr).splitlines():
        if " INFO " in ln or " WARN " in ln or ln.startswith("Error"):
            log("Displays: " + ln.split(": ", 1)[-1][:200])
    if r.returncode != 0:
        return last_key  # e.g. GNOME not fully up yet at login: try again in 3 s
    return _connector_set()


def seat_guard(stop: threading.Event) -> None:
    """PC without a monitor, the tablet as its screen (GNOME autologin): if the login screen takes
    over the seat (GDM does this at times), nobody can see or use it and the tablet freezes on
    the last frame. Switch straight back to the user's session, and restart the stream once the
    session is active again (GNOME doesn't resume a screen capture paused by the switch)."""
    if "gnome" not in os.environ.get("XDG_CURRENT_DESKTOP", "").lower():
        return
    user = os.environ.get("USER", "")
    state = {"was_inactive": False}
    while not stop.wait(2):
        try:
            _seat_guard_step(user, state)
        except Exception as exc:  # the guard must outlive any one bad pass
            log(f"Seat guard: {exc!r}")


def _seat_guard_step(user: str, state: dict) -> None:
    sid = _loginctl("show-user", user, "-p", "Display", "--value")
    if not sid:
        return
    props = dict(ln.split("=", 1) for ln in
                 _loginctl("show-session", sid, "-p", "Active", "-p", "Seat", "-p", "Remote").splitlines()
                 if "=" in ln)
    if props.get("Remote") == "yes" or props.get("Seat") != "seat0":
        return
    if props.get("Active") == "yes":
        if state["was_inactive"]:
            state["was_inactive"] = False
            AGENT.restart_stream("your desktop session is active again")
        return
    state["was_inactive"] = True
    if _monitor_connected():
        return  # a real screen: the login screen may be wanted
    active = _loginctl("show-seat", "seat0", "-p", "ActiveSession", "--value")
    if active and _loginctl("show-session", active, "-p", "Class", "--value") == "greeter":
        log("The login screen took over the PC (no monitor to show it); switching back to your session")
        _loginctl("activate", sid)


# ------------------------------------------------------------------------------------ session

class Agent:
    def __init__(self) -> None:
        self.lock = threading.RLock()
        self.connections = {}
        self.token = load_token()
        self.pairs = None
        try:
            self.pairs = RustDeskPairs(TOKEN_PATH.parent, socket.gethostname())
        except (OSError, ValueError, AttributeError):
            log("RustDesk enrollment unavailable. Check the private pairing directory.")
        self.host_bin = host_binary()
        self.adb_bin = adb_binary()
        self.direct = DirectLink()
        self.clipboard = Clipboard()
        self.proc: subprocess.Popen | None = None
        self.proc_args: list[str] = []
        self.last_failure = ""                # last error of a host that exited by itself
        self.owner_kind = ""                  # "tablet" | "panel"
        self.transport = ""
        self.owner: object | None = None      # tablet connection holding the lease
        self.owner_seen = 0.0
        self.orphaned_at: float | None = None
        self.stopped_by_user = False
        self.tablet_request: tuple | None = None  # transport, mode, peer, fps, lowres
        # The tablet connection that last asked for a session (whoever owns the session now):
        # while it's connected, its address/transport/mode/rate win over the panel's saved ones.
        self.tablet_conn: object | None = None
        self.tablet_seen = 0.0
        self.adb_serials: set[str] = set()

    # -------------------------------------------------------------- state

    def running(self) -> bool:
        proc = self.proc  # read once: other threads set it to None
        return proc is not None and proc.poll() is None

    def ping_reply(self) -> str:
        """State for the tablet, with the reason when it can't show the PC."""
        word = self.status_word()
        locked, note = desktop_state()
        if word == "running" and locked:
            # Without any plugged-in screen GNOME has no monitor while locked (it ends the tablet's
            # virtual one), so its lock screen can't take keystrokes: the tablet must say so.
            return "OK running locked" if _monitor_connected(include_virtual=True) else "OK running locked noscreen"
        if not note:
            note = host_note() if word == "running" else (self.last_failure if word == "stopped" else "")
        return f"OK {word} note={note}" if note else f"OK {word}"

    def status_word(self) -> str:
        if self.running():
            return "running"
        return "stopped-by-user" if self.stopped_by_user else "stopped"

    # -------------------------------------------------------------- start / stop

    def live_tablet_request(self) -> tuple | None:
        """The connected tablet's request (None if no tablet is connected right now)."""
        if (self.tablet_request and self.tablet_conn is not None
                and time.monotonic() - self.tablet_seen < OWNER_SILENCE_S):
            return self.tablet_request
        return None

    def _config_for_session(self) -> tuple[dict, str]:
        """Settings for (re)starting the session: the panel's saved ones, with a connected
        tablet's own address/transport/mode/rate on top (the panel's saved tablet address may be
        stale or a default; the tablet's request is where it actually is)."""
        cfg = load_config()
        req = self.live_tablet_request()
        if req:
            cfg = apply_tablet_request(cfg, *req)
            return cfg, req[0]
        return cfg, str(cfg.get("transport") or "usb")

    def start_for_tablet(self, owner: object, transport: str, mode: str | None, peer_ip: str,
                         fps: int | None = None, lowres: bool = False) -> str:
        cfg = apply_tablet_request(load_config(), transport, mode, peer_ip, fps, lowres)
        with self.lock:
            if getattr(owner, "device_id", None) and owner.request not in self.connections:
                return "ERR unauthorized"
            self.tablet_request = (transport, mode, peer_ip, fps, lowres)
            self.tablet_conn = owner
            self.tablet_seen = time.monotonic()
            kind = self.owner_kind if self.running() else "tablet"
            reply = self._ensure(build_host_args(cfg, log=log), transport, kind)
            if reply.startswith("OK") and kind == "tablet":
                self.owner = owner
                self.owner_seen = time.monotonic()
                self.orphaned_at = None
            return reply

    def apply_settings(self) -> str:
        """The panel changed settings: re-apply them to the running session (restarts only if the
        resulting command line differs). A tablet session keeps its transport/address/mode."""
        with self.lock:
            if not self.running():
                return "OK stopped"
            if self.owner_kind == "tablet":
                req = self.live_tablet_request()
                if req is None:
                    # The tablet is gone (the session ends in a moment): don't restart it with
                    # that tablet's old address/transport; the next session uses the new settings.
                    return "OK running"
                cfg = apply_tablet_request(load_config(), *req)
                return self._ensure(build_host_args(cfg, log=log), req[0], "tablet")
            cfg, transport = self._config_for_session()
            return self._ensure(build_host_args(cfg, log=log), transport, "panel")

    def start_for_panel(self) -> str:
        with self.lock:
            cfg, transport = self._config_for_session()
            reply = self._ensure(build_host_args(cfg, log=log), transport, "panel")
            if reply.startswith("OK"):
                self.owner_kind = "panel"   # adopt a running tablet session: no lease any more
                self.owner = None
                self.orphaned_at = None
            return reply

    def _ensure(self, args: list[str], transport: str, kind: str) -> str:
        """Make the one session run with `args` (restart only if they differ)."""
        self.stopped_by_user = False
        if self.running() and args == self.proc_args:
            if transport == "usb":
                self.setup_stream_tunnels()  # a replug / adb restart dropped them meanwhile
            return "OK running"
        if self.running():
            log("Settings changed; restarting SlateLink")
            # Same tablet session, new settings: its lease (who to stop for) carries over.
            self._stop_process(keep_lease=kind == "tablet" and self.owner_kind == "tablet")
        for pid in running_host_pids():   # a host not started by us (old panel, manual run)
            terminate_pid(pid)
        if transport == "usb":
            self.setup_stream_tunnels()
        CACHE_DIR.mkdir(parents=True, exist_ok=True)
        if LOG_PATH.exists():
            LOG_PATH.replace(LOG_PATH.with_suffix(".log.1"))  # keep the previous session's log
        env = dict(os.environ)
        env["PATH"] = f"{Path.home() / '.local' / 'bin'}:{env.get('PATH', '/usr/bin')}"
        env["NO_COLOR"] = "1"
        log(f"Starting ({kind}, {transport}): {self.host_bin} {' '.join(args)}")
        try:
            with open(LOG_PATH, "w") as logf:
                self.proc = subprocess.Popen(
                    [self.host_bin, *args], stdout=logf, stderr=subprocess.STDOUT,
                    stdin=subprocess.DEVNULL, env=env, start_new_session=True,
                )
        except OSError as exc:
            return f"ERR cannot start slatelink-host: {exc}"
        self.proc_args = args
        self.last_failure = ""  # an earlier session's error is not this one's
        self.owner_kind = kind
        self.transport = transport
        return "OK running"

    def restart_stream(self, reason: str) -> None:
        """Restart the running session with the same settings (fresh screen capture)."""
        with self.lock:
            if not self.running():
                return
            args, transport, kind = self.proc_args, self.transport, self.owner_kind
            log(f"Restarting SlateLink ({reason})")
            self._stop_process(keep_lease=True)
            self._ensure(args, transport, kind)

    def stop(self, reason: str, by_user: bool) -> None:
        """End the session (also leaves the direct link)."""
        with self.lock:
            if self.running():
                log(f"Stopping SlateLink ({reason})")
            self._stop_process()
            for pid in running_host_pids():
                terminate_pid(pid)
            self.stopped_by_user = by_user
        self.direct.leave()

    def _stop_process(self, keep_lease: bool = False) -> None:
        """Stop the host. `keep_lease`: it is restarted for the same tablet right away, so the
        tablet connection stays the owner (else nothing would end the session when it leaves)."""
        if self.proc is not None and self.proc.poll() is None:
            self.proc.terminate()  # the host stops its own GStreamer children
            try:
                self.proc.wait(6)
            except subprocess.TimeoutExpired:
                # Hung: kill its whole process group (it runs in its own session), so no
                # gst-launch child is left behind holding the capture or the ports.
                try:
                    os.killpg(self.proc.pid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):
                    self.proc.kill()
                try:
                    self.proc.wait(2)
                except subprocess.TimeoutExpired:
                    log(f"SlateLink pid {self.proc.pid} did not exit after SIGKILL")
                remove_leftover_monitor()
        self.proc = None
        self.proc_args = []
        self.owner_kind = ""
        if not keep_lease:
            self.owner = None
            self.orphaned_at = None

    # -------------------------------------------------------------- lease

    def touch(self, handler: object, background: bool = False) -> None:
        # A backgrounded app (screen off) still PINGs: that keeps the link, not the session,
        # alive, so an unwatched session ends after OWNER_SILENCE_S.
        if self.owner is handler and not background:  # (no lock: plain assignment, PING never waits)
            self.owner_seen = time.monotonic()
        if self.tablet_conn is handler:
            self.tablet_seen = time.monotonic()

    def release_stream(self, handler: object) -> None:
        """A deliberate exit only releases the stream owned by this control socket."""
        with self.lock:
            if self.owner is handler and self.owner_kind == "tablet":
                self.stop("tablet released stream", by_user=False)

    def disconnected(self, handler: object) -> None:
        with self.lock:
            if self.tablet_conn is handler:
                self.tablet_conn = None
            if self.owner is handler and self.running():
                self.orphaned_at = time.monotonic()

    def housekeeping(self) -> None:
        with self.lock:
            if self.proc is not None and self.proc.poll() is not None:
                log(f"SlateLink exited by itself (code {self.proc.returncode}); see {LOG_PATH}")
                self.last_failure = last_error_line()
                remove_leftover_monitor()
                self.proc = None
                self.proc_args = []
                self.owner = None
                self.owner_kind = ""
                self.transport = ""
                self.orphaned_at = None
                end = True
            else:
                end = False
                if self.running() and self.owner_kind == "tablet":
                    now = time.monotonic()
                    grace = DIRECT_GRACE_S if self.direct.switching() else OWNER_GRACE_S
                    if self.orphaned_at is not None and now - self.orphaned_at > grace:
                        reason = "tablet app closed"
                    elif self.owner is not None and now - self.owner_seen > OWNER_SILENCE_S:
                        reason = "tablet app in background / screen off"
                    else:
                        reason = ""
                    if reason:
                        log(f"Stopping SlateLink ({reason})")
                        self._stop_process()
                        end = True
        if end:
            self.direct.leave()

    # -------------------------------------------------------------- adb tunnels

    def _adb(self, *args: str, timeout: float = 4) -> subprocess.CompletedProcess:
        return subprocess.run([self.adb_bin, *args], capture_output=True, text=True, timeout=timeout)

    def poll_adb(self) -> None:
        """Keep the control port reachable over USB whenever the tablet is plugged in."""
        try:
            out = self._adb("devices").stdout
        except (OSError, subprocess.SubprocessError):
            return
        serials = {ln.split()[0] for ln in out.splitlines()[1:] if ln.strip().endswith("\tdevice")}
        ready = set()
        ports = [CONTROL_PORT]
        if self.running() and self.transport == "usb":
            ports.extend([VIDEO_PORT, INPUT_PORT, AUDIO_PORT, MIC_PORT])
        for serial in serials:
            missing = ports
            if serial in self.adb_serials:
                try:
                    result = self._adb("-s", serial, "reverse", "--list")
                except (OSError, subprocess.SubprocessError):
                    ready.add(serial)
                    continue
                entries = {tuple(row.split()[-2:]) for row in result.stdout.splitlines()}
                missing = [p for p in ports if (f"tcp:{p}", f"tcp:{p}") not in entries]
            if not missing or self._ensure_reverse(serial, missing):
                if missing:
                    log(f"Restored {len(missing)} tunnel(s) on {serial}")
                ready.add(serial)
            # else: not remembered, so the next poll tries again (the tablet was still settling)
        self.adb_serials = ready

    def _ensure_reverse(self, serial: str, ports: list[int]) -> bool:
        """True if every tunnel is in place."""
        sel = ["-s", serial] if serial else []
        ok = True
        for port in ports:
            try:
                ok = self._adb(*sel, "reverse", f"tcp:{port}", f"tcp:{port}").returncode == 0 and ok
            except (OSError, subprocess.SubprocessError):
                ok = False
        return ok

    def setup_stream_tunnels(self) -> None:
        # Left in place afterwards: harmless, and removing them could cut a session that is
        # about to start; they disappear when the tablet is unplugged.
        for serial in self.adb_serials or {""}:
            self._ensure_reverse(serial, [CONTROL_PORT, VIDEO_PORT, INPUT_PORT, AUDIO_PORT, MIC_PORT])


def terminate_pid(pid: int) -> None:
    log(f"Stopping SlateLink pid {pid} (not started by the agent)")
    try:
        os.kill(pid, signal.SIGTERM)
    except ProcessLookupError:
        return
    def alive() -> bool:
        # A zombie (exited, not yet reaped by its parent) is gone for our purposes.
        try:
            stat = Path(f"/proc/{pid}/stat").read_text()
        except OSError:
            return False
        return stat.rsplit(")", 1)[-1].split()[:1] != ["Z"]

    deadline = time.monotonic() + 6
    while time.monotonic() < deadline and alive():
        time.sleep(0.1)
    if alive():
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        remove_leftover_monitor()


def ipv4_broadcasts() -> list[tuple[str, str]]:
    """(local address, broadcast address) of every IPv4 network the PC is on (not loopback)."""
    try:
        out = subprocess.run(["ip", "-4", "-o", "addr", "show"], capture_output=True, text=True, timeout=3).stdout
    except (OSError, subprocess.SubprocessError):
        return []
    nets = []
    for line in out.splitlines():
        parts = line.split()
        if "inet" not in parts or "brd" not in parts or parts[1] == "lo":
            continue
        addr = parts[parts.index("inet") + 1].split("/")[0]
        nets.append((addr, parts[parts.index("brd") + 1]))
    return nets


def wake_macs() -> str:
    """MAC addresses of this PC's physical network cards (wired first), comma-separated: the
    tablet keeps them to send a Wake-on-LAN packet when the PC is asleep or off."""
    wired, wireless = [], []
    try:
        for dev in sorted(Path("/sys/class/net").iterdir()):
            if not (dev / "device").exists():
                continue  # virtual (bridge, VPN, docker, ...)
            try:
                mac = (dev / "address").read_text().strip().lower()
            except OSError:
                continue
            if not re.fullmatch(r"[0-9a-f]{2}(:[0-9a-f]{2}){5}", mac) or mac == "00:00:00:00:00:00":
                continue
            (wireless if (dev / "wireless").exists() else wired).append(mac)
    except OSError:
        pass
    return ",".join(dict.fromkeys(wired + wireless))


def beacon_loop(stop: threading.Event) -> None:
    payload = f"SLATELINK-PC 1 {socket.gethostname()}".encode()
    nets: list[tuple[str, str]] = []
    nets_at = 0.0
    while not stop.is_set():
        if time.monotonic() - nets_at > 5:  # networks rarely change; don't spawn `ip` every second
            nets = ipv4_broadcasts()
            nets_at = time.monotonic()
        for addr, brd in nets:
            try:
                with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
                    s.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
                    s.bind((addr, 0))
                    s.sendto(payload, (brd, BEACON_PORT))
            except OSError:
                pass
        stop.wait(1.0)


def plain_ip(ip: str) -> str:
    try:
        addr = ipaddress.ip_address(ip)
        if isinstance(addr, ipaddress.IPv6Address) and addr.ipv4_mapped:
            return str(addr.ipv4_mapped)
    except ValueError:
        pass
    return ip


def is_loopback(ip: str) -> bool:
    try:
        return ipaddress.ip_address(plain_ip(ip)).is_loopback
    except ValueError:
        return False


AGENT: Agent


MAX_LINE = 4096           # longest control/clipboard header line accepted
PREAUTH_TIMEOUT_S = 10   # a remote connection must pair (HELLO token=...) within this
CLIP_IDLE_S = 120        # clipboard link silent this long (tablet keepalive: 30 s) -> dead


_HELLO_RE = re.compile(r"HELLO \d+( |$)")
_HTTP_RE = re.compile(r" HTTP/\d(\.\d)?$")


def is_hello_line(line: str) -> bool:
    """A connection's first line must be exactly `HELLO <version> [token=..]`. Anything else (an
    HTTP request a web page made the browser send to this port, even `HELLO / HTTP/1.1` from a
    custom fetch method) closes the connection before a single command runs."""
    return bool(_HELLO_RE.match(line)) and not _HTTP_RE.search(line)


class Handler(socketserver.StreamRequestHandler):
    timeout = OWNER_SILENCE_S + 30

    def handle(self) -> None:
        peer = plain_ip(self.client_address[0])
        local = is_loopback(peer)
        # Nobody is trusted before HELLO, not even this PC: a web page can make the browser
        # connect to 127.0.0.1. Loopback (this PC, or the tablet over the USB tunnel) is
        # authenticated by its HELLO alone; a LAN peer needs the token.
        authed = False
        self.request.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.request.settimeout(PREAUTH_TIMEOUT_S)  # everyone must say HELLO promptly
        try:
            while True:
                raw = self.rfile.readline(MAX_LINE)
                if not raw:
                    break
                if len(raw) >= MAX_LINE and not raw.endswith(b"\n"):
                    return  # no command is this long: not a SlateLink client
                line = raw.decode("utf-8", "replace").strip()
                if not authed and not is_hello_line(line):
                    if not local:
                        log(f"Rejected control connection from {peer} (no HELLO)")
                    return
                if not line:
                    continue
                verb, *rest = line.split()
                opts = dict(p.split("=", 1) for p in rest if "=" in p)
                verb = verb.upper()
                if verb == "HELLO" and "probe" in opts:
                    if "device" in opts and AGENT.pairs:
                        self.reply(AGENT.pairs.probe(opts["device"], opts["probe"], opts.get("proof", ""), readiness))
                    else:
                        self.reply(readiness(AGENT.token, opts["probe"], opts.get("proof", "")))
                    return
                if verb == "HELLO":
                    device = opts.get("device")
                    if device:
                        valid = AGENT.pairs and AGENT.pairs.authenticate(device, self.reply, self.rfile.readline)
                    else:
                        valid = local or secrets.compare_digest(opts.get("token", "").encode(), AGENT.token.encode())
                    if not authed and valid and device:
                        with AGENT.lock:
                            valid = device in AGENT.pairs.devices()
                            if valid:
                                self.device_id = device
                                AGENT.connections[self.request] = device
                    if not authed and valid:
                        authed = True
                        self.request.settimeout(self.timeout)
                    if not authed:
                        log(f"Rejected control connection from {peer} (not paired)")
                        self.reply("ERR unauthorized: pair with RustDesk or USB")
                        return
                    # The token is only handed out over loopback (USB tunnel or this PC).
                    macs = wake_macs()
                    info = f" host={socket.gethostname()}" + (f" mac={macs}" if macs else "")
                    self.reply((f"OK token={AGENT.token}" if local and not device else "OK") + info)
                    continue
                if not authed:
                    self.reply("ERR unauthorized")
                    return
                AGENT.touch(self, background=(verb == "PING" and opts.get("bg") == "1"))
                if verb == "START":
                    if opts.get("source") == "panel":
                        if not local:
                            self.reply("ERR panel start only from this PC")
                            continue
                        log("START from the panel")
                        self.reply(AGENT.start_for_panel())
                        continue
                    transport = opts.get("transport", "usb")
                    if transport not in ("usb", "wifi"):
                        self.reply("ERR bad transport")
                        continue
                    mode = opts.get("mode")
                    try:
                        fps = int(opts["fps"]) if "fps" in opts else None
                    except ValueError:
                        fps = None
                    if fps is not None and not 30 <= fps <= 240:
                        fps = None
                    lowres = opts.get("lowres") == "1"
                    log(f"START from tablet at {peer} (transport={transport}, mode={mode or 'pc'}"
                        f"{f', fps={fps}' if fps else ''}{', game mode' if lowres else ''})")
                    self.reply(AGENT.start_for_tablet(self, transport, mode, peer, fps, lowres))
                elif verb == "APPLY":
                    self.reply(AGENT.apply_settings())
                elif verb == "RELEASE":
                    AGENT.release_stream(self)
                    self.reply("OK released")
                elif verb == "STOP":
                    AGENT.stop(f"STOP from {opts.get('source', peer)}", by_user=True)
                    self.reply("OK stopped")
                elif verb == "DIRECT":
                    self.reply(AGENT.direct.join(*direct_credentials(raw.decode("utf-8", "replace").rstrip("\r\n"))))
                elif verb == "UNDIRECT":
                    AGENT.direct.leave()
                    self.reply("OK")
                elif verb == "CLIPBOARD":
                    self.reply("OK")
                    self.clipboard_stream()
                    return
                elif verb == "PING":
                    self.reply(AGENT.ping_reply())
                elif verb == "STATUS":
                    proc = AGENT.proc
                    pid = proc.pid if proc is not None and proc.poll() is None else 0
                    self.reply(f"OK {AGENT.status_word()} owner={AGENT.owner_kind or '-'} "
                               f"transport={AGENT.transport or '-'} pid={pid}")
                else:
                    self.reply("ERR unknown command")
        except (OSError, ValueError):
            pass
        finally:
            with AGENT.lock:
                AGENT.connections.pop(self.request, None)
                AGENT.disconnected(self)

    def receive_file(self, parts: list[str], received: ReceivedBatch) -> bool:
        """`FILE|DROP <batch> <i> <n> <quoted name> <size>` + bytes from the tablet: saved under
        ~/Downloads/SlateLink; when the batch is complete the files go on the PC clipboard."""
        verb, batch, i, n, rel, size = parts[0], parts[1], parts[2], parts[3], unquote(parts[4]), int(parts[5])
        if not (i.isdigit() and n.isdigit()) or size > DROP_MAX:
            return False
        try:
            dest = received.target(batch, rel)
        except OSError as exc:
            log(f"Could not save a file from the tablet: {exc}")
            dest = None
        # Written as "<name>.part", renamed when complete: never a truncated file under the
        # real name. A file that can't be saved is still read (the stream stays in step).
        part = dest.with_name(f".{dest.name}.{secrets.token_hex(4)}.part") if dest else None
        left = size
        out = None
        try:
            if part:
                try:
                    out = open(part, "wb")
                except OSError as exc:
                    log(f"Could not save a file from the tablet: {exc}")
            while left > 0:
                chunk = self.rfile.read(min(left, 1 << 20))
                if not chunk:
                    return False
                if out:
                    try:
                        out.write(chunk)
                    except OSError as exc:
                        log(f"Could not save a file from the tablet: {exc}")
                        out.close()
                        out = None
                        part.unlink(missing_ok=True)
                left -= len(chunk)
            if out:
                out.close()
                out = None
                os.replace(part, dest)
        except OSError as exc:
            log(f"Could not save a file from the tablet: {exc}")
        finally:
            if out:
                out.close()
            if part and part.exists():
                part.unlink(missing_ok=True)
        if int(i) + 1 == int(n):
            paths = [p for p in received.paths() if os.path.exists(p)]
            if not paths:
                return True
            log(f"Received {n} file(s) from the tablet in {RECEIVED_DIR}")
            AGENT.clipboard.set_pc_files(paths)
            if verb == "DROP":
                names = ", ".join(Path(p).name for p in paths[:3]) + (" ..." if len(paths) > 3 else "")
                _notify("Files from the tablet", f"{names}\nSaved in Downloads/SlateLink (also copied: paste them anywhere)")
            else:
                AGENT.clipboard.net.send_files(paths)  # the tablet's copied files: every PC
        return True

    def reply(self, text: str) -> None:
        with self.write_lock:
            self.wfile.write((text + "\n").encode())
            self.wfile.flush()

    def setup(self) -> None:
        super().setup()
        self.write_lock = threading.Lock()

    def clipboard_stream(self) -> None:
        """This connection now carries clipboard frames both ways until it closes."""
        # The tablet sends a keepalive line every 30 s: a connection silent for much longer is
        # dead (Wi-Fi roam without a reset), and must not keep blocking pushes to the PC side.
        self.request.settimeout(CLIP_IDLE_S)
        self.request.setsockopt(socket.SOL_SOCKET, socket.SO_KEEPALIVE, 1)
        AGENT.clipboard.add(self)
        received = ReceivedBatch()
        done = threading.Event()

        def keepalive() -> None:
            # A line every 30 s the other way too: the tablet then notices a dead link by its
            # read timeout instead of waiting forever for a push that never comes.
            while not done.wait(30):
                try:
                    with self.write_lock:
                        self.wfile.write(b"\n")
                        self.wfile.flush()
                except (OSError, ValueError):
                    return

        threading.Thread(target=keepalive, daemon=True).start()
        try:
            while True:
                header = self.rfile.readline(MAX_LINE)
                if not header:
                    return
                parts = header.decode("utf-8", "replace").split()
                if len(parts) == 6 and parts[0] in ("FILE", "DROP") and parts[5].isdigit():
                    if not self.receive_file(parts, received):
                        return
                    continue
                if len(parts) != 3 or parts[0] != "CLIP" or not parts[2].isdigit():
                    continue  # (keepalive lines and anything unknown are ignored)
                n = int(parts[2])
                if n > CLIP_MAX:
                    return
                data = self.rfile.read(n)
                if len(data) != n:
                    return
                mime = parts[1]
                if len(mime) <= 100 and mime.isprintable() and \
                        (mime.startswith("text/") or mime in CLIP_IMAGE_TYPES):
                    AGENT.clipboard.set_pc(mime, data)
                # Every CLIP is acknowledged once the PC clipboard holds it, so the tablet can
                # press Ctrl+V for an image pasted from its keyboard only when it is there.
                # (Older apps ignore the line, like a keepalive.)
                self.reply("CLIPSET")
        finally:
            done.set()
            AGENT.clipboard.remove(self)


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True
    address_family = socket.AF_INET6

    def server_bind(self) -> None:
        # Dual-stack: IPv4 clients arrive as ::ffff:a.b.c.d.
        self.socket.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
        super().server_bind()


def manage_devices(host, request):
    with host.lock:
        if not host.pairs:
            return {"ok": False, "error": "Pairing unavailable"}
        if request.get("action") == "list":
            return {"ok": True, "devices": host.pairs.devices()}
        ident = request.get("id")
        if request.get("action") != "revoke" or not isinstance(ident, str) or not host.pairs.revoke(ident):
            return {"ok": False, "error": "Unknown device"}
        for conn, device in list(host.connections.items()):
            if device == ident:
                del host.connections[conn]
                try:
                    conn.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
        if any(getattr(h, "device_id", None) == ident for h in (host.owner, host.tablet_conn)):
            host.stop("device revoked", by_user=True)
        return {"ok": True}


class Management(socketserver.StreamRequestHandler):
    timeout = 3

    def handle(self):
        try:
            request = json.loads(self.rfile.readline(1024))
            if isinstance(request, dict):
                self.wfile.write((json.dumps(manage_devices(AGENT, request)) + "\n").encode())
        except (ValueError, OSError):
            return


def start_management():
    # Never expose revocation over the tablet TCP or USB transports.
    if not os.environ.get("XDG_RUNTIME_DIR"):
        return None
    folder = Path(os.environ["XDG_RUNTIME_DIR"])
    path = folder / "rustlink-trust.sock"
    try:
        meta = folder.stat()
        if meta.st_uid != os.getuid() or meta.st_mode & 0o077:
            return None
        path.unlink(missing_ok=True)
        server = socketserver.UnixStreamServer(str(path), Management)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        return server
    except OSError:
        log("Local device management unavailable")
        return None


def main() -> int:
    global AGENT
    AGENT = Agent()
    try:
        server = Server(("::", CONTROL_PORT), Handler)
    except OSError:  # IPv6 disabled in the kernel: IPv4 only
        class Server4(Server):
            address_family = socket.AF_INET

            def server_bind(self) -> None:
                socketserver.TCPServer.server_bind(self)
        server = Server4(("0.0.0.0", CONTROL_PORT), Handler)
    log(f"Listening on :{CONTROL_PORT} (host binary: {AGENT.host_bin}, adb: {AGENT.adb_bin})")
    if AGENT.direct.home or AGENT.direct.active():
        # Restarted while on the direct link with no session: go back to normal Wi-Fi.
        AGENT.direct.leave()

    stop = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: stop.set())
    signal.signal(signal.SIGINT, lambda *_: stop.set())
    threading.Thread(target=server.serve_forever, daemon=True).start()
    threading.Thread(target=beacon_loop, args=(stop,), daemon=True).start()
    threading.Thread(target=AGENT.clipboard.watch, args=(stop,), daemon=True).start()
    threading.Thread(target=seat_guard, args=(stop,), daemon=True).start()
    threading.Thread(target=display_guard, args=(stop,), daemon=True).start()

    management = start_management()
    next_adb = 0.0
    while not stop.is_set():
        AGENT.housekeeping()
        if time.monotonic() >= next_adb:
            if AGENT.pairs:
                try:
                    AGENT.pairs.refresh()
                except OSError:
                    log("Could not refresh RustDesk invitation")
            AGENT.poll_adb()
            next_adb = time.monotonic() + ADB_POLL_S
        stop.wait(0.5)

    log("Shutting down")
    if management:
        management.shutdown()
        management.server_close()
    server.shutdown()
    with AGENT.lock:
        AGENT._stop_process()
    AGENT.direct.leave(blocking=True)  # restore normal Wi-Fi before systemd kills us
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

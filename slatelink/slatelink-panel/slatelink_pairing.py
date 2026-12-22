"""Single-use invitations carried by RustDesk's authenticated file channel."""
import hmac
import json
import os
from pathlib import Path
import re
import secrets
import stat
import threading
import time


def sign(key, message):
    return hmac.digest(key.encode(), message.encode(), "sha256").hex()


def private_write(path, data):
    path.parent.mkdir(parents=True, mode=0o700, exist_ok=True)
    tmp = path.with_name("." + secrets.token_hex(16))
    try:
        with os.fdopen(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as f:
            f.write(data)
        os.replace(tmp, path)
    finally:
        tmp.unlink(missing_ok=True)


class RustDeskPairs:
    # The ticket becomes one independent tablet credential on first verified
    # use. Never export the USB key or accept an invitation from an old run.
    lifetime = 300

    def __init__(self, folder: Path, hostname: str):
        self.ticket = folder / "rustlink-invite"
        self.registry = folder / "rustlink-devices.json"
        self.host = hostname
        self.lock = threading.Lock()
        self.pending = None
        self.deadline = 0
        self.keys = {}
        if self.registry.exists():
            with os.fdopen(os.open(self.registry, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)) as f:
                meta = os.fstat(f.fileno())
                if (meta.st_uid != os.getuid() or not stat.S_ISREG(meta.st_mode)
                        or meta.st_mode & 0o077 or meta.st_size > 65536):
                    raise ValueError("unsafe enrollment registry")
                saved = json.load(f)
            for ident, key in saved.items():
                if (isinstance(key, str) and re.fullmatch("[0-9a-f]{32}", ident)
                        and re.fullmatch("[0-9a-f]{64}", key)):
                    self.keys[ident] = key
        self.refresh()

    def refresh(self):
        with self.lock:
            if time.monotonic() < self.deadline:
                return
            ident, key = secrets.token_hex(16), secrets.token_hex(32)
            private_write(self.ticket, f"RL1 {self.host} {ident} {key}\n")
            self.pending = (ident, key)
            self.deadline = time.monotonic() + self.lifetime

    def probe(self, ident, nonce, proof, readiness):
        with self.lock:
            key = self.keys.get(ident)
            if key is None and self.pending and self.pending[0] == ident and time.monotonic() < self.deadline:
                key = self.pending[1]
            if key is None:
                return "ERR unauthorized"
        result = readiness(key, nonce, proof)
        if not result.startswith("ready "):
            return result
        with self.lock:
            if ident in self.keys:
                return result
            if self.pending != (ident, key) or time.monotonic() >= self.deadline or len(self.keys) >= 128:
                return "ERR unauthorized"
            updated = {**self.keys, ident: key}
            private_write(self.registry, json.dumps(updated))
            self.keys = updated
            self.pending = None
            self.deadline = 0
        self.refresh()
        return result

    def authenticate(self, ident, reply, read):
        with self.lock:
            key = self.keys.get(ident)
        if not key:
            return False
        nonce = secrets.token_hex(32)
        reply("CHALLENGE " + nonce)
        proof = read(128).rstrip(b"\r\n")
        return secrets.compare_digest(proof, ("AUTH " + sign(key, "control:" + nonce)).encode())

    def revoke(self, ident):
        with self.lock:
            if ident not in self.keys:
                return False
            updated = self.keys.copy()
            del updated[ident]
            private_write(self.registry, json.dumps(updated))
            self.keys = updated
            return True

    def devices(self):
        with self.lock:
            return list(self.keys)

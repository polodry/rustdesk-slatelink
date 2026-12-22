import tempfile
from pathlib import Path
import unittest
from unittest.mock import patch

from slatelink_pairing import RustDeskPairs, sign
import slatelink_agent as agent


class Enrollment(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dir = Path(temp.name)
        self.pairs = RustDeskPairs(self.dir, "desk")
        _, _, self.ident, self.key = self.pairs.ticket.read_text().split()

    def probe(self, locked=False, key=None):
        nonce = "ad" * 16
        with patch.object(agent, "_loginctl", side_effect=["2", "yes", "no"]), \
                patch.object(agent, "pc_locked", return_value=locked), \
                patch.object(agent.socket, "gethostname", return_value="desk"):
            return self.pairs.probe(self.ident, nonce, sign(key or self.key, "probe:" + nonce), agent.readiness)

    def test_invalid_or_locked_does_not_enroll(self):
        self.assertEqual(self.probe(key="wrong"), "ERR unauthorized")
        self.assertTrue(self.probe(locked=True).startswith("locked desk "))
        self.assertFalse(self.pairs.registry.exists())
        self.assertFalse(self.pairs.authenticate(self.ident, self.fail, self.fail))

    def test_expired_invite(self):
        self.pairs.deadline = 0
        self.assertEqual(self.probe(), "ERR unauthorized")
        self.pairs.refresh()
        self.assertNotIn(self.key, self.pairs.ticket.read_text())

    def test_persist_and_reconnect(self):
        self.assertTrue(self.probe().startswith("ready desk "))
        for f in (self.pairs.ticket, self.pairs.registry):
            self.assertEqual(f.stat().st_mode & 0o777, 0o600)
        self.assertNotIn(self.key, self.pairs.ticket.read_text())
        saved = RustDeskPairs(self.dir, "desk")
        sent = []
        def answer(_):
            self.assertTrue(sent[-1].startswith("CHALLENGE "))
            return ("AUTH " + sign(self.key, "control:" + sent[-1].split()[1]) + "\n").encode()
        self.assertTrue(saved.authenticate(self.ident, sent.append, answer))
        old = answer(0)
        self.assertFalse(saved.authenticate(self.ident, sent.append, lambda _: old))

    def test_revoke_denies_reconnect_even_after_restart(self):
        self.assertTrue(self.probe().startswith("ready "))
        self.assertTrue(self.pairs.revoke(self.ident))
        self.assertEqual(self.probe(), "ERR unauthorized")
        self.pairs = RustDeskPairs(self.dir, "desk")
        self.assertFalse(self.pairs.authenticate(self.ident, self.fail, self.fail))

    def test_local_management_lists_and_disconnects_only_revoked_device(self):
        import socket
        import threading
        from types import SimpleNamespace
        self.assertTrue(self.probe().startswith("ready "))
        active, remote = socket.socketpair()
        self.addCleanup(active.close)
        self.addCleanup(remote.close)
        remote.settimeout(1)
        host = SimpleNamespace(lock=threading.RLock(), pairs=self.pairs,
                               connections={active:self.ident}, owner=None, tablet_conn=None)
        self.assertEqual(agent.manage_devices(host, {"action":"list"}),
                         {"ok":True, "devices":[self.ident]})
        self.assertTrue(agent.manage_devices(host, {"action":"revoke","id":self.ident})["ok"])
        self.assertEqual(remote.recv(1), b"")
        self.assertEqual(agent.manage_devices(host, {"action":"list"})["devices"], [])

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

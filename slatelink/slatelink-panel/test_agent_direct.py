"""Run: python3 -m unittest test_agent_direct (from slatelink-panel)."""
import unittest

from slatelink_agent import DIRECT_SSID, DirectLink, valid_wpa_psk


class WpaPsk(unittest.TestCase):
    def test_accepts_standard_passphrases_and_hex_key(self):
        for psk in (
            "password",
            "abcdefgh",
            "correct horse battery staple",
            "P@ssw0rd!#%",
            "a" * 63,
            "0123456789abcdef" * 4,
            "F" * 64,
        ):
            self.assertTrue(valid_wpa_psk(psk), repr(psk))

    def test_rejects_invalid_passphrases(self):
        for psk in (
            "",
            "short",
            "g" * 64,  # 64 non-hex chars are not a raw PMK
            "a" * 65,
            "pass\tword",
            "password\n",
            "pässwort",
        ):
            self.assertFalse(valid_wpa_psk(psk), repr(psk))

    def test_direct_link_join_rejects_invalid_before_touching_nmcli(self):
        link = DirectLink()
        self.assertEqual(link.join(DIRECT_SSID, "bad"), "ERR bad direct-link credentials")
        self.assertEqual(link.join(DIRECT_SSID, "pass\tword"), "ERR bad direct-link credentials")
        self.assertEqual(link.join("other", "P@ssw0rd123"), "ERR bad direct-link credentials")


if __name__ == "__main__":
    unittest.main()

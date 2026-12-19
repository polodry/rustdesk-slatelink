"""Run: python3 -m unittest test_agent_hello (from slatelink-panel)."""
import unittest

from slatelink_agent import is_hello_line


class HelloLine(unittest.TestCase):
    def test_real_clients(self):
        for line in ("HELLO 1", "HELLO 1 token=abc", "HELLO 12 token=abc x=1"):
            self.assertTrue(is_hello_line(line), line)

    def test_browser_and_junk_rejected(self):
        for line in (
            "GET / HTTP/1.1",
            "POST /x HTTP/1.1",
            "OPTIONS / HTTP/1.1",
            "HELLO / HTTP/1.1",
            "HELLO 1 HTTP/1.1",
            "HELLO",
            "HELLO x",
            "HELLO1",
            "START transport=usb",
            "FILE|DROP 1 0 1 a 3",
        ):
            self.assertFalse(is_hello_line(line), line)


if __name__ == "__main__":
    unittest.main()

"""Run: python3 -m unittest test_agent_clip (from slatelink-panel)."""
import unittest
from pathlib import Path

from slatelink_agent import _safe_rel


class SafeRel(unittest.TestCase):
    def test_normal_paths(self):
        self.assertEqual(_safe_rel("a.txt"), Path("a.txt"))
        self.assertEqual(_safe_rel("dir/sub/b.png"), Path("dir/sub/b.png"))
        self.assertEqual(_safe_rel("./dir//c"), Path("dir/c"))

    def test_rejected(self):
        for rel in ("", "..", "../x", "a/../../x", "a\x00b", "bad\nname", "tab\tname"):
            self.assertIsNone(_safe_rel(rel), repr(rel))


if __name__ == "__main__":
    unittest.main()

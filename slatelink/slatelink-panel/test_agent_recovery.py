import os
import unittest
from unittest.mock import Mock, patch

from slatelink_agent import Agent, CONTROL_PORT, DIRECT_SSID, apply_tablet_request, direct_credentials


class Recovery(unittest.TestCase):
    def test_direct_preserves_spaces(self):
        key = " a b=c d  "
        self.assertEqual(direct_credentials(f"DIRECT ssid={DIRECT_SSID} psk={key}"),
                         (DIRECT_SSID, key))

    @patch.dict(os.environ, {"HYPRLAND_INSTANCE_SIGNATURE": "test", "XDG_CURRENT_DESKTOP": ""})
    def test_hyprland_keeps_panel_rate(self):
        cfg = apply_tablet_request({"fps": 60}, "wifi", None, "pc", 120, False)
        self.assertEqual(cfg["fps"], 60)

    def test_restore_missing_reverse_without_rebinding_healthy_tunnel(self):
        agent = Agent.__new__(Agent)
        agent.proc = None
        agent.adb_serials = {"tablet"}
        devices = Mock(stdout="List of devices attached\ntablet\tdevice\n")
        agent._adb = Mock(side_effect=[devices, Mock(stdout=""), devices,
            Mock(stdout=f"host-1 tcp:{CONTROL_PORT} tcp:{CONTROL_PORT}\n")])
        agent._ensure_reverse = Mock(return_value=True)
        agent.poll_adb()
        agent.poll_adb()
        agent._ensure_reverse.assert_called_once_with("tablet", [CONTROL_PORT])

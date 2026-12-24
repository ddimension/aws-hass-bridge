"""Pure helpers of bridge_device.py: python3 -m unittest."""

import importlib.util
import pathlib
import sys
import types
import unittest

_DIR = pathlib.Path(__file__).parent.parent / "custom_components"
_PKG = types.ModuleType("aws_hass_bridge")
_PKG.__path__ = [str(_DIR / "aws_hass_bridge")]
sys.modules["aws_hass_bridge"] = _PKG
_SPEC = importlib.util.spec_from_file_location(
    "aws_hass_bridge.bridge_device", _DIR / "aws_hass_bridge" / "bridge_device.py"
)
b = importlib.util.module_from_spec(_SPEC)
sys.modules["aws_hass_bridge.bridge_device"] = b
_SPEC.loader.exec_module(b)  # type: ignore[union-attr]


class ParseStatus(unittest.TestCase):
    def test_full(self):
        st = b.parse_status({"version": "1.5.0 ", "aws_connected": True, "endpoints": 48, "received": 1})
        self.assertEqual(st, {"version": "1.5.0", "aws_connected": True, "endpoints": 48})

    def test_missing_or_wrong_types(self):
        for raw in (None, {}, "x", {"version": 3, "aws_connected": "yes", "endpoints": "5"}, {"endpoints": True, "version": " "}):
            self.assertEqual(b.parse_status(raw), {"version": None, "aws_connected": False, "endpoints": None})

    def test_zero_endpoints(self):
        self.assertEqual(b.parse_status({"endpoints": 0})["endpoints"], 0)
        self.assertIsNone(b.parse_status({"endpoints": -1})["endpoints"])


class Throttle(unittest.TestCase):
    def test_decisions(self):
        self.assertTrue(b.should_write_request(None, 100.0))
        self.assertFalse(b.should_write_request(100.0, 105.0))
        self.assertTrue(b.should_write_request(100.0, 110.0))
        self.assertTrue(b.should_write_request(100.0, 50.0))  # clock went backwards: do not block forever


class Accounts(unittest.TestCase):
    def test_count(self):
        accounts = {
            "a": {"status": "assigned"},
            "b": {"status": "pending"},
            "c": {"status": "pending"},
            "d": "garbage",
        }
        self.assertEqual(b.count_accounts(accounts), (1, 2))
        self.assertEqual(b.count_accounts(None), (0, 0))


if __name__ == "__main__":
    unittest.main()

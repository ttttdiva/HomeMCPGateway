"""Deterministic contract tests for the on-demand Rust driver (no real desktop)."""
import unittest
from unittest.mock import Mock

from home_mcp_gateway import cua_backend as c

class CuaBackendTests(unittest.TestCase):
    def state(self):
        return {"pid": 4, "window_id": 9, "window_bounds": {"x": -200, "y": 100, "width": 400, "height": 200},
                "screenshot_width": 200, "screenshot_height": 100, "frame_scale": .5,
                "capture_id": "capture-1", "elements": [
                    {"element_token": "s00000001:1", "label": "Apply", "role": "Button", "enabled": True,
                     "frame": {"x": -180, "y": 120, "w": 40, "h": 30}, "actions": ["invoke"]}]}
    def driver(self):
        d = Mock()
        d.observe.return_value = (self.state(), None)
        d.call.return_value = {"structuredContent": {"effect": "unverifiable"}}
        return d
    def test_background_click_uses_exact_capture_and_scaled_coordinates(self):
        d = self.driver()
        r = c.perform(d, pid=4, hwnd=9, action="click", x=-160, y=140)
        d.call.assert_called_once_with("click", {"pid": 4, "window_id": 9, "delivery_mode": "background",
                "button": "left", "count": 1, "x": 20, "y": 20, "capture_id": "capture-1"}, mutating=True)
        self.assertEqual(r["backend"], "CuaDriver")
        self.assertEqual(r["verification"]["status"], "unknown")
        self.assertEqual(r["driver_effect"], "unverifiable")
    def test_semantic_click_uses_token_without_raising(self):
        d = self.driver()
        c.perform(d, pid=4, hwnd=9, action="click", target={"rect": [-180,120,-140,150],
                  "label": "Apply", "type": "Button"}, state=self.state(), token="s00000001:1")
        self.assertEqual(d.call.call_args.args[1]["element_token"], "s00000001:1")
        self.assertEqual(d.call.call_args.args[1]["delivery_mode"], "background")
        d.observe.assert_not_called()
    def test_refused_never_retries_foreground(self):
        d = self.driver()
        d.call.side_effect = c.CuaError("background_unavailable")
        with self.assertRaisesRegex(c.CuaError, "background_unavailable"):
            c.perform(d, pid=4, hwnd=9, action="click", x=-160, y=140)
        self.assertEqual(d.call.call_count, 1)
    def test_outside_window_and_stale_token_do_not_dispatch(self):
        d = self.driver()
        with self.assertRaises(c.CuaError):
            c.perform(d, pid=4, hwnd=9, action="click", x=900, y=140)
        with self.assertRaises(c.CuaError):
            c.perform(d, pid=4, hwnd=9, action="click", target={"rect": [-180,120,-140,150],
                      "label": "Apply", "type": "Button"}, state=self.state(), token="s00000002:1")
        d.call.assert_not_called()
    def test_unverifiable_dispatch_is_not_refusal_or_completion(self):
        d = c.Driver("unused")
        d.request = Mock(return_value={"structuredContent": {"effect": "unverifiable"}})
        self.assertEqual(d.call("click", {}, mutating=True)["structuredContent"]["effect"], "unverifiable")
        d.request.return_value = {"structuredContent": {"effect": "partial"}}
        with self.assertRaises(c.CuaError) as error:
            d.call("click", {}, mutating=True)
        self.assertTrue(error.exception.uncertain)
    def test_set_value_is_verified_only_with_exact_readback(self):
        d = self.driver()
        s = self.state()
        s["elements"][0].update(role="Edit", label="Field", actions=["set_value"], value="new")
        d.observe.return_value = (s, None)
        r = c.perform(d, pid=4, hwnd=9, action="set_value", text="new",
                      target={"rect": [-180,120,-140,150], "label":"Field", "type":"Edit"})
        self.assertEqual(d.call.call_args.args[0], "set_value")
        self.assertEqual(r["verification"]["status"], "confirmed")

class VendoredRuntimeTests(unittest.TestCase):
    def test_runtime_integrity_and_package_relative_lookup(self):
        from pathlib import Path
        import os
        from unittest.mock import patch
        with patch.dict(os.environ, {"CUA_DRIVER_PATH": "", "CUA_DRIVER_BACKEND": "", "PATH": ""}):
            self.assertEqual(c.validate_vendored_bundle(), c.vendored_root())
            if os.name == "nt":
                self.assertEqual(Path(c.executable()), c.vendored_root() / "cua-driver.exe")

    def test_missing_local_bundle_does_not_fall_back_to_path(self):
        from pathlib import Path
        import os
        import tempfile
        from unittest.mock import patch
        if os.name != "nt":
            self.skipTest("Windows runtime")
        with tempfile.TemporaryDirectory() as root, patch.object(c, "vendored_root", return_value=Path(root)):
            with patch.dict(os.environ, {"CUA_DRIVER_PATH": "", "CUA_DRIVER_BACKEND": ""}):
                with self.assertRaisesRegex(c.CuaError, "cua_driver_bundled_executable_missing"):
                    c.executable()


if __name__ == "__main__":
    unittest.main()

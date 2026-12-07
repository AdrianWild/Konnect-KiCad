"""Tests for where the plugin keeps its settings."""

import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import types
import unittest
from unittest import mock


PLUGIN_DIR = Path(__file__).resolve().parents[1]


def load_settings_dialog():
    wx = types.ModuleType("wx")
    wx.Dialog = object
    sys.modules.setdefault("wx", wx)
    spec = importlib.util.spec_from_file_location(
        "settings_dialog_location_under_test", PLUGIN_DIR / "settings_dialog.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class SettingsLocationTests(unittest.TestCase):
    def setUp(self):
        self.dialog = load_settings_dialog()
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.plugin_dir = self.root / "plugin"
        self.plugin_dir.mkdir()
        self.user_file = self.root / "user" / "konnect" / "settings.json"
        patcher = mock.patch.object(
            self.dialog, "user_settings_path", return_value=str(self.user_file))
        patcher.start()
        self.addCleanup(patcher.stop)
        self.addCleanup(self.temp.cleanup)

    def test_settings_live_outside_the_plugin_folder(self):
        for platform, home_part in [("darwin", "Application Support"), ("linux", ".config")]:
            with mock.patch.object(sys, "platform", platform):
                path = load_settings_dialog().user_settings_path()
            self.assertIn(home_part, path)
            self.assertTrue(path.endswith(os.path.join("konnect", "settings.json")))

    def test_an_older_plugin_folder_file_is_still_read(self):
        legacy = self.plugin_dir / "settings.json"
        legacy.write_text(json.dumps({"ipc_socket_path": "ipc:///tmp/kicad/api.sock"}))
        self.assertEqual(self.dialog.active_settings_path(str(self.plugin_dir)), str(legacy))

    def test_the_user_folder_file_wins_once_it_exists(self):
        (self.plugin_dir / "settings.json").write_text("{}")
        self.dialog.save_settings(str(self.user_file), {"log_level": "debug"})
        self.assertTrue(self.user_file.exists(), "save creates the user folder")
        self.assertEqual(
            self.dialog.active_settings_path(str(self.plugin_dir)), str(self.user_file))
        self.assertEqual(self.dialog.load_settings(str(self.user_file))["log_level"], "debug")

    def test_with_no_file_anywhere_the_user_folder_is_used(self):
        self.assertEqual(
            self.dialog.active_settings_path(str(self.plugin_dir)), str(self.user_file))


if __name__ == "__main__":
    unittest.main()

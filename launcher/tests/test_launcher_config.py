"""Unit tests for launcher.json persistence and repo validation."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from victory_launcher.core.launcher_config import LauncherConfig, validate_repo_dir


class LauncherConfigTests(unittest.TestCase):
    def test_roundtrip_preserves_unknown_keys_and_declined_signature(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cfg_file = Path(tmp) / "launcher.json"
            cfg_file.write_text(
                json.dumps({"repo_path": "/a/b", "future_field": [1, 2, 3]}),
                encoding="utf-8",
            )
            cfg = LauncherConfig.load(cfg_file)
            self.assertEqual(cfg.repo_path, "/a/b")
            cfg.declined_hardware_signature = "deadbeef12345678"
            cfg.declined_recommendation_revision = 2
            cfg.acknowledged_low_vram_notice_revision = 2
            cfg.last_launcher_version = "0.3.1"
            cfg.distrobox_name = "development"
            cfg.use_distrobox_for_build = True
            cfg.nix_shell_file = "dev shell/shell.nix"
            cfg.save(cfg_file)

            reloaded = LauncherConfig.load(cfg_file)
            self.assertEqual(reloaded.declined_hardware_signature, "deadbeef12345678")
            self.assertEqual(reloaded.declined_recommendation_revision, 2)
            self.assertEqual(reloaded.acknowledged_low_vram_notice_revision, 2)
            self.assertEqual(reloaded.last_launcher_version, "0.3.1")
            self.assertEqual(reloaded.distrobox_name, "development")
            self.assertTrue(reloaded.use_distrobox_for_build)
            self.assertEqual(reloaded.nix_shell_file, "dev shell/shell.nix")
            self.assertEqual(reloaded.extra.get("future_field"), [1, 2, 3])

    def test_legacy_launcher_json_defaults_recommendation_revisions_to_zero(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cfg_file = Path(tmp) / "launcher.json"
            cfg_file.write_text(
                json.dumps(
                    {
                        "repo_path": "/repo",
                        "declined_hardware_signature": "abcdef0123456789",
                    }
                ),
                encoding="utf-8",
            )
            cfg = LauncherConfig.load(cfg_file)
            self.assertEqual(cfg.declined_hardware_signature, "abcdef0123456789")
            self.assertEqual(cfg.declined_recommendation_revision, 0)
            self.assertEqual(cfg.acknowledged_low_vram_notice_revision, 0)
            self.assertEqual(cfg.last_launcher_version, "")

    def test_migrates_from_legacy_victory_launcher_config(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fake_home = Path(tmp)
            legacy_file = fake_home / ".config" / "victory-launcher" / "launcher.json"
            legacy_file.parent.mkdir(parents=True)
            legacy_file.write_text(
                json.dumps({"repo_path": "/var/home/tim/Git/VIctory-xmem", "distrobox_name": "development"}),
                encoding="utf-8",
            )
            cfg = LauncherConfig.load(home=fake_home)
            self.assertEqual(cfg.repo_path, "/var/home/tim/Git/VIctory-xmem")
            self.assertEqual(cfg.distrobox_name, "development")
            saved_path = cfg.save(home=fake_home)
            self.assertEqual(saved_path, fake_home / ".config" / "xmemlauncher" / "launcher.json")
            self.assertTrue(saved_path.is_file())

    def test_validate_repo_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            ok, _ = validate_repo_dir(repo)
            self.assertFalse(ok)
            (repo / "run.sh").write_text("#!/bin/bash\n", encoding="utf-8")
            (repo / "run.conf.default").write_text("MUTE=\n", encoding="utf-8")
            ok2, _ = validate_repo_dir(repo)
            self.assertTrue(ok2)


if __name__ == "__main__":
    unittest.main()

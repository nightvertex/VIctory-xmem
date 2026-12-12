"""Verify curated plain-English settings catalog covers the real repo `run.conf.default`."""

from __future__ import annotations

import unittest
from pathlib import Path

from victory_launcher.core.run_conf import SettingDef, parse_defaults
from victory_launcher.core.settings_catalog import (
    GROUP_ORDER,
    build_display_settings,
    group_display_settings,
)

REPO_ROOT = Path(__file__).resolve().parents[2]


class SettingsCatalogTests(unittest.TestCase):
    def test_all_repo_defaults_have_plain_english_metadata(self) -> None:
        defs = parse_defaults((REPO_ROOT / "run.conf.default").read_text(encoding="utf-8"))
        display = build_display_settings(defs)
        self.assertEqual({item.key for item in display}, {item.name for item in defs} | {"PROTON"})
        for item in display:
            self.assertIn(item.group, GROUP_ORDER)
            self.assertTrue(item.title, f"Empty title for {item.key}")
            self.assertNotEqual(
                item.title,
                item.key,
                f"Expected human-readable title rather than raw env var for {item.key}",
            )
            self.assertGreater(len(item.summary), 15, f"Summary too short for {item.key}")
            short_def = item.short_label_for(None)
            self.assertTrue(short_def, f"Empty short default label for {item.key}")
            self.assertLessEqual(
                len(short_def),
                32,
                f"Short default label too long for {item.key}: {short_def!r}",
            )
            for choice in item.choices:
                short_val = item.short_label_for(choice)
                self.assertTrue(short_val, f"Empty short choice label for {item.key}={choice}")
                self.assertLessEqual(
                    len(short_val),
                    32,
                    f"Short choice label too long for {item.key}={choice}: {short_val!r}",
                )

        grouped = group_display_settings(display)
        self.assertEqual(sum(len(items) for _, items in grouped), len(display))

        ui_plane = next(item for item in display if item.key == "VICTORY_UI_PLANE")
        self.assertIn("Auto", ui_plane.label_for(None))
        self.assertEqual(ui_plane.short_label_for("3840x2160"), "On (3840×2160)")

        hdr = next(item for item in display if item.key == "VICTORY_HDR")
        self.assertEqual(hdr.warning, "")
        self.assertIn("hdr10", hdr.summary.lower())
        self.assertEqual(hdr.short_label_for("1"), "On")

        wayland = next(item for item in display if item.key == "VICTORY_WAYLAND")
        self.assertEqual(wayland.group, "Upscaling & Display")
        self.assertEqual(wayland.choices, ("0", "1"))
        self.assertEqual(wayland.short_label_for("1"), "On")

        monitor = next(item for item in display if item.key == "VICTORY_WAYLAND_MONITOR")
        self.assertEqual(monitor.group, "Upscaling & Display")
        self.assertIn("DP-1", monitor.choices)
        self.assertEqual(monitor.short_label_for("DP-1"), "DP-1")

        present_mode = next(item for item in display if item.key == "VICTORY_PRESENT_MODE")
        self.assertEqual(present_mode.group, "Upscaling & Display")
        self.assertIn("mailbox", present_mode.choices)
        self.assertIn("fifo", present_mode.choices)
        self.assertEqual(present_mode.short_label_for("mailbox"), "Mailbox")
        self.assertEqual(present_mode.short_label_for("fifo"), "FIFO")

        hwrt = next(item for item in display if item.key == "VICTORY_HW_RT")
        self.assertTrue(hwrt.rewarms_pipelines)
        self.assertEqual(hwrt.group, "Essential")
        defs_by_name = {d.name: d for d in defs}
        self.assertEqual(defs_by_name["VICTORY_HW_RT"].default, "1")
        self.assertEqual(defs_by_name["VICTORY_HW_RT_REUSE"].default, "1")
        self.assertEqual(defs_by_name["VICTORY_HW_RT_DEMOTE"].default, "auto")
        self.assertEqual(defs_by_name["VICTORY_HW_RT_COMPACT"].default, "auto")
        self.assertEqual(defs_by_name["VICTORY_HW_RT_LEAN_BUILDER"].default, "1")

        for key in (
            "VICTORY_TITLE_VRAM_MB",
            "VICTORY_STATIC_VRAM",
            "VICTORY_TEXTURE_ROOM_PERCENT",
            "VICTORY_TEXTURE_ROOM_CAP_PERCENT",
            "VICTORY_TEXTURE_KEEP",
        ):
            item = next(entry for entry in display if entry.key == key)
            self.assertEqual(item.group, "Performance & Memory")
            self.assertFalse(item.rewarms_pipelines)
            self.assertEqual(item.default_value, "")
    def test_proton_is_a_launcher_only_text_setting(self) -> None:
        proton = next(item for item in build_display_settings([]) if item.key == "PROTON")
        self.assertEqual(proton.kind, "text")
        self.assertEqual(proton.default_value, "")
        self.assertEqual(proton.choices, ())
        self.assertFalse(proton.rewarms_pipelines)
        defined = SettingDef("PROTON", "Proton", "", "", (), "")
        self.assertEqual(sum(item.key == "PROTON" for item in build_display_settings([defined])), 1)

    def test_weather_setting(self) -> None:
        defs = parse_defaults((REPO_ROOT / "run.conf.default").read_text(encoding="utf-8"))
        weather = next(item for item in build_display_settings(defs) if item.key == "VICTORY_WEATHER")
        self.assertEqual(weather.default_value, "game")
        self.assertEqual(weather.choices, ("game", "fix", "varied"))
        self.assertEqual(weather.label_for("fix"), "Schedule Fix (seasons & story intact)")
        self.assertEqual(weather.label_for("varied"), "Varied (all weather types)")
        self.assertFalse(weather.rewarms_pipelines)

    def test_unknown_future_setting_falls_back_gracefully(self) -> None:
        future = SettingDef(
            name="VICTORY_BRAND_NEW_SWITCH",
            label="Brand new switch",
            group="Performance",
            help_text="Speeds up something new. Changes the shader cache key.",
            choices=("0", "1"),
            default="0",
        )
        display = build_display_settings([future])
        self.assertEqual(len(display), 2)
        self.assertEqual(display[0].title, "Brand new switch")
        self.assertEqual(display[0].group, "Performance & Memory")
        self.assertTrue(display[0].rewarms_pipelines)
        self.assertEqual(display[0].label_for("1"), "On (1)")


if __name__ == "__main__":
    unittest.main()

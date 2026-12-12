"""Unit tests for hardware detection and opt-in hardware-tailored recommendations."""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

from victory_launcher.core.hardware import (
    DrmCardInfo,
    GpuArch,
    GpuVendor,
    RebarStatus,
    build_hardware_profile,
)
from victory_launcher.core.recommendations import (
    RECOMMENDATION_REVISION,
    evaluate_hardware_prompt,
    generate_recommendations,
    is_compact_vram_gpu,
    needs_ui_plane_for_scaling,
    render_scale_exceeds_4k_budget,
)
from victory_launcher.core.run_conf import RunConfDocument

_CPU_7800X3D = "\n\n".join(
    f"processor\t: {i}\nmodel name\t: AMD Ryzen 7 7800X3D 8-Core Processor\nphysical id\t: 0\ncore id\t\t: {i % 8}\ncpu cores\t: 8"
    for i in range(16)
)
_CPU_5800X3D = "\n\n".join(
    f"processor\t: {i}\nmodel name\t: AMD Ryzen 7 5800X3D 8-Core Processor\nphysical id\t: 0\ncore id\t\t: {i % 8}\ncpu cores\t: 8"
    for i in range(16)
)
_CPU_7950X3D = "\n\n".join(
    f"processor\t: {i}\nmodel name\t: AMD Ryzen 9 7950X3D 16-Core Processor\nphysical id\t: 0\ncore id\t\t: {i % 16}\ncpu cores\t: 16"
    for i in range(32)
)
_CPU_9600X = "\n\n".join(
    f"processor\t: {i}\nmodel name\t: AMD Ryzen 5 9600X 6-Core Processor\nphysical id\t: 0\ncore id\t\t: {i % 6}\ncpu cores\t: 6"
    for i in range(12)
)

_VULKAN_7900XT = """
GPU0:
    vendorID           = 0x1002
    deviceID           = 0x744c
    deviceName         = AMD Radeon RX 7900 XT (RADV NAVI31)
GPU1:
    vendorID           = 0x10005
    deviceID           = 0x0000
    deviceName         = llvmpipe (LLVM 23.1.5, 256 bits)
"""


class HardwareAndRecommendationTests(unittest.TestCase):
    def test_prefers_discrete_7900xt_over_raphael_igpu_and_detects_rebar(self) -> None:
        cards = [
            DrmCardInfo(
                card_name="card0",
                vendor_id="0x1002",
                device_id="0x164e",
                vram_total_bytes=512 * 1024**2,
                vis_vram_total_bytes=512 * 1024**2,
            ),
            DrmCardInfo(
                card_name="card1",
                vendor_id="0x1002",
                device_id="0x744c",
                vram_total_bytes=21458059264,
                vis_vram_total_bytes=21458059264,
                boot_vga=True,
            ),
        ]
        profile = build_hardware_profile(
            cards=cards,
            connected_modes=["2560x1440"],
            cpuinfo_text=_CPU_7800X3D,
            meminfo_text="MemTotal:       31917772 kB\n",
            vulkaninfo_text=_VULKAN_7900XT,
        )
        self.assertEqual(profile.gpu.vendor, GpuVendor.AMD)
        self.assertEqual(profile.gpu.arch, GpuArch.RDNA3)
        self.assertEqual(profile.gpu.model, "AMD Radeon RX 7900 XT")
        self.assertEqual(profile.gpu.rebar, RebarStatus.ENABLED)
        self.assertFalse(profile.gpu.is_integrated)
        self.assertTrue(profile.cpu.is_x3d)
        self.assertFalse(profile.cpu.is_5800x3d)
        self.assertEqual(profile.display_resolution, "2560x1440")

        plan = generate_recommendations(profile)
        rec_map = {r.key: r.recommended for r in plan.recommendations}
        self.assertEqual(rec_map["CONSOLE"], "series-x")
        self.assertEqual(rec_map["VICTORY_PRESET"], "ultra")
        self.assertEqual(rec_map["VICTORY_OUTPUT"], "2560x1440")
        self.assertEqual(rec_map["VICTORY_FSR"], "balanced")
        self.assertEqual(rec_map["VICTORY_UI_PLANE"], "3840x2160")
        self.assertEqual(rec_map["VICTORY_BVH_BUILDER"], "1")
        # 7800X3D + RDNA 3 benefits from cross-queue join, so it should NOT be forced off.
        self.assertNotIn("VICTORY_CROSS_QUEUE_JOIN", rec_map)
        self.assertNotIn("VICTORY_STAGING_LINGER_MB", rec_map)

    def test_5800x3d_and_16gb_ram_and_rdna4_recommendations(self) -> None:
        cards = [
            DrmCardInfo(
                card_name="card1",
                vendor_id="0x1002",
                device_id="0x7550",
                vram_total_bytes=16 * 1024**3,
                vis_vram_total_bytes=256 * 1024**2,  # ReBAR OFF!
            )
        ]
        profile = build_hardware_profile(
            cards=cards,
            connected_modes=["3440x1440"],
            cpuinfo_text=_CPU_5800X3D,
            meminfo_text="MemTotal:       16384000 kB\n",
        )
        self.assertEqual(profile.gpu.arch, GpuArch.RDNA4)
        self.assertEqual(profile.gpu.rebar, RebarStatus.DISABLED)
        self.assertTrue(profile.cpu.is_5800x3d)

        plan = generate_recommendations(profile)
        rec_map = {r.key: r.recommended for r in plan.recommendations}
        self.assertEqual(rec_map["VICTORY_CROSS_QUEUE_JOIN"], "0")
        self.assertEqual(rec_map["VICTORY_STAGING_LINGER_MB"], "0")
        self.assertEqual(rec_map["VICTORY_TILE_HEAP_MB"], "3977")
        self.assertEqual(rec_map["KEEP_FREE"], "2048")
        self.assertEqual(rec_map["VICTORY_OUTPUT"], "2560x1440")
        advisory_titles = [a.title for a in plan.advisories]
        self.assertTrue(any("Resizable BAR" in t for t in advisory_titles))
        self.assertTrue(any("RDNA 4" in t for t in advisory_titles))
        self.assertTrue(any("Low system RAM" in t for t in advisory_titles))

    def test_8gb_gpu_and_dual_ccd_x3d_and_opt_in_diff(self) -> None:
        cards = [
            DrmCardInfo(
                card_name="card1",
                vendor_id="0x1002",
                device_id="0x7480",
                vram_total_bytes=8 * 1024**3,
                vis_vram_total_bytes=8 * 1024**3,
            )
        ]
        profile = build_hardware_profile(
            cards=cards,
            connected_modes=["1920x1080"],
            cpuinfo_text=_CPU_7950X3D,
            meminfo_text="MemTotal:       32768000 kB\n",
        )
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            (repo / "run.conf.default").write_text("", encoding="utf-8")
            (repo / "run.conf").write_text("CONSOLE=series-s\nVICTORY_BVH_BUILDER=0\n", encoding="utf-8")
            doc = RunConfDocument.load(repo)
            plan = generate_recommendations(profile, doc)
            rec_map = {r.key: r.recommended for r in plan.recommendations}
            self.assertEqual(rec_map["CONSOLE"], "series-s")
            self.assertEqual(rec_map["VICTORY_MIP_DROP"], "1")
            self.assertEqual(rec_map["VICTORY_CORES"], "fast")
            self.assertEqual(rec_map["VICTORY_TITLE_VRAM_MB"], "1024")
            self.assertEqual(rec_map["VICTORY_TEXTURE_ROOM_PERCENT"], "80")
            self.assertEqual(rec_map["VICTORY_TEXTURE_ROOM_CAP_PERCENT"], "86")
            self.assertEqual(rec_map["VICTORY_TEXTURE_KEEP"], "line")
            self.assertNotIn("VICTORY_FIDELITYFX_FRAMEGEN", rec_map)
            self.assertNotIn("VICTORY_POOL_MOVE", rec_map)
            self.assertTrue(plan.is_compact_vram)
            self.assertTrue(is_compact_vram_gpu(profile.gpu))
            self.assertTrue(
                any(a.severity == "warning" and "8 GB VRAM" in a.title for a in plan.advisories)
            )
            # Already matching entries are excluded from actionable_changes.
            actionable_keys = {r.key for r in plan.actionable_changes}
            self.assertNotIn("CONSOLE", actionable_keys)
            self.assertNotIn("VICTORY_BVH_BUILDER", actionable_keys)
            self.assertIn("VICTORY_MIP_DROP", actionable_keys)
            self.assertIn("VICTORY_TITLE_VRAM_MB", actionable_keys)
            self.assertIn("VICTORY_TEXTURE_ROOM_PERCENT", actionable_keys)
            self.assertIn("VICTORY_TEXTURE_ROOM_CAP_PERCENT", actionable_keys)
            self.assertIn("VICTORY_TEXTURE_KEEP", actionable_keys)
            # Generating recommendations never writes run.conf.
            self.assertEqual(
                (repo / "run.conf").read_text(encoding="utf-8"),
                "CONSOLE=series-s\nVICTORY_BVH_BUILDER=0\n",
            )

    def test_8gb_gpu_disables_active_framegen_and_restores_pool_move(self) -> None:
        cards = [
            DrmCardInfo(
                card_name="card1",
                vendor_id="0x1002",
                device_id="0x73ff",  # RX 6600 8 GB
                vram_total_bytes=8176 * 1024**2,
                vis_vram_total_bytes=8176 * 1024**2,
            )
        ]
        profile = build_hardware_profile(
            cards=cards,
            connected_modes=["1920x1080"],
            cpuinfo_text=_CPU_7800X3D,
            meminfo_text="MemTotal:       32768000 kB\n",
        )
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            (repo / "run.conf.default").write_text("", encoding="utf-8")
            (repo / "run.conf").write_text(
                "CONSOLE=series-x\nVICTORY_FIDELITYFX_FRAMEGEN=1\nVICTORY_POOL_MOVE=0\nVICTORY_RENDER_SCALE=0.75\n",
                encoding="utf-8",
            )
            doc = RunConfDocument.load(repo)
            plan = generate_recommendations(profile, doc)
            rec_map = {r.key: r.recommended for r in plan.recommendations}
            self.assertEqual(rec_map["CONSOLE"], "series-s")
            self.assertEqual(rec_map["VICTORY_FIDELITYFX_FRAMEGEN"], "0")
            self.assertEqual(rec_map["VICTORY_POOL_MOVE"], "1")
            self.assertEqual(rec_map["VICTORY_RENDER_SCALE"], "")
            self.assertEqual(rec_map["VICTORY_TITLE_VRAM_MB"], "1024")
            # Must not touch VICTORY_HW_RT (which would trigger a 10-min shader/pipeline re-warm).
            self.assertNotIn("VICTORY_HW_RT", rec_map)
            # Applying the bundle unsets VICTORY_RENDER_SCALE and leaves zero actionable changes.
            self.assertTrue(doc.save_changes(plan.to_edits()))
            reloaded = RunConfDocument.load(repo)
            self.assertNotIn("VICTORY_RENDER_SCALE", reloaded.explicit)
            self.assertEqual(generate_recommendations(profile, reloaded).actionable_changes, [])

    def test_8gb_prompt_and_existing_user_upgrade_flagging(self) -> None:
        cards_8gb = [
            DrmCardInfo(
                card_name="card1",
                vendor_id="0x1002",
                device_id="0x7480",
                vram_total_bytes=8176 * 1024**2,
                vis_vram_total_bytes=8176 * 1024**2,
            )
        ]
        profile_8gb = build_hardware_profile(
            cards=cards_8gb,
            connected_modes=["1920x1080"],
            cpuinfo_text=_CPU_9600X,
            meminfo_text="MemTotal:       32768000 kB\n",
        )
        plan_8gb = generate_recommendations(profile_8gb)

        # 1. Fresh 8 GB user gets banner + one-time auto-prompt dialog.
        fresh = evaluate_hardware_prompt(
            plan_8gb,
            has_repo=True,
            declined_signature="",
            declined_revision=0,
            acknowledged_low_vram_revision=0,
            previous_launcher_version="",
            current_launcher_version="0.3.1",
            had_existing_config=False,
            has_existing_run_conf=False,
        )
        self.assertTrue(fresh.show_banner)
        self.assertTrue(fresh.auto_prompt_dialog)
        self.assertFalse(fresh.is_upgrade_notice)
        self.assertIn("8 GB", fresh.banner_title)
        self.assertEqual(fresh.banner_button_label, "Apply 8 GB Profile")

        # 2. Existing 8 GB user updating from 0.3.0 who previously declined (rev 0):
        #    stale decline is superseded once and flagged as an updated 8 GB profile.
        upgraded = evaluate_hardware_prompt(
            plan_8gb,
            has_repo=True,
            declined_signature=profile_8gb.signature,
            declined_revision=0,
            acknowledged_low_vram_revision=0,
            previous_launcher_version="0.3.0",
            current_launcher_version="0.3.1",
            had_existing_config=True,
            has_existing_run_conf=True,
        )
        self.assertTrue(upgraded.show_banner)
        self.assertTrue(upgraded.auto_prompt_dialog)
        self.assertFalse(upgraded.is_declined)
        self.assertTrue(upgraded.is_upgrade_notice)
        self.assertIn("Updated", upgraded.banner_title)
        self.assertEqual(upgraded.banner_button_label, "Review 8 GB Profile")

        # 3. After closing the one-time dialog without applying/declining:
        #    no repeat popup, but the banner remains visible until Apply or Decline.
        ack_only = evaluate_hardware_prompt(
            plan_8gb,
            has_repo=True,
            declined_signature="",
            declined_revision=0,
            acknowledged_low_vram_revision=RECOMMENDATION_REVISION,
            previous_launcher_version="0.3.1",
            current_launcher_version="0.3.1",
            had_existing_config=True,
            has_existing_run_conf=True,
        )
        self.assertTrue(ack_only.show_banner)
        self.assertFalse(ack_only.auto_prompt_dialog)

        # 4. After explicitly declining the current revision: neither banner nor dialog shows.
        declined_cur = evaluate_hardware_prompt(
            plan_8gb,
            has_repo=True,
            declined_signature=profile_8gb.signature,
            declined_revision=RECOMMENDATION_REVISION,
            acknowledged_low_vram_revision=RECOMMENDATION_REVISION,
            previous_launcher_version="0.3.1",
            current_launcher_version="0.3.1",
            had_existing_config=True,
            has_existing_run_conf=True,
        )
        self.assertFalse(declined_cur.show_banner)
        self.assertFalse(declined_cur.auto_prompt_dialog)
        self.assertTrue(declined_cur.is_declined)

        # 5. Existing 8 GB user whose run.conf already matches every recommended key: silent.
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            (repo / "run.conf.default").write_text("", encoding="utf-8")
            (repo / "run.conf").write_text(
                "".join(f"{r.key}={r.recommended}\n" for r in plan_8gb.recommendations),
                encoding="utf-8",
            )
            matched_doc = RunConfDocument.load(repo)
            matched_plan = generate_recommendations(profile_8gb, matched_doc)
            self.assertEqual(matched_plan.actionable_changes, [])
            matched = evaluate_hardware_prompt(
                matched_plan,
                has_repo=True,
                declined_signature="",
                declined_revision=0,
                acknowledged_low_vram_revision=0,
                previous_launcher_version="0.3.0",
                current_launcher_version="0.3.1",
                had_existing_config=True,
                has_existing_run_conf=True,
            )
            self.assertFalse(matched.show_banner)
            self.assertFalse(matched.auto_prompt_dialog)

        # 6. High-VRAM (20 GB) GPU never auto-prompts and honors legacy decline.
        cards_20gb = [
            DrmCardInfo(
                card_name="card1",
                vendor_id="0x1002",
                device_id="0x744c",
                vram_total_bytes=21458059264,
                vis_vram_total_bytes=21458059264,
            )
        ]
        profile_20gb = build_hardware_profile(
            cards=cards_20gb,
            connected_modes=["2560x1440"],
            cpuinfo_text=_CPU_7800X3D,
            meminfo_text="MemTotal:       32768000 kB\n",
        )
        plan_20gb = generate_recommendations(profile_20gb)
        self.assertFalse(plan_20gb.is_compact_vram)
        hi_fresh = evaluate_hardware_prompt(
            plan_20gb,
            has_repo=True,
            declined_signature="",
            declined_revision=0,
            acknowledged_low_vram_revision=0,
        )
        self.assertTrue(hi_fresh.show_banner)
        self.assertFalse(hi_fresh.auto_prompt_dialog)
        hi_declined = evaluate_hardware_prompt(
            plan_20gb,
            has_repo=True,
            declined_signature=profile_20gb.signature,
            declined_revision=0,
            acknowledged_low_vram_revision=0,
        )
        self.assertFalse(hi_declined.show_banner)
        self.assertFalse(hi_declined.auto_prompt_dialog)
        self.assertTrue(hi_declined.is_declined)

    def test_nvidia_gpu_emits_error_advisory(self) -> None:
        cards = [
            DrmCardInfo(
                card_name="card0",
                vendor_id="0x10de",
                device_id="0x2684",
                vram_total_bytes=24 * 1024**3,
                vis_vram_total_bytes=24 * 1024**3,
            )
        ]
        profile = build_hardware_profile(
            cards=cards,
            connected_modes=["2560x1440"],
            cpuinfo_text=_CPU_7800X3D,
            meminfo_text="MemTotal:       32768000 kB\n",
            lspci_text="01:00.0 VGA compatible controller [0300]: NVIDIA Corporation AD102 [GeForce RTX 4090] [10de:2684]\n",
        )
        self.assertEqual(profile.gpu.vendor, GpuVendor.NVIDIA)
        plan = generate_recommendations(profile)
        self.assertTrue(any(a.severity == "error" and "NVIDIA" in a.title for a in plan.advisories))

    def test_4k_display_does_not_recommend_ui_plane_and_scaling_helper(self) -> None:
        cards = [
            DrmCardInfo(
                card_name="card1",
                vendor_id="0x1002",
                device_id="0x744c",
                vram_total_bytes=21458059264,
                vis_vram_total_bytes=21458059264,
                boot_vga=True,
            )
        ]
        profile_4k = build_hardware_profile(
            cards=cards,
            connected_modes=["3840x2160"],
            cpuinfo_text=_CPU_7800X3D,
            meminfo_text="MemTotal:       31917772 kB\n",
            vulkaninfo_text=_VULKAN_7900XT,
        )
        plan_4k = generate_recommendations(profile_4k)
        rec_map_4k = {r.key: r.recommended for r in plan_4k.recommendations}
        self.assertEqual(rec_map_4k["VICTORY_OUTPUT"], "3840x2160")
        self.assertEqual(rec_map_4k["VICTORY_PRESET"], "high")
        self.assertEqual(rec_map_4k["VICTORY_BVH_BUILDER"], "0")
        self.assertNotIn("VICTORY_UI_PLANE", rec_map_4k)

        # Below 4K without explicit 3840x2160 needs the separate HUD plane.
        self.assertFalse(needs_ui_plane_for_scaling(output="2560x1440", console="series-x", fsr="", ui_plane=None))
        self.assertFalse(needs_ui_plane_for_scaling(output="2560x1440", console="series-x", fsr="quality", ui_plane=None))
        self.assertTrue(needs_ui_plane_for_scaling(output="2560x1440", console="series-x", fsr="quality", ui_plane="0"))
        self.assertTrue(needs_ui_plane_for_scaling(output="2560x1440", console="series-x", fsr="quality", ui_plane="2560x1440"))
        self.assertTrue(needs_ui_plane_for_scaling(output="1920x1080", console="series-x", fsr="quality", ui_plane=None))
        self.assertTrue(needs_ui_plane_for_scaling(output="1280x720", console="series-x", fsr="", ui_plane=None))
        self.assertTrue(needs_ui_plane_for_scaling(output="1920x1080", console="series-x", fsr="", ui_plane="0"))
        # Already set to 3840x2160, or native 4K output, or 1080p without FSR on Series X -> no warning.
        self.assertFalse(needs_ui_plane_for_scaling(output="2560x1440", console="series-x", fsr="quality", ui_plane="3840x2160"))
        self.assertFalse(needs_ui_plane_for_scaling(output="3840x2160", console="series-x", fsr="quality", ui_plane=None))
        self.assertFalse(needs_ui_plane_for_scaling(output="1920x1080", console="series-x", fsr="", ui_plane=None))

    def test_render_scale_4k_budget_warning(self) -> None:
        # 4K + Series X + scale > 0.67 triggers the banner warning (#1017).
        for output in ("3840x2160", "3840X2160", "native"):
            for scale in ("0.75", "0.85", "1.0"):
                self.assertTrue(
                    render_scale_exceeds_4k_budget(output=output, console="series-x", render_scale=scale)
                )
                self.assertTrue(
                    render_scale_exceeds_4k_budget(output=output, console=None, render_scale=scale)
                )
            for safe in (None, "", "0.5", "0.67", "1.5", "bad"):
                self.assertFalse(
                    render_scale_exceeds_4k_budget(output=output, console="series-x", render_scale=safe)
                )
        # 1440p and below allow native 1.0 cleanly; Series S is handled separately.
        for output in (None, "", "2560x1440", "1920x1080", "1280x720"):
            self.assertFalse(
                render_scale_exceeds_4k_budget(output=output, console="series-x", render_scale="1.0")
            )
        self.assertFalse(
            render_scale_exceeds_4k_budget(output="3840x2160", console="series-s", render_scale="1.0")
        )

    def test_six_core_cpu_recommends_cross_queue_join_off(self) -> None:
        cards = [
            DrmCardInfo(
                card_name="card1",
                vendor_id="0x1002",
                device_id="0x744c",
                vram_total_bytes=21458059264,
                vis_vram_total_bytes=21458059264,
                boot_vga=True,
            )
        ]
        profile = build_hardware_profile(
            cards=cards,
            connected_modes=["2560x1440"],
            cpuinfo_text=_CPU_9600X,
            meminfo_text="MemTotal:       31917772 kB\n",
            vulkaninfo_text=_VULKAN_7900XT,
        )
        self.assertEqual(profile.cpu.physical_cores, 6)
        self.assertEqual(profile.cpu.logical_threads, 12)
        self.assertFalse(profile.cpu.is_5800x3d)

        plan = generate_recommendations(profile)
        rec_map = {r.key: r.recommended for r in plan.recommendations}
        self.assertEqual(rec_map["VICTORY_CROSS_QUEUE_JOIN"], "0")
        self.assertTrue(
            any("6-core CPU" in a.title and "VICTORY_CROSS_QUEUE_JOIN=0" in a.detail for a in plan.advisories)
        )

        # Missing /proc/cpuinfo (0 physical cores) must not falsely force cross-queue join off.
        unknown_cpu_profile = build_hardware_profile(
            cards=cards,
            connected_modes=["2560x1440"],
            cpuinfo_text="",
            meminfo_text="MemTotal:       31917772 kB\n",
            vulkaninfo_text=_VULKAN_7900XT,
        )
        self.assertEqual(unknown_cpu_profile.cpu.physical_cores, 0)
        unknown_plan = generate_recommendations(unknown_cpu_profile)
        unknown_rec_map = {r.key: r.recommended for r in unknown_plan.recommendations}
        self.assertNotIn("VICTORY_CROSS_QUEUE_JOIN", unknown_rec_map)


if __name__ == "__main__":
    unittest.main()

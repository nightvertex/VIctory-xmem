"""Unit tests for pure benchmark configuration, command generation, and telemetry parsing."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from victory_launcher.core.benchmark import (
    BenchmarkConfig,
    BenchmarkProfile,
    FrameSample,
    GpuSample,
    build_benchmark_command,
    compute_ols_at_6500_draws,
    compute_run_delta,
    describe_benchmark_command,
    discover_benchmark_runs,
    find_primary_drm_device,
    format_markdown_summary,
    load_launcher_telemetry,
    parse_bench_dir_line,
    parse_bench_phase,
    parse_benchmark_run,
    parse_stats_frame_line,
    read_live_gpu_sample,
    save_launcher_telemetry,
    summarize_my_config,
)
from victory_launcher.core.launcher_config import LauncherConfig
from victory_launcher.core.run_conf import RunConfDocument


class BenchmarkCoreTests(unittest.TestCase):
    def test_build_benchmark_commands_for_all_profiles(self) -> None:
        repo = Path("/tmp/fake-repo")

        # My Config profile uses BENCH_USE_CONF=1 and never sets BENCH_PROFILE=buildwatch.
        cfg_mine = BenchmarkConfig(
            profile=BenchmarkProfile.MY_CONFIG,
            ray_tracing=True,
            route="downtown",
            minutes=6,
            ground_wait_s=60,
        )
        cmd_mine = build_benchmark_command(repo, cfg_mine)
        self.assertIn("VICTORY_BENCH=rt", cmd_mine.argv)
        self.assertIn("VICTORY_BENCH_MINUTES=6", cmd_mine.argv)
        self.assertIn("VICTORY_BENCH_ROUTE=downtown", cmd_mine.argv)
        self.assertIn("BENCH_USE_CONF=1", cmd_mine.argv)
        self.assertIn("BENCH_NO_RESTART=1", cmd_mine.argv)
        self.assertNotIn("BENCH_PROFILE=buildwatch", cmd_mine.argv)
        self.assertNotIn("VICTORY_BENCH_GROUND_WAIT=60", cmd_mine.argv)
        preview = describe_benchmark_command(cmd_mine)
        self.assertTrue(preview.startswith("./run.sh play "))
        self.assertIn("BENCH_USE_CONF=1", preview)

        # BuildWatch 1440p profile uses BENCH_PROFILE=buildwatch, RT off, custom ground wait.
        cfg_bw = BenchmarkConfig(
            profile=BenchmarkProfile.BUILDWATCH,
            ray_tracing=False,
            route="downtown",
            minutes=6,
            ground_wait_s=120,
        )
        cmd_bw = build_benchmark_command(repo, cfg_bw, run_stale=True)
        self.assertIn("VICTORY_BENCH=nort", cmd_bw.argv)
        self.assertIn("BENCH_PROFILE=buildwatch", cmd_bw.argv)
        self.assertIn("VICTORY_BENCH_GROUND_WAIT=120", cmd_bw.argv)
        self.assertNotIn("BENCH_USE_CONF=1", cmd_bw.argv)
        self.assertEqual(cmd_bw.env.get("RUN_STALE"), "1")
        self.assertTrue(describe_benchmark_command(cmd_bw).startswith("RUN_STALE=1 "))

        # PortWatch 4K free-roam omits route and both profile overrides.
        cfg_pw = BenchmarkConfig(
            profile=BenchmarkProfile.PORTWATCH,
            ray_tracing=True,
            route="",
            minutes=5,
            use_gamescope=True,
        )
        cmd_pw = build_benchmark_command(repo, cfg_pw, wrapper=("gamescope", "-f", "--"))
        self.assertEqual(cmd_pw.argv[:3], ("gamescope", "-f", "--"))
        self.assertNotIn("BENCH_USE_CONF=1", cmd_pw.argv)
        self.assertNotIn("BENCH_PROFILE=buildwatch", cmd_pw.argv)
        self.assertFalse(any(a.startswith("VICTORY_BENCH_ROUTE=") for a in cmd_pw.argv))

    def test_config_roundtrip_and_clamping(self) -> None:
        orig = BenchmarkConfig(
            profile=BenchmarkProfile.BUILDWATCH,
            ray_tracing=False,
            route="drive",
            minutes=10,
            ground_wait_s=150,
            use_gamescope=True,
        )
        self.assertEqual(BenchmarkConfig.from_mapping(orig.to_mapping()), orig)

        clamped = BenchmarkConfig.from_mapping(
            {
                "profile": "bogus",
                "route": "invalid",
                "minutes": 999,
                "ground_wait_s": 10,
                "ray_tracing": "0",
            }
        )
        self.assertEqual(clamped.profile, BenchmarkProfile.MY_CONFIG)
        self.assertEqual(clamped.route, "downtown")
        self.assertEqual(clamped.minutes, 240)
        self.assertEqual(clamped.ground_wait_s, 60)
        self.assertFalse(clamped.ray_tracing)

    def test_summarize_my_config_reflects_user_run_conf(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            (repo / "run.conf.default").write_text(
                "CONSOLE=series-x\nVICTORY_OUTPUT=2560x1440\nVICTORY_FSR=quality\n"
                "VICTORY_BVH_BUILDER=1\nVICTORY_HW_RT=1\nVICTORY_FRAME_INTERVAL_MS=0\n",
                encoding="utf-8",
            )
            (repo / "run.conf").write_text(
                "CONSOLE=series-x\nVICTORY_OUTPUT=3440x1440\nVICTORY_XESS=quality\n"
                "VICTORY_BVH_BUILDER=1\nVICTORY_HW_RT=1\nVICTORY_RT_TUNING=crisp-perf\n"
                "VICTORY_FIDELITYFX_FRAMEGEN=1\nVICTORY_FIDELITYFX_FRAMEGEN_DIRECT=1\n"
                "VICTORY_WAYLAND=1\nVICTORY_HDR=1\nVICTORY_FRAME_INTERVAL_MS=33\n",
                encoding="utf-8",
            )
            doc = RunConfDocument.load(repo)
            summary = summarize_my_config(doc)
            self.assertEqual(summary.resolution, "3440×1440")
            self.assertEqual(summary.upscaler, "XeSS Quality")
            self.assertTrue(summary.ray_tracing_on)
            self.assertIn("crisp-perf", summary.ray_tracing_label)
            self.assertTrue(summary.frame_gen_on)
            self.assertEqual(summary.frame_gen_label, "FG Direct")
            self.assertIn("Wayland", summary.display_tags)
            self.assertIn("HDR10", summary.display_tags)
            self.assertIn("33 ms", summary.fps_cap_note)

    def test_log_line_parsers_and_ols_regression(self) -> None:
        banner = (
            "Benchmark (ray tracing on, route downtown, BuildWatch 1440p): "
            "the game closes itself after 6 min of frames. "
            "Results: /tmp/repo/local/benchmark/20261211-200509-rt-buildwatch"
        )
        self.assertEqual(
            parse_bench_dir_line(banner),
            Path("/tmp/repo/local/benchmark/20261211-200509-rt-buildwatch"),
        )
        self.assertEqual(parse_bench_phase(banner), "Starting game…")
        self.assertEqual(
            parse_bench_phase("2026-12-11T19:05:31Z INFO victory_loader::bench_route: bench route: the route started"),
            "Running benchmark route…",
        )

        ansi_line = (
            "\x1b[2m2026-12-11T19:05:39.824971Z\x1b[0m  \x1b[32mINFO\x1b[0m "
            "\x1b[2mstats\x1b[0m\x1b[2m:\x1b[0m frame fps=48.50 frame_ms=20.62 preparing_ms=3.80 "
            "copy_ms=0.20 gpu_wait_ms=7.10 draws=6500.0 dropped=0.0"
        )
        parsed = parse_stats_frame_line(ansi_line)
        self.assertIsNotNone(parsed)
        assert parsed is not None
        ep, sample = parsed
        self.assertIsNotNone(ep)
        self.assertAlmostEqual(sample.fps, 48.50)
        self.assertAlmostEqual(sample.frame_ms, 20.62)
        self.assertAlmostEqual(sample.preparing_ms, 3.80)
        self.assertAlmostEqual(sample.gpu_wait_ms, 7.10)
        self.assertAlmostEqual(sample.draws, 6500.0)

        # Synthetic linear frame_ms = 12.0 + 0.0012 * draws -> at 6500 draws = 19.80 ms.
        synthetic = [
            FrameSample(elapsed_s=float(i * 5), fps=1000.0 / (12.0 + 0.0012 * d), frame_ms=12.0 + 0.0012 * d, draws=float(d))
            for i, d in enumerate((4500, 5500, 6500, 7500, 8500))
        ]
        ols = compute_ols_at_6500_draws(synthetic)
        self.assertIsNotNone(ols)
        assert ols is not None
        self.assertAlmostEqual(ols, 19.80, places=4)

    def test_discover_parse_telemetry_delta_and_markdown(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            r1 = repo / "local" / "benchmark" / "20261211-210123-rt-buildwatch"
            r2 = repo / "local" / "benchmark" / "20261211-195655-rt-conf"
            r1.mkdir(parents=True)
            r2.mkdir(parents=True)

            # Run 1: full BuildWatch JSON + launcher_telemetry.json + fake screenshot.
            (r1 / "buildwatch_benchmark.json").write_text(
                json.dumps(
                    {
                        "title": "VIctory-xmem – GTA VI 6-Minute Benchmark (RT on)",
                        "verdict": "Playable (30+ FPS Target Met)",
                        "specs": {
                            "consoleProfile": "Xbox Series X",
                            "gpu": "AMD Radeon RX 7900 XT (20 GB)",
                            "resolution": "2560 × 1440 output",
                            "upscaling": "FSR 4 Quality",
                            "frameGen": "Disabled",
                            "rayTracing": "On",
                        },
                        "performance": {
                            "targetFps": 30,
                            "bars": [
                                {"label": "Average", "value": 50.4},
                                {"label": "1% Low", "value": 33.1},
                                {"label": "0.1% Low", "value": 23.3},
                                {"label": "Min Equiv", "value": 12.2},
                            ],
                        },
                        "frameTime": {
                            "totalFrames": 16500,
                            "medianMs": 19.9,
                            "p90Ms": 24.1,
                            "p95Ms": 25.5,
                            "p99Ms": 30.2,
                            "over50Ms": 6,
                            "over100Ms": 0,
                            "longestMs": 81.9,
                        },
                        "meta": {
                            "profile": "buildwatch",
                            "valid": True,
                            "warnings": [],
                            "route": "downtown",
                            "routeStatus": "ran",
                            "peakVramGb": 15.3,
                            "peakRamGb": 4.2,
                            "lowestFps": 36.1,
                            "highestFps": 71.2,
                            "version": "783e4686",
                        },
                        "vramGrowth": {
                            "budgetGb": 20,
                            "points": [
                                {"label": "Start", "gb": 13.5},
                                {"label": "End", "gb": 15.3},
                            ],
                        },
                    }
                ),
                encoding="utf-8",
            )
            (r1 / "screenshot.png").write_bytes(b"PNG")
            save_launcher_telemetry(
                r1,
                [
                    FrameSample(elapsed_s=35.0, fps=50.0, frame_ms=20.0, preparing_ms=3.5, gpu_wait_ms=6.8, draws=6000.0),
                    FrameSample(elapsed_s=40.0, fps=48.0, frame_ms=20.8, preparing_ms=3.7, gpu_wait_ms=7.0, draws=6500.0),
                    FrameSample(elapsed_s=45.0, fps=46.0, frame_ms=21.7, preparing_ms=3.9, gpu_wait_ms=7.2, draws=7000.0),
                    FrameSample(elapsed_s=50.0, fps=52.0, frame_ms=19.2, preparing_ms=3.4, gpu_wait_ms=6.5, draws=5500.0),
                ],
                [GpuSample(elapsed_s=35.0, gpu_busy_pct=96.0, power_w=215.0, vram_used_gb=14.8)],
            )
            loaded = load_launcher_telemetry(r1)
            self.assertIsNotNone(loaded)
            assert loaded is not None
            self.assertEqual(len(loaded[0]), 4)
            self.assertEqual(len(loaded[1]), 1)

            # Run 2: legacy bench_stats.txt only (no JSON).
            (r2 / "bench_stats.txt").write_text(
                "width=2560\nheight=1440\nroute=downtown\nseconds=330\nframes=15900\n"
                "average=48.2\nlow_1pct=31.9\nlow_01pct=22.0\nmin_equiv=11.0\n"
                "median_ms=20.5\np90_ms=25.0\np95_ms=26.3\np99_ms=31.3\nlongest_ms=91.0\n"
                "over_50ms=9\nover_100ms=0\nvram_gb=15.9\nram_gb=4.4\n"
                "vram_points=13.9,14.8,15.2,15.5,15.8,15.9\n",
                encoding="utf-8",
            )

            runs = discover_benchmark_runs(repo)
            self.assertEqual(len(runs), 2)
            self.assertEqual(runs[0].run_id, "20261211-210123-rt-buildwatch")
            self.assertEqual(runs[0].profile, BenchmarkProfile.BUILDWATCH)
            self.assertIsNotNone(runs[0].screenshot_path)
            self.assertIsNotNone(runs[0].ols_6500_ms)
            self.assertAlmostEqual(runs[0].vram_delta_gb or 0.0, 1.8)

            self.assertEqual(runs[1].profile, BenchmarkProfile.MY_CONFIG)
            self.assertAlmostEqual(runs[1].avg_fps, 48.2)
            self.assertEqual(len(runs[1].vram_points), 6)

            delta = compute_run_delta(runs[0], runs[1])
            self.assertAlmostEqual(delta.avg_fps_delta, 2.2, places=3)
            self.assertAlmostEqual(delta.median_ms_delta, -0.6, places=3)
            self.assertAlmostEqual(delta.peak_vram_delta, -0.6, places=3)

            md = format_markdown_summary(runs[0], compare=runs[1])
            self.assertIn("50.4", md)
            self.assertIn("+2.2 FPS", md)
            self.assertIn("OLS @ 6.5k", md)

    def test_sysfs_gpu_reader_handles_synthetic_drm_tree(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            drm = Path(tmp)
            # Integrated small VRAM GPU (card0) vs discrete 20 GB AMD GPU (card1).
            c0 = drm / "card0" / "device"
            c0.mkdir(parents=True)
            (c0 / "vendor").write_text("0x1002\n", encoding="utf-8")
            (c0 / "mem_info_vram_total").write_text(str(512 * 1024**2), encoding="utf-8")

            c1 = drm / "card1" / "device"
            hw = c1 / "hwmon" / "hwmon0"
            hw.mkdir(parents=True)
            (c1 / "vendor").write_text("0x1002\n", encoding="utf-8")
            (c1 / "gpu_busy_percent").write_text("78\n", encoding="utf-8")
            (c1 / "mem_busy_percent").write_text("64\n", encoding="utf-8")
            (c1 / "mem_info_vram_used").write_text(str(15 * 1024**3), encoding="utf-8")
            (c1 / "mem_info_vram_total").write_text(str(20 * 1024**3), encoding="utf-8")
            (hw / "power1_average").write_text("218000000\n", encoding="utf-8")
            (hw / "temp2_input").write_text("74000\n", encoding="utf-8")
            (hw / "freq1_input").write_text("2450000000\n", encoding="utf-8")
            (hw / "freq2_input").write_text("1249000000\n", encoding="utf-8")

            picked = find_primary_drm_device(drm)
            self.assertEqual(picked, c1)
            sample = read_live_gpu_sample(picked, elapsed_s=12.5)
            self.assertIsNotNone(sample)
            assert sample is not None
            self.assertAlmostEqual(sample.elapsed_s, 12.5)
            self.assertAlmostEqual(sample.gpu_busy_pct or 0.0, 78.0)
            self.assertAlmostEqual(sample.vram_used_gb or 0.0, 15.0)
            self.assertAlmostEqual(sample.vram_total_gb or 0.0, 20.0)
            self.assertAlmostEqual(sample.power_w or 0.0, 218.0)
            self.assertAlmostEqual(sample.temp_c or 0.0, 74.0)
            self.assertAlmostEqual(sample.sclk_mhz or 0.0, 2450.0)

    def test_parse_bench_dir_and_phases(self) -> None:
        banner = (
            "Benchmark (RT on, BuildWatch 1440p — 2560x1440 FSR 4 Quality, Series X, 6 min, route: downtown). "
            "Results: /tmp/repo/local/benchmark/20261211-210123-rt-buildwatch\n"
        )
        self.assertEqual(
            parse_bench_dir_line(banner),
            Path("/tmp/repo/local/benchmark/20261211-210123-rt-buildwatch"),
        )
        self.assertEqual(parse_bench_phase(banner), "Starting game…")
        self.assertEqual(
            parse_bench_phase("2026-12-11T21:00:00Z INFO bench route: downtown: start (at 100.0, 200.0)"),
            "Running benchmark route…",
        )
        self.assertEqual(
            parse_bench_phase("2026-12-11T21:00:00Z INFO bench route: waiting for the ground to load"),
            "Streaming route ground…",
        )
        self.assertEqual(
            parse_bench_phase("Wrote buildwatch_benchmark.json"),
            "Writing benchmark report…",
        )

    def test_launcher_config_persists_benchmark_settings(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cfg_path = Path(tmp) / "launcher.json"
            cfg = LauncherConfig(
                benchmark=BenchmarkConfig(
                    profile=BenchmarkProfile.BUILDWATCH,
                    ray_tracing=False,
                    route="downtown",
                    minutes=6,
                    ground_wait_s=120,
                    use_gamescope=True,
                ).to_mapping()
            )
            cfg.save(cfg_path)
            reloaded = LauncherConfig.load(cfg_path)
            restored = BenchmarkConfig.from_mapping(reloaded.benchmark)
            self.assertEqual(restored.profile, BenchmarkProfile.BUILDWATCH)
            self.assertFalse(restored.ray_tracing)
            self.assertEqual(restored.route, "downtown")
            self.assertEqual(restored.minutes, 6)
            self.assertEqual(restored.ground_wait_s, 120)
            self.assertTrue(restored.use_gamescope)


if __name__ == "__main__":
    unittest.main()

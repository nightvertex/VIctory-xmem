"""Unit tests for the crash & diagnostic report."""

from __future__ import annotations

import datetime as dt
import tempfile
import unittest
import urllib.parse
from pathlib import Path

from victory_launcher.core.commands import HostCommand
from victory_launcher.core.diagnostics import (
    ISSUES_NEW_URL,
    MAX_ISSUE_URL,
    build_issue_url,
    collect_report,
    find_highlights,
    redact,
    report_filename,
    tail_file,
    write_report,
)


def fake_runner(cmd: HostCommand) -> tuple[int, str]:
    argv = cmd.argv
    if argv[0] == "uname":
        return 0, "Linux 7.3.5 x86_64 GNU/Linux\n"
    if argv[0] == "git" and "log" in argv:
        return 0, "abc1234 feat: something (2026-12-07T10:00:00+00:00)\n"
    if argv[0] == "git" and "rev-parse" in argv:
        return 0, "main\n"
    if argv[0] == "sh" and "journalctl" in argv[2]:
        if "--since" in argv[2]:
            assert argv[-1] == "2026-12-07 10:00:00"
            return 0, "2026-12-07T10:00:01 kernel: amdgpu 0000:03:00.0: amdgpu: GPU reset begin!\n"
        return 0, (
            "2026-12-07T01:00:00 kernel: amdgpu: old GPU reset\n"
            "2026-12-07T10:00:01 kernel: amdgpu 0000:03:00.0: amdgpu: GPU reset begin!\n"
        )
    if argv[0] == "vulkaninfo":
        return 127, "vulkaninfo: not found"
    return 0, ""


class DiagnosticsTests(unittest.TestCase):
    def test_redact_home_and_user(self) -> None:
        text = "/home/alice/Git/x and user alice wrote alice2 and malice"
        out = redact(text, home="/home/alice", user="alice")
        self.assertEqual(out, "~/Git/x and user <user> wrote alice2 and malice")

    def test_tail_starts_at_line(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "a.log"
            p.write_text("".join(f"line {i}\n" for i in range(1000)), encoding="utf-8")
            out = tail_file(p, 100)
            self.assertIn("left out", out.splitlines()[0])
            self.assertTrue(out.splitlines()[1].startswith("line "))
            self.assertTrue(out.endswith("line 999\n"))

    def test_highlights(self) -> None:
        lines = [
            "normal",
            "wine: Unhandled page fault on read access to 0000000000000010",
            "wine: Unhandled page fault on read access to 0000000000000020",
            "thread 'main' panicked at src/x.rs:1",
            "VK_ERROR_DEVICE_LOST",
        ]
        hl = find_highlights(lines)
        self.assertEqual(len(hl), 3)

    def test_gamescope_exit_prefers_specific_xio_error(self) -> None:
        from victory_launcher.core.diagnostics import DiagnosticReport

        error = 'XIO:  fatal IO error 110 (Connection timed out) on X server ":2"'
        exit_line = "=== VIctory Play (gamescope) exited with code 134 ==="
        report = DiagnosticReport(text="", highlights=find_highlights([error, exit_line]))
        query = urllib.parse.parse_qs(urllib.parse.urlparse(
            build_issue_url(report, filename="r.txt")
        ).query)
        self.assertIn(error, query["title"][0])
        self.assertIn(exit_line, query["body"][0])
        self.assertIn(error, query["body"][0])

    def test_gamescope_exit_only_remains_reportable(self) -> None:
        from victory_launcher.core.diagnostics import DiagnosticReport

        exit_line = "=== VIctory Play (gamescope) exited with code 134 ==="
        report = DiagnosticReport(text="", highlights=find_highlights([exit_line]))
        query = urllib.parse.parse_qs(urllib.parse.urlparse(
            build_issue_url(report, filename="r.txt")
        ).query)
        self.assertIn(exit_line, query["title"][0])
        self.assertIn(exit_line, query["body"][0])

    def test_drm_registration_is_not_a_crash(self) -> None:
        benign = "kernel: amdgpu: [drm] Registered 4 planes with drm panic"
        actual = "kernel: Kernel panic - not syncing: fatal exception"
        self.assertEqual(find_highlights([benign, actual]), [actual])

    def test_sysrq_help_is_not_a_crash(self) -> None:
        help_line = (
            "2026-12-09T16:40:18+00:00 host kernel: sysrq: HELP : "
            "loglevel(0-9) reboot(b) crash(c) memory-full-oom-kill(f) "
            "show-backtrace-all-active-cpus(l)"
        )
        crash = "VIctory: unhandled exception 0xc0000005 at ntdll.dll+0x3aae8"
        oom = "kernel: sysrq: Manual OOM execution; oom-kill: constraint=CONSTRAINT_NONE"
        self.assertEqual(find_highlights([crash, help_line]), [crash])
        self.assertEqual(find_highlights([help_line, oom]), [oom])

        from victory_launcher.core.diagnostics import DiagnosticReport

        report = DiagnosticReport(text=help_line, highlights=find_highlights([crash, help_line]))
        url = build_issue_url(report, filename="report.txt")
        query = urllib.parse.parse_qs(urllib.parse.urlparse(url).query)
        self.assertIn("ntdll.dll", query["title"][0])
        self.assertNotIn("sysrq: HELP", query["title"][0])

    def test_collect_report_end_to_end(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp) / "home" / "bob"
            repo = home / "VIctory-xmem"
            run_dir = repo / "local" / "run"
            run_dir.mkdir(parents=True)
            (repo / "run.conf").write_text(f"GAME={home}/games/dump\nVICTORY_FSR=quality\n", encoding="utf-8")
            play = run_dir / "play-20261207-100000.log"
            play.write_text("starting\nwine: Unhandled exception 0xc0000005\n", encoding="utf-8")
            (run_dir / "last.log").symlink_to(play)
            osr = Path(tmp) / "os-release"
            osr.write_text('PRETTY_NAME="Bazzite 45"\nID=bazzite\n', encoding="utf-8")

            report = collect_report(
                repo,
                runner=fake_runner,
                launcher_version="0.2.0",
                in_flatpak=True,
                hardware_summary=[("GPU", "AMD Radeon RX 7900 XT")],
                readiness_lines=["[ok] Build: fresh"],
                gamescope_command="gamescope -f -- ./run.sh play",
                live_log="=== Starting VIctory Play ===\n",
                os_release_paths=[osr],
                home=str(home),
                user="bob",
                now=dt.datetime(2026, 12, 7, 10, 0, tzinfo=dt.timezone.utc),
            )
            text = report.text
            self.assertNotIn(str(home), text)
            self.assertIn("GAME=~/games/dump", text)
            self.assertIn("Unhandled exception", text)
            self.assertIn("GPU reset", text)
            self.assertIn("old GPU reset", text)
            self.assertFalse(any("old GPU reset" in line for line in report.highlights))
            self.assertTrue(any("GPU reset begin" in line for line in report.highlights))
            self.assertIn("(exit 127)", text)
            self.assertIn("gamescope -f", text)
            self.assertEqual(report.summary["Distribution"], "Bazzite 45")
            self.assertEqual(report.summary["Commit"].split()[0], "abc1234")
            self.assertEqual(report.summary["GPU"], "AMD Radeon RX 7900 XT")

            name = report_filename(dt.datetime(2026, 12, 7, 10, 0, tzinfo=dt.timezone.utc))
            self.assertEqual(name, "xmem-diagnostic-20261207-100000.txt")
            path = write_report(report, repo / "local" / "diagnostics", name)
            self.assertEqual(path.read_text(encoding="utf-8"), text)

            url = build_issue_url(report, filename=name)
            self.assertTrue(url.startswith(ISSUES_NEW_URL + "?"))
            self.assertLessEqual(len(url), MAX_ISSUE_URL)
            query = urllib.parse.parse_qs(urllib.parse.urlparse(url).query)
            self.assertIn(name, query["body"][0])
            self.assertIn("AMD Radeon RX 7900 XT", query["body"][0])

    def test_proton_override_is_reported_without_running_wine(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            conf = repo / "run.conf"
            for config, expected in (
                ("", "Auto-detect"),
                ("#PROTON=/old\n", "Auto-detect"),
                ("USE_SYSTEM_WINE=1\n", "System Wine"),
                ("USE_SYSTEM_WINE=1\nPROTON='/home/bob/GE Proton'\n", "~/GE Proton"),
                ("PROTON=/old\nPROTON=\n", "Auto-detect"),
            ):
                with self.subTest(config=config):
                    conf.write_text(config, encoding="utf-8")
                    report = collect_report(repo, runner=fake_runner, launcher_version="test",
                        in_flatpak=False, os_release_paths=[], home="/home/bob", user="bob")
                    self.assertEqual(report.summary["Proton override"], expected)
                    self.assertIn(expected, report.text)
                    self.assertIn(expected, urllib.parse.unquote_plus(build_issue_url(report, filename="r.txt")))

    def test_no_play_log_does_not_attribute_old_kernel_errors(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            report = collect_report(
                Path(tmp), runner=fake_runner, launcher_version="test",
                in_flatpak=False, os_release_paths=[], home="", user="",
            )
            self.assertIn("old GPU reset", report.text)
            self.assertFalse(any("GPU reset" in line for line in report.highlights))

    def test_issue_title_prefers_specific_error_to_play_exit(self) -> None:
        from victory_launcher.core.diagnostics import DiagnosticReport

        exit_line = "=== VIctory Play exited with code 1 ==="
        error = "wine: Unhandled exception 0xc0000005"
        report = DiagnosticReport(text="", highlights=[error, exit_line])
        query = urllib.parse.parse_qs(urllib.parse.urlparse(
            build_issue_url(report, filename="r.txt")
        ).query)
        self.assertIn(error, query["title"][0])
        self.assertIn(exit_line, query["body"][0])
        self.assertIn(error, query["body"][0])

        report.highlights = [exit_line]
        query = urllib.parse.parse_qs(urllib.parse.urlparse(
            build_issue_url(report, filename="r.txt")
        ).query)
        self.assertIn(exit_line, query["title"][0])

    def test_issue_title_prefers_exception_and_watchdog_over_wine_exit(self) -> None:
        from victory_launcher.core.diagnostics import DiagnosticReport

        exc = "VIctory: unhandled exception 0x80000003 at victory-image-b99f876b74d4a77f.dll+0x31f50"
        wine_exit = "Wine exited with code 3 (client: ~/.local/share/Steam/GE-Proton11-17/files/bin/wine)"
        play_exit = "=== VIctory Play exited with code 3 ==="
        report = DiagnosticReport(text="", highlights=find_highlights([exc, wine_exit, play_exit]))
        query = urllib.parse.parse_qs(urllib.parse.urlparse(
            build_issue_url(report, filename="r.txt")
        ).query)
        # Keep the full +0x31f50 offset intact instead of cutting off at 80 chars or showing Wine exit.
        self.assertIn("+0x31f50", query["title"][0])
        self.assertNotIn("Wine exited with code", query["title"][0])
        self.assertIn(wine_exit, query["body"][0])

        # Watchdog & startup hang-watch lines are captured in highlights and surfaced over Wine exit.
        hang = "VIctory: hang watch: no first frame begun after 20 s (startup stall); every thread's stack:"
        wd_exc = "VIctory: unhandled exception 0xc0000005 at victory-image-b99f876b74d4a77f.dll+0x2215c35 (write 0x0: nothing mapped there)"
        wd_why = "  title hang watchdog: no frame heartbeat for 30 s; the cause is the thread that stopped, not this one"
        wd_wine = "Wine exited with code 5 (client: ~/.steam/Proton - Experimental/files/bin/wine)"
        wd_play = "=== VIctory Play exited with code 5 ==="
        wd_report = DiagnosticReport(
            text="",
            highlights=find_highlights([hang, wd_exc, wd_why, wd_wine, wd_play]),
        )
        self.assertTrue(any("startup stall" in line for line in wd_report.highlights))
        self.assertTrue(any("title hang watchdog:" in line for line in wd_report.highlights))
        wd_query = urllib.parse.parse_qs(urllib.parse.urlparse(
            build_issue_url(wd_report, filename="r.txt")
        ).query)
        self.assertIn("title hang watchdog: no frame heartbeat for 30 s", wd_query["title"][0])
        self.assertIn("+0x2215c35", wd_query["body"][0])

        # When only Wine exit + Play exit exist, Wine exit still wins over the Play wrapper.
        wine_only = DiagnosticReport(text="", highlights=find_highlights([wine_exit, play_exit]))
        wine_query = urllib.parse.parse_qs(urllib.parse.urlparse(
            build_issue_url(wine_only, filename="r.txt")
        ).query)
        self.assertIn("Wine exited with code 3", wine_query["title"][0])

    def test_gpu_recovery_title_preserves_nearby_fault(self) -> None:
        from victory_launcher.core.diagnostics import DiagnosticReport

        fault = "2026-12-11T00:56:03+00:00 host kernel: amdgpu 0000:03:00.0: [gfxhub] page fault (src_id:0 ring:24 vmid:5)"
        timeout = "2026-12-11T00:56:05+00:00 host kernel: amdgpu 0000:03:00.0: ring gfx_0.0.0 timeout"
        reset = "2026-12-11T00:56:05+00:00 host kernel: amdgpu 0000:03:00.0: Ring gfx_0.0.0 reset succeeded"
        lines = [fault, timeout, reset]
        report = DiagnosticReport(text="", highlights=find_highlights(lines))
        query = urllib.parse.parse_qs(urllib.parse.urlparse(
            build_issue_url(report, filename="r.txt")
        ).query)
        self.assertIn("[gfxhub] page fault", query["title"][0])
        self.assertNotIn("reset succeeded", query["title"][0])
        for line in lines:
            self.assertIn(line, query["body"][0])

    def test_gpu_recovery_title_ignores_old_or_other_adapter_fault(self) -> None:
        from victory_launcher.core.diagnostics import DiagnosticReport

        old = "2026-12-11T00:55:03+00:00 host kernel: amdgpu 0000:03:00.0: [gfxhub] page fault"
        other = "2026-12-11T00:56:04+00:00 host kernel: amdgpu 0000:04:00.0: [gfxhub] page fault"
        timeout = "2026-12-11T00:56:05+00:00 host kernel: amdgpu 0000:03:00.0: ring gfx_0.0.0 timeout"
        reset = "2026-12-11T00:56:05+00:00 host kernel: amdgpu 0000:03:00.0: Ring gfx_0.0.0 reset succeeded"
        report = DiagnosticReport(text="", highlights=[old, other, timeout, reset])
        query = urllib.parse.parse_qs(urllib.parse.urlparse(
            build_issue_url(report, filename="r.txt")
        ).query)
        self.assertIn("ring gfx_0.0.0 timeout", query["title"][0])
        self.assertNotIn("page fault", query["title"][0])
        report.highlights = [old, other, reset]
        query = urllib.parse.parse_qs(urllib.parse.urlparse(
            build_issue_url(report, filename="r.txt")
        ).query)
        self.assertIn("reset succeeded", query["title"][0])
        self.assertNotIn("page fault", query["title"][0])

    def test_gpu_recovery_title_uses_selected_last_duplicate_reset_index(self) -> None:
        from victory_launcher.core.diagnostics import DiagnosticReport

        fault = "2026-12-11T00:56:04+00:00 host kernel: amdgpu 0000:03:00.0: [gfxhub] page fault"
        reset = "2026-12-11T00:56:05+00:00 host kernel: amdgpu 0000:03:00.0: Ring gfx_0.0.0 reset succeeded"
        report = DiagnosticReport(text="", highlights=[reset, fault, reset])
        query = urllib.parse.parse_qs(urllib.parse.urlparse(
            build_issue_url(report, filename="r.txt")
        ).query)
        self.assertIn("[gfxhub] page fault", query["title"][0])
        self.assertNotIn("reset succeeded", query["title"][0])

    def test_issue_url_shrinks_to_fit(self) -> None:
        from victory_launcher.core.diagnostics import DiagnosticReport

        report = DiagnosticReport(text="", summary={"GPU": "x"}, highlights=["error: " + "y" * 390] * 60)
        url = build_issue_url(report, filename="r.txt")
        self.assertLessEqual(len(url), MAX_ISSUE_URL)

    def test_issue_url_preserves_attachment_when_summary_is_oversized(self) -> None:
        from victory_launcher.core.diagnostics import DiagnosticReport

        report = DiagnosticReport(text="", summary={"GPU": "ä" * MAX_ISSUE_URL})
        filename = "xmem-diagnostic-20261211-110000.txt"
        url = build_issue_url(report, filename=filename)
        self.assertLessEqual(len(url), MAX_ISSUE_URL)
        query = urllib.parse.parse_qs(urllib.parse.urlparse(url).query)
        self.assertIn(filename, query["body"][0])
        self.assertIn("### What happened", query["body"][0])
        self.assertIn("### Diagnostic report", query["body"][0])
        self.assertEqual(query["labels"], ["bug"])

    def test_issue_url_preserves_generic_prompt_for_oversized_filename(self) -> None:
        from victory_launcher.core.diagnostics import DiagnosticReport

        report = DiagnosticReport(text="", summary={"GPU": "x"})
        url = build_issue_url(report, filename="ä" * MAX_ISSUE_URL)
        self.assertLessEqual(len(url), MAX_ISSUE_URL)
        query = urllib.parse.parse_qs(urllib.parse.urlparse(url).query)
        self.assertIn("Attach the diagnostic report created by Xmemlauncher", query["body"][0])
        self.assertEqual(query["labels"], ["bug"])


if __name__ == "__main__":
    unittest.main()

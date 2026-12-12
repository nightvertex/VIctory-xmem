"""Hardware-tailored, strictly opt-in `run.conf` recommendation engine.

Produces clear, plain-English recommendations with per-setting reasoning and
hardware advisories (such as ReBAR disabled, non-AMD GPU, low system RAM, or
6-core CPU / Ryzen 5800X3D / RDNA 4 cross-queue joining caveats). Recommendations are NEVER
auto-applied to `run.conf` — the user always reviews them side-by-side and
explicitly accepts or declines.
"""

from __future__ import annotations

from dataclasses import dataclass

from victory_launcher.core.hardware import GpuArch, GpuInfo, GpuVendor, HardwareProfile, RebarStatus
from victory_launcher.core.run_conf import RunConfDocument

# Increment when hardware recommendations add important stability/VRAM fixes so
# existing users on affected GPUs (such as 8 GB VRAM cards) are flagged after
# updating Xmemlauncher even if they previously dismissed an older prompt.
RECOMMENDATION_REVISION = 2
LOW_VRAM_THRESHOLD_GIB = 9.5

SUPPORTED_RESOLUTIONS: tuple[tuple[int, int, str], ...] = (
    (1280, 720, "1280x720"),
    (1664, 936, "1664x936"),
    (1920, 1080, "1920x1080"),
    (2560, 1440, "2560x1440"),
    (3840, 2160, "3840x2160"),
)


@dataclass(frozen=True)
class HardwareAdvisory:
    """Important hardware notice shown above recommendations."""

    severity: str  # "error", "warning", "info"
    title: str
    detail: str


@dataclass(frozen=True)
class SettingRecommendation:
    """One recommended setting paired with the user's current `run.conf` value."""

    key: str
    recommended: str
    current: str | None
    reason: str

    @property
    def already_matches(self) -> bool:
        return self.current == self.recommended


@dataclass(frozen=True)
class RecommendationPlan:
    """Complete recommendation bundle for a detected `HardwareProfile`."""

    profile: HardwareProfile
    tier_label: str
    advisories: tuple[HardwareAdvisory, ...]
    recommendations: tuple[SettingRecommendation, ...]

    @property
    def is_compact_vram(self) -> bool:
        """True when the detected GPU is a ≤8 GB AMD card needing compact VRAM limits."""
        return is_compact_vram_gpu(self.profile.gpu)

    @property
    def actionable_changes(self) -> list[SettingRecommendation]:
        """Recommendations that actually differ from the user's current `run.conf`."""
        return [r for r in self.recommendations if not r.already_matches]

    def to_edits(self, selected_keys: set[str] | None = None) -> dict[str, str]:
        """Build a `run.conf` edits dictionary for accepted recommendations."""
        out: dict[str, str] = {}
        for rec in self.recommendations:
            if selected_keys is not None and rec.key not in selected_keys:
                continue
            out[rec.key] = rec.recommended
        return out


def is_compact_vram_gpu(gpu: GpuInfo) -> bool:
    """Return True for detected AMD GPUs with >0 and <9.5 GiB VRAM (6–8 GB class)."""
    if gpu.vendor is not GpuVendor.AMD or gpu.vram_mib <= 0:
        return False
    return (gpu.vram_mib / 1024.0) < LOW_VRAM_THRESHOLD_GIB


@dataclass(frozen=True)
class HardwarePromptDecision:
    """How the launcher should present hardware recommendations on startup/refresh."""

    show_banner: bool
    auto_prompt_dialog: bool
    is_declined: bool
    is_compact_vram: bool
    is_upgrade_notice: bool
    banner_title: str
    banner_button_label: str
    dialog_heading: str
    dialog_intro: str
    dialog_apply_label: str


def evaluate_hardware_prompt(
    plan: RecommendationPlan,
    *,
    has_repo: bool,
    declined_signature: str,
    declined_revision: int = 0,
    acknowledged_low_vram_revision: int = 0,
    previous_launcher_version: str = "",
    current_launcher_version: str = "",
    had_existing_config: bool = False,
    has_existing_run_conf: bool = False,
) -> HardwarePromptDecision:
    """Decide banner visibility, upgrade flagging, and one-time 8 GB startup notice.

    Pure decision logic so unit tests can cover fresh installs, launcher updates
    from earlier versions, previously declined prompts, and already-tuned configs.
    """
    hw = plan.profile
    sig = hw.signature
    compact_vram = plan.is_compact_vram
    changes = plan.actionable_changes
    change_count = len(changes)

    same_sig_declined = bool(declined_signature and declined_signature == sig)
    if compact_vram:
        # An older decline predating the 8 GB VRAM profile revision is superseded once
        # so existing users updating Xmemlauncher are informed of the new 8 GB settings.
        is_declined = same_sig_declined and declined_revision >= RECOMMENDATION_REVISION
    else:
        is_declined = same_sig_declined

    version_upgraded = bool(
        previous_launcher_version
        and current_launcher_version
        and previous_launcher_version != current_launcher_version
    )
    is_upgrade_notice = bool(
        compact_vram
        and (
            version_upgraded
            or had_existing_config
            or has_existing_run_conf
            or same_sig_declined
        )
    )

    show_banner = bool(has_repo and not is_declined and change_count > 0)
    auto_prompt_dialog = bool(
        show_banner
        and compact_vram
        and acknowledged_low_vram_revision < RECOMMENDATION_REVISION
    )

    if compact_vram:
        if is_upgrade_notice:
            banner_title = (
                f"Updated {hw.gpu.vram_gb_label} VRAM profile for {hw.gpu.model} — "
                f"{change_count} setting(s) recommended to avoid VRAM crashes."
            )
            banner_button_label = "Review 8 GB Profile"
            dialog_heading = f"Updated {hw.gpu.vram_gb_label} VRAM Profile Available"
            dialog_intro = (
                f"Xmemlauncher updated its auto-detected {hw.gpu.vram_gb_label} VRAM profile for "
                f"{hw.gpu.model}. Your current run.conf differs on {change_count} setting(s) "
                "(such as Series S profile, title VRAM limit, texture eviction caps, mip drop, "
                "or ray tracing) that prevent 0–1 FPS thrashing and amdgpu out-of-memory crashes "
                "without forcing a shader re-warm. Nothing is written unless you click Apply."
            )
        else:
            banner_title = (
                f"{hw.gpu.vram_gb_label} VRAM detected ({hw.gpu.model}) — "
                f"apply {change_count} recommended setting(s) for stable play."
            )
            banner_button_label = "Apply 8 GB Profile"
            dialog_heading = f"{hw.gpu.vram_gb_label} VRAM Settings Detected"
            dialog_intro = (
                f"Detected {hw.gpu.model} ({hw.gpu.arch.value}, {hw.gpu.vram_gb_label}). "
                "Stock defaults target 16–20 GB cards and can stall or crash with out-of-memory "
                "errors on 8 GB GPUs. Apply this pre-tuned Series S 8 GB profile below (no shader "
                "re-warm required), or uncheck anything you want to keep."
            )
        dialog_apply_label = "Apply 8 GB Settings to run.conf"
    else:
        banner_title = (
            f"Detected {hw.gpu.model} ({hw.gpu.vram_gb_label}) — "
            f"{change_count} optional recommended setting(s) available."
        )
        banner_button_label = "Review Recommendations"
        dialog_heading = "Recommended Settings for Your Hardware"
        dialog_intro = (
            f"Detected {hw.gpu.model} ({hw.gpu.arch.value}, {hw.gpu.vram_gb_label}), "
            f"{hw.cpu.model}, {hw.ram_gb_label} RAM"
            + (f", {hw.display_resolution}" if hw.display_resolution else "")
            + ". Nothing is written to run.conf unless you click Apply."
        )
        dialog_apply_label = "Apply Selected to run.conf"

    return HardwarePromptDecision(
        show_banner=show_banner,
        auto_prompt_dialog=auto_prompt_dialog,
        is_declined=is_declined,
        is_compact_vram=compact_vram,
        is_upgrade_notice=is_upgrade_notice,
        banner_title=banner_title,
        banner_button_label=banner_button_label,
        dialog_heading=dialog_heading,
        dialog_intro=dialog_intro,
        dialog_apply_label=dialog_apply_label,
    )


def needs_ui_plane_for_scaling(
    *,
    output: str | None,
    console: str | None,
    fsr: str | None,
    ui_plane: str | None,
) -> bool:
    """Return True when the configured output is below 4K and needs `VICTORY_UI_PLANE=3840x2160`.

    The engine's built-in split UI plane only auto-activates at 1920x1080 without host FSR
    on Series X. Regular 1440p Series X play also defaults to a 4K plane via run.sh.
    Other smaller outputs may still require an explicit plane.
    """
    if (ui_plane or "").strip().lower() == "3840x2160":
        return False

    out = (output or "").strip().lower()
    cons = (console or "").strip().lower()
    fsr_on = (fsr or "").strip().lower() not in ("", "0", "off", "false", "none")

    if not out:
        # Series S defaults to 1920x1080; with host FSR it still needs explicit 3840x2160.
        return cons == "series-s" and fsr_on

    if out == "3840x2160":
        return False
    if out == "2560x1440" and cons in ("", "series-x") and not (ui_plane or "").strip():
        return False
    if "x" not in out:
        return False
    try:
        w_str, h_str = out.split("x", 1)
        w, h = int(w_str), int(h_str)
    except ValueError:
        return False
    if w >= 3840 and h >= 2160:
        return False

    # 1080p without host FSR on Series X already uses the engine's auto split plane unless forced 0.
    if (w, h) == (1920, 1080) and not fsr_on and cons != "series-s":
        return (ui_plane or "").strip() == "0"

    return True


SERIES_X_4K_MAX_RENDER_SCALE = 0.67


def render_scale_exceeds_4k_budget(
    *,
    output: str | None,
    console: str | None,
    render_scale: str | None,
) -> bool:
    """Return True when `VICTORY_RENDER_SCALE` exceeds 0.67 at 4K on Series X.

    Internal render sizes above 2560x1440 automatically expand Pool 2 (up to
    3,223 MiB) and transient pages (up to 1,498 MiB), unlocking native 4K
    (#1017) on GPUs with 16 GiB+ VRAM. Returns True so the UI can show a VRAM
    advisory (or remind the user that Built-in Render Scale is inactive while
    FSR 4 is enabled).
    """
    cons = (console or "").strip().lower()
    if cons == "series-s":
        return False

    raw_scale = (render_scale or "").strip()
    if not raw_scale:
        return False
    try:
        scale = float(raw_scale)
    except ValueError:
        return False
    if not (0.5 <= scale <= 1.0) or scale <= SERIES_X_4K_MAX_RENDER_SCALE:
        return False

    out = (output or "").strip().lower()
    if not out:
        return False
    if out == "native":
        return True
    if "x" not in out:
        return True
    try:
        w_str, h_str = out.split("x", 1)
        w, h = int(w_str.strip()), int(h_str.strip())
    except ValueError:
        return True
    return w > 2560 or h > 1440


def normalize_output_resolution(detected: str, *, max_height: int = 2160) -> str:
    """Map an arbitrary display resolution (e.g. 3440x1440) to the best supported 16:9 choice."""
    if not detected or "x" not in detected:
        return "2560x1440" if max_height >= 1440 else "1920x1080"
    try:
        _w_str, h_str = detected.lower().split("x", 1)
        height = min(int(h_str), max_height)
    except ValueError:
        return "2560x1440" if max_height >= 1440 else "1920x1080"

    # Choose the closest supported height not exceeding the display height (or 720p min).
    chosen = SUPPORTED_RESOLUTIONS[0][2]
    for _sw, sh, label in SUPPORTED_RESOLUTIONS:
        if sh <= height:
            chosen = label
    return chosen


def generate_recommendations(
    profile: HardwareProfile,
    doc: RunConfDocument | None = None,
) -> RecommendationPlan:
    """Compute hardware-tailored recommendations and advisories without modifying `run.conf`."""
    gpu = profile.gpu
    cpu = profile.cpu
    ram_gib = profile.ram_gib
    vram_gib = gpu.vram_mib / 1024.0
    explicit = doc.explicit if doc is not None else {}

    advisories: list[HardwareAdvisory] = []
    recs: list[SettingRecommendation] = []

    def add(key: str, value: str, reason: str) -> None:
        recs.append(
            SettingRecommendation(
                key=key,
                recommended=value,
                current=explicit.get(key),
                reason=reason,
            )
        )

    # --- Hardware Advisories ---
    if gpu.vendor in (GpuVendor.NVIDIA, GpuVendor.INTEL):
        advisories.append(
            HardwareAdvisory(
                severity="error",
                title=f"{gpu.vendor.value} GPU detected — AMD RADV required",
                detail=(
                    "VIctory-xmem patches AMD's RADV Vulkan driver for unified memory sharing. "
                    "It does not run on NVIDIA or Intel graphics cards."
                ),
            )
        )
    elif gpu.is_integrated:
        advisories.append(
            HardwareAdvisory(
                severity="warning",
                title="Integrated GPU selected",
                detail=(
                    f"Detected {gpu.model}. Integrated graphics share system memory and will have limited performance; "
                    "if you have a discrete AMD GPU, check that it is active and connected."
                ),
            )
        )

    if gpu.vendor is GpuVendor.AMD and gpu.rebar is RebarStatus.DISABLED:
        advisories.append(
            HardwareAdvisory(
                severity="warning",
                title="Resizable BAR appears to be OFF",
                detail=(
                    f"Only {gpu.vis_vram_mib} MiB of {gpu.vram_mib} MiB VRAM is CPU-visible. "
                    "Enable 'Resizable BAR' / 'Above 4G Decoding' in your motherboard BIOS for much higher FPS."
                ),
            )
        )

    if gpu.vendor is GpuVendor.AMD and is_compact_vram_gpu(gpu):
        advisories.append(
            HardwareAdvisory(
                severity="warning",
                title=f"{gpu.vram_gb_label} VRAM GPU detected — compact VRAM settings recommended",
                detail=(
                    f"Detected {gpu.model} ({gpu.vram_gb_label}). Stock defaults target 16–20 GB cards and can "
                    "overflow 8 GB VRAM into 0–1 FPS thrashing or amdgpu -ENOMEM crashes. The 8 GB profile below "
                    "uses Series S, Low detail, Mip Drop 1, RT off (without forcing a shader re-warm), a 1024 MiB "
                    "title VRAM cap, and 80%/86% texture limits. If background apps or recorders still push VRAM "
                    "over the limit, also set Static Title VRAM Pools (VICTORY_STATIC_VRAM=0) in Game Settings."
                ),
            )
        )

    if gpu.arch is GpuArch.RDNA4:
        advisories.append(
            HardwareAdvisory(
                severity="info",
                title="AMD RDNA 4 (RX 9000 Series) detected",
                detail=(
                    "VIctory-xmem is measured on RDNA 3 (RX 7900 XT). On RDNA 4 (RX 9000), turning off "
                    "Cross-Queue Submission Joining (VICTORY_CROSS_QUEUE_JOIN=0) prevents frame-rate drops."
                ),
            )
        )

    if 0 < ram_gib <= 18.5:
        advisories.append(
            HardwareAdvisory(
                severity="warning",
                title=f"Low system RAM ({profile.ram_gb_label})",
                detail=(
                    "VIctory uses 10+ GiB of RAM during play. Keeping staging linger at 0 MiB, lowering KEEP_FREE, "
                    "and using the lighter streaming heap avoids Linux OOM crashes on 16 GB PCs."
                ),
            )
        )

    is_low_core_cpu = 0 < cpu.physical_cores <= 6
    if cpu.is_5800x3d:
        advisories.append(
            HardwareAdvisory(
                severity="info",
                title="Ryzen 5800X3D family detected",
                detail=(
                    "Cross-queue submission joining is known to hurt frame rates on Ryzen 5800X3D setups — "
                    "we recommend setting VICTORY_CROSS_QUEUE_JOIN=0."
                ),
            )
        )
    elif is_low_core_cpu:
        advisories.append(
            HardwareAdvisory(
                severity="info",
                title=f"{cpu.physical_cores}-core CPU detected",
                detail=(
                    f"Cross-queue submission joining can hurt frame rates on ≤6-core CPUs (detected {cpu.model}) — "
                    "we recommend setting VICTORY_CROSS_QUEUE_JOIN=0."
                ),
            )
        )

    # --- Tier & Graphics Recommendations ---
    if vram_gib >= 18.5 and gpu.arch in (GpuArch.RDNA3, GpuArch.RDNA4):
        tier_label = "High-VRAM Enthusiast (20 GB+ AMD)"
        target_res = normalize_output_resolution(profile.display_resolution, max_height=2160)
        is_4k = target_res == "3840x2160"
        preset = "high" if is_4k else "ultra"
        rt_val = "0" if is_4k else "1"
        add("CONSOLE", "series-x", f"Your {gpu.vram_gb_label} VRAM easily handles Xbox Series X assets.")
        add(
            "VICTORY_PRESET",
            preset,
            (
                "High preset keeps 4K above 30 fps with ray tracing off."
                if is_4k
                else "Ultra preset gives full console detail with ray tracing on (~34 fps avg at 1440p on RX 7900 XT)."
            ),
        )
        add("VICTORY_OUTPUT", target_res, f"Matches your {profile.display_resolution or target_res} display cleanly.")
        add("VICTORY_FULLSCREEN", "1", "Borderless fullscreen avoids desktop compositor overhead.")
        add("VICTORY_FULLSCREEN_RES", target_res, "Matches your output resolution for crisp scaling.")
        add(
            "VICTORY_FSR",
            "balanced",
            f"FSR 4 Balanced keeps {target_res} smooth with sharp image quality (requires ./setup.sh fsr4).",
        )
        add(
            "VICTORY_BVH_BUILDER",
            rt_val,
            (
                "Keeps ray tracing off at 4K to stay above 30 fps (switch to 1440p for smooth 30+ fps ray tracing)."
                if is_4k
                else "Ray tracing runs smoothly at 1440p FSR Balanced on 20 GB+ cards (turn off for 40+ fps)."
            ),
        )
    elif vram_gib >= 14.5:
        tier_label = "Mid-High VRAM (16 GB AMD)"
        target_res = normalize_output_resolution(profile.display_resolution, max_height=1440)
        fsr_tier = "quality" if target_res == "1920x1080" else "balanced"
        preset = (
            "high"
            if any(m in gpu.model for m in ("7900", "7800", "6900", "6950", "6800", "9070"))
            else "medium"
        )
        add("CONSOLE", "series-x", f"16 GB VRAM fits Series X with the '{preset}' preset.")
        add("VICTORY_PRESET", preset, f"Balances visual detail and VRAM safety on {gpu.model} ({gpu.vram_gb_label}).")
        add("VICTORY_OUTPUT", target_res, f"Targets {target_res} for stable frame times on 16 GB VRAM.")
        add("VICTORY_FULLSCREEN", "1", "Borderless fullscreen avoids desktop overhead.")
        add("VICTORY_FULLSCREEN_RES", target_res, "Matches output size.")
        add("VICTORY_FSR", fsr_tier, f"FSR 4 {fsr_tier.title()} keeps 16 GB cards smooth at {target_res}.")
        add("VICTORY_BVH_BUILDER", "0", "Keeps ray tracing off for higher FPS and extra VRAM headroom on 16 GB cards.")
    elif vram_gib >= 9.5:
        tier_label = "Midrange VRAM (10–12 GB AMD)"
        target_res = normalize_output_resolution(profile.display_resolution, max_height=1440)
        fsr_tier = "balanced" if target_res == "1920x1080" else "performance"
        add("CONSOLE", "series-x", "Series X profile paired with Medium preset and Mip Drop fits 10–12 GB VRAM.")
        add("VICTORY_PRESET", "medium", f"Reduces shadow and draw load to fit {gpu.vram_gb_label} VRAM.")
        add("VICTORY_OUTPUT", target_res, f"Keeps pixel workload manageable on {gpu.vram_gb_label} VRAM.")
        add("VICTORY_FULLSCREEN", "1", "Borderless fullscreen mode.")
        add("VICTORY_FULLSCREEN_RES", target_res, "Matches output size.")
        add("VICTORY_FSR", fsr_tier, f"FSR 4 {fsr_tier.title()} helps stay near 30 fps on 10–12 GB cards.")
        add("VICTORY_BVH_BUILDER", "0", "Ray tracing needs more VRAM and GPU budget than 10–12 GB cards comfortably have.")
        add("VICTORY_MIP_DROP", "1", "Drops the single sharpest streamed mip band to prevent VRAM thrashing on 10–12 GB GPUs.")
    else:
        tier_label = "Entry / Compact VRAM (≤8 GB)"
        target_res = normalize_output_resolution(profile.display_resolution, max_height=1080)
        add("CONSOLE", "series-s", "Xbox Series S profile cuts render-target and streaming VRAM/RAM budgets for 8 GB cards.")
        add("VICTORY_PRESET", "low", "Low detail preset trims shadows, foliage, and draw calls to fit 8 GB VRAM.")
        add("VICTORY_OUTPUT", target_res, "1080p maximum output matches Series S and keeps render targets compact.")
        add("VICTORY_FULLSCREEN", "1", "Borderless fullscreen mode avoids extra compositor buffers.")
        add("VICTORY_FULLSCREEN_RES", target_res, "Matches output size.")
        add("VICTORY_FSR", "performance", "FSR 4 Performance minimizes internal render-target VRAM and boosts FPS on 8 GB GPUs.")
        if explicit.get("VICTORY_RENDER_SCALE"):
            add(
                "VICTORY_RENDER_SCALE",
                "",
                "Clears Built-in Render Scale because custom render scales crash at startup on Xbox Series S.",
            )
        add(
            "VICTORY_BVH_BUILDER",
            "0",
            "Disables ray-tracing BVH builds (saves ~1–1.5 GiB VRAM) without invalidating your shader cache.",
        )
        if explicit.get("VICTORY_FIDELITYFX_FRAMEGEN") == "1":
            add(
                "VICTORY_FIDELITYFX_FRAMEGEN",
                "0",
                "Turns off Frame Generation on 8 GB cards to save ~200–400 MiB of swapchain and history VRAM.",
            )
        add("VICTORY_MIP_DROP", "1", "Drops the finest streamed texture mip band to prevent VRAM ceiling stalls on 8 GB cards.")
        if explicit.get("VICTORY_POOL_MOVE") == "0":
            add(
                "VICTORY_POOL_MOVE",
                "1",
                "Re-enables sparse 64 MiB texture heap compaction to reclaim ~1–2 GiB of VRAM during play.",
            )
        add(
            "VICTORY_TITLE_VRAM_MB",
            "1024",
            "Caps title unified-memory VRAM to 1024 MiB (down from ~2555 MiB default), freeing ~1 GiB on 8 GB cards.",
        )
        add(
            "VICTORY_TEXTURE_ROOM_PERCENT",
            "80",
            "Starts texture eviction at 80% VRAM budget (instead of 86%) to leave headroom for the Linux desktop.",
        )
        add(
            "VICTORY_TEXTURE_ROOM_CAP_PERCENT",
            "86",
            "Stops texture uploads at 86% VRAM budget (instead of 92%) to prevent amdgpu framebuffer -ENOMEM crashes.",
        )
        add(
            "VICTORY_TEXTURE_KEEP",
            "line",
            "Aligns idle texture cleanup with the lowered 80% soft limit instead of the legacy 86% threshold.",
        )

    # --- HUD Scaling Below 4K ---
    if target_res != "3840x2160":
        add(
            "VICTORY_UI_PLANE",
            "3840x2160",
            (
                f"Keeps menus and HUD scaled properly below 4K ({target_res}); "
                "explicitly setting it keeps scaling consistent across launch and benchmark profiles."
            ),
        )

    # --- Frame Pacing ---
    add(
        "VICTORY_FRAME_INTERVAL_MS",
        "33.333",
        "Caps at a steady ~30 fps for smoother frame pacing during play (switch to 10 or 0 for uncapped runs).",
    )

    # --- CPU & Queue Scheduling ---
    if cpu.is_5800x3d or is_low_core_cpu or gpu.arch is GpuArch.RDNA4:
        causes: list[str] = []
        if cpu.is_5800x3d:
            causes.append("Ryzen 5800X3D CPUs")
        elif is_low_core_cpu:
            causes.append(f"{cpu.physical_cores}-core CPUs")
        if gpu.arch is GpuArch.RDNA4:
            causes.append("AMD RDNA 4 (RX 9000) GPUs")
        why = (
            f"Cross-queue submission joining can hurt FPS on {' and '.join(causes)} — "
            "turning it off restricts joining to one queue at a time."
        )
        add("VICTORY_CROSS_QUEUE_JOIN", "0", why)

    if cpu.is_dual_ccd_x3d or cpu.is_hybrid_intel:
        add(
            "VICTORY_CORES",
            "fast",
            f"Pins game threads to the fastest / high-L3 cores on your {cpu.model} while leaving background threads free.",
        )

    # --- RAM-Aware Recommendations ---
    if 0 < ram_gib <= 18.5:
        add(
            "VICTORY_STAGING_LINGER_MB",
            "0",
            "Reclaims texture upload staging RAM immediately to prevent OOM kills on ≤18 GiB RAM hosts.",
        )
        add(
            "KEEP_FREE",
            "2048" if ram_gib <= 16.5 else "4096",
            "Leaves enough headroom for the game's systemd MemoryMax cap on 16 GB RAM PCs.",
        )
        if not any(r.key == "CONSOLE" and r.recommended == "series-s" for r in recs):
            add(
                "VICTORY_TILE_HEAP_MB",
                "3977",
                "Uses Series S's 3977 MiB streaming heap (~2.2 GiB less RAM) to avoid swapping on 16 GB hosts.",
            )

    return RecommendationPlan(
        profile=profile,
        tier_label=tier_label,
        advisories=tuple(advisories),
        recommendations=tuple(recs),
    )

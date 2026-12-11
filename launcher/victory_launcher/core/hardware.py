"""Host hardware detection and classification (pure parsers + sysfs readers).

Detects GPU vendor/model/architecture (AMD RDNA 2/3/4, NVIDIA, Intel), VRAM and
Resizable BAR state, CPU model/cores/X3D topology, total RAM, and active
display resolution. All parsing logic is pure so unit tests can verify every
hardware profile without touching host devices.
"""

from __future__ import annotations

import hashlib
import re
from dataclasses import dataclass
from enum import Enum
from pathlib import Path


class GpuVendor(Enum):
    AMD = "AMD"
    NVIDIA = "NVIDIA"
    INTEL = "Intel"
    UNKNOWN = "Unknown"


class GpuArch(Enum):
    RDNA4 = "AMD RDNA 4"
    RDNA3 = "AMD RDNA 3"
    RDNA2 = "AMD RDNA 2"
    AMD_OLDER = "AMD (Pre-RDNA 2 / APU)"
    NVIDIA = "NVIDIA"
    INTEL = "Intel"
    UNKNOWN = "Unknown"


class RebarStatus(Enum):
    ENABLED = "Enabled"
    DISABLED = "Disabled"
    UNKNOWN = "Unknown"


# Common discrete AMD PCI device IDs -> (GpuArch, friendly fallback name)
_AMD_DEVICE_TABLE: dict[str, tuple[GpuArch, str]] = {
    # RDNA 4 (Navi 48 / Navi 44)
    "0x7550": (GpuArch.RDNA4, "AMD Radeon RX 9070 / 9070 XT"),
    "0x7551": (GpuArch.RDNA4, "AMD Radeon RX 9070 Series"),
    "0x7590": (GpuArch.RDNA4, "AMD Radeon RX 9060 / 9060 XT"),
    # RDNA 3 (Navi 31 / 32 / 33)
    "0x744c": (GpuArch.RDNA3, "AMD Radeon RX 7900 XT / XTX / GRE"),
    "0x7448": (GpuArch.RDNA3, "AMD Radeon PRO W7900"),
    "0x747e": (GpuArch.RDNA3, "AMD Radeon RX 7800 XT / 7700 XT"),
    "0x7470": (GpuArch.RDNA3, "AMD Radeon PRO W7700"),
    "0x7480": (GpuArch.RDNA3, "AMD Radeon RX 7600 / 7600 XT"),
    "0x7483": (GpuArch.RDNA3, "AMD Radeon RX 7600M / 7700S"),
    # RDNA 3 APUs (Phoenix / Phoenix 2)
    "0x15bf": (GpuArch.RDNA3, "AMD Radeon 740M / 760M / 780M"),
    "0x15c8": (GpuArch.RDNA3, "AMD Radeon 740M"),
    # RDNA 3.5 APUs (GFX1150 / GFX1151)
    "0x150e": (GpuArch.RDNA3, "AMD Radeon 880M / 890M"),
    "0x1586": (GpuArch.RDNA3, "AMD Radeon 8050S / 8060S"),
    # RDNA 2 (Navi 21 / 22 / 23 / 24)
    "0x73a5": (GpuArch.RDNA2, "AMD Radeon RX 6950 XT"),
    "0x73bf": (GpuArch.RDNA2, "AMD Radeon RX 6800 / 6800 XT / 6900 XT"),
    "0x73df": (GpuArch.RDNA2, "AMD Radeon RX 6700 XT / 6750 XT"),
    "0x73ef": (GpuArch.RDNA2, "AMD Radeon RX 6650 XT"),
    "0x73ff": (GpuArch.RDNA2, "AMD Radeon RX 6600 / 6600 XT"),
    "0x743f": (GpuArch.RDNA2, "AMD Radeon RX 6500 XT / 6400"),
}

_AMD_IGPU_IDS: frozenset[str] = frozenset(
    {
        "0x164e",  # Raphael (Ryzen 7000 iGPU)
        "0x13c0",  # Granite Ridge (Ryzen 9000 iGPU)
        "0x15bf",  # Phoenix
        "0x15c8",  # Phoenix 2
        "0x150e",  # Strix Point
        "0x1586",  # Strix Halo
        "0x1681",  # Rembrandt
        "0x1638",  # Cezanne
        "0x1636",  # Renoir
    }
)


@dataclass(frozen=True)
class DrmCardInfo:
    """Raw GPU attributes collected from `/sys/class/drm/card*`."""

    card_name: str
    vendor_id: str  # e.g. "0x1002"
    device_id: str  # e.g. "0x744c"
    vram_total_bytes: int = 0
    vis_vram_total_bytes: int = 0
    boot_vga: bool = False
    connected_modes: tuple[str, ...] = ()


@dataclass(frozen=True)
class GpuInfo:
    """Classified primary graphics card."""

    vendor: GpuVendor
    arch: GpuArch
    model: str
    vendor_id: str
    device_id: str
    vram_mib: int
    vis_vram_mib: int
    rebar: RebarStatus
    is_integrated: bool = False

    @property
    def vram_gb_label(self) -> str:
        if self.vram_mib <= 0:
            return "Unknown VRAM"
        gib = self.vram_mib / 1024.0
        rounded = round(gib)
        if abs(gib - rounded) < 0.35:
            return f"{rounded} GB"
        return f"{gib:.1f} GB"


@dataclass(frozen=True)
class CpuInfo:
    """Detected host processor summary."""

    model: str
    physical_cores: int
    logical_threads: int
    is_x3d: bool
    is_5800x3d: bool
    is_dual_ccd_x3d: bool
    is_hybrid_intel: bool


@dataclass(frozen=True)
class HardwareProfile:
    """Complete detected host hardware snapshot."""

    gpu: GpuInfo
    cpu: CpuInfo
    ram_mib: int
    display_resolution: str  # e.g. "2560x1440" or ""

    @property
    def ram_gib(self) -> float:
        return self.ram_mib / 1024.0

    @property
    def ram_gb_label(self) -> str:
        if self.ram_mib <= 0:
            return "Unknown"
        # Linux reports slightly less than nominal DIMM size (e.g., 31.1 GiB for 32 GB).
        gib = self.ram_gib
        for nominal in (8, 12, 16, 24, 32, 48, 64, 96, 128, 192, 256):
            if abs(gib - nominal) <= max(1.5, nominal * 0.08):
                return f"{nominal} GB ({gib:.1f} GiB)"
        return f"{gib:.1f} GiB"

    @property
    def signature(self) -> str:
        """Stable fingerprint for persisting opt-in / decline decisions per hardware setup."""
        raw = (
            f"{self.gpu.vendor_id}:{self.gpu.device_id}:{self.gpu.vram_mib}:"
            f"{self.cpu.model}:{self.ram_mib // 1024}:{self.display_resolution}"
        )
        return hashlib.sha256(raw.encode("utf-8")).hexdigest()[:16]


def classify_amd_arch(device_id: str, model_name: str = "") -> GpuArch:
    """Classify an AMD GPU into RDNA 4, RDNA 3, RDNA 2, or older/APU."""
    dev = device_id.lower()
    if dev in _AMD_DEVICE_TABLE:
        return _AMD_DEVICE_TABLE[dev][0]
    upper = model_name.upper()
    if any(tok in upper for tok in ("NAVI 48", "NAVI48", "NAVI 44", "NAVI44", "GFX12", "RX 90")):
        return GpuArch.RDNA4
    if any(tok in upper for tok in ("NAVI 31", "NAVI31", "NAVI 32", "NAVI32", "NAVI 33", "NAVI33", "GFX11", "RX 7", "STRIX POINT", "STRIX HALO", "RADEON 880M", "RADEON 890M", "RADEON 8050S", "RADEON 8060S")):
        return GpuArch.RDNA3
    if any(tok in upper for tok in ("NAVI 21", "NAVI21", "NAVI 22", "NAVI22", "NAVI 23", "NAVI23", "NAVI 24", "NAVI24", "RX 6")):
        return GpuArch.RDNA2
    return GpuArch.AMD_OLDER


def classify_rebar(vram_bytes: int, vis_vram_bytes: int) -> RebarStatus:
    """Infer Resizable BAR state from total vs CPU-visible VRAM."""
    if vram_bytes <= 0 or vis_vram_bytes <= 0:
        return RebarStatus.UNKNOWN
    # Cards with >= 2 GiB VRAM and <= 512 MiB CPU-visible aperture have ReBAR off.
    if vram_bytes >= 2 * 1024**3 and vis_vram_bytes <= 512 * 1024**2:
        return RebarStatus.DISABLED
    if vis_vram_bytes >= int(vram_bytes * 0.85):
        return RebarStatus.ENABLED
    return RebarStatus.DISABLED


def parse_vulkaninfo_devices(text: str) -> dict[tuple[str, str], str]:
    """Parse `vulkaninfo --summary` into `(vendor_hex, device_hex) -> deviceName`."""
    mapping: dict[tuple[str, str], str] = {}
    vendor = ""
    device = ""
    for raw in text.splitlines():
        line = raw.strip()
        if line.startswith("vendorID"):
            m = re.search(r"0x[0-9a-fA-F]+", line)
            vendor = m.group(0).lower() if m else ""
            device = ""
        elif line.startswith("deviceID"):
            m = re.search(r"0x[0-9a-fA-F]+", line)
            device = m.group(0).lower() if m else ""
        elif line.startswith("deviceName"):
            _, _, rhs = line.partition("=")
            name = rhs.strip()
            if vendor and device and name and "llvmpipe" not in name.lower():
                mapping[(vendor, device)] = name
    return mapping


def parse_lspci_gpus(text: str) -> dict[tuple[str, str], str]:
    """Parse `lspci -nn` lines into `(vendor_hex, device_hex) -> description`."""
    mapping: dict[tuple[str, str], str] = {}
    pci_re = re.compile(
        r"(?:VGA compatible controller|3D controller|Display controller)\s*\[[0-9a-fA-F]+\]:\s*(.+?)\s*\[([0-9a-fA-F]{4}):([0-9a-fA-F]{4})\]"
    )
    for line in text.splitlines():
        m = pci_re.search(line)
        if not m:
            continue
        desc = m.group(1).strip()
        vendor = f"0x{m.group(2).lower()}"
        device = f"0x{m.group(3).lower()}"
        mapping[(vendor, device)] = desc
    return mapping


def _vendor_from_id(vendor_id: str) -> GpuVendor:
    v = vendor_id.lower()
    if v == "0x1002":
        return GpuVendor.AMD
    if v == "0x10de":
        return GpuVendor.NVIDIA
    if v == "0x8086":
        return GpuVendor.INTEL
    return GpuVendor.UNKNOWN


def select_primary_gpu(
    cards: list[DrmCardInfo],
    *,
    vulkan_names: dict[tuple[str, str], str] | None = None,
    lspci_names: dict[tuple[str, str], str] | None = None,
) -> GpuInfo:
    """Pick the best discrete GPU from DRM cards and enrich its friendly name."""
    vnames = vulkan_names or {}
    lnames = lspci_names or {}

    if not cards:
        # Fallback if DRM sysfs wasn't populated (e.g. from lspci / vulkaninfo alone).
        for (vendor_id, device_id), name in list(vnames.items()) + list(lnames.items()):
            vendor = _vendor_from_id(vendor_id)
            if vendor is GpuVendor.UNKNOWN:
                continue
            arch = (
                classify_amd_arch(device_id, name)
                if vendor is GpuVendor.AMD
                else (GpuArch.NVIDIA if vendor is GpuVendor.NVIDIA else GpuArch.INTEL)
            )
            return GpuInfo(
                vendor=vendor,
                arch=arch,
                model=name,
                vendor_id=vendor_id,
                device_id=device_id,
                vram_mib=0,
                vis_vram_mib=0,
                rebar=RebarStatus.UNKNOWN,
                is_integrated=(device_id.lower() in _AMD_IGPU_IDS),
            )
        return GpuInfo(
            vendor=GpuVendor.UNKNOWN,
            arch=GpuArch.UNKNOWN,
            model="Unknown GPU",
            vendor_id="",
            device_id="",
            vram_mib=0,
            vis_vram_mib=0,
            rebar=RebarStatus.UNKNOWN,
        )

    def _score(card: DrmCardInfo) -> tuple[int, int, int, int]:
        vendor = _vendor_from_id(card.vendor_id)
        is_igpu = card.device_id.lower() in _AMD_IGPU_IDS
        # Prefer discrete > integrated, AMD > NVIDIA/Intel, higher VRAM, boot_vga
        return (
            0 if is_igpu else 1,
            2 if vendor is GpuVendor.AMD else (1 if vendor in (GpuVendor.NVIDIA, GpuVendor.INTEL) else 0),
            card.vram_total_bytes,
            1 if card.boot_vga else 0,
        )

    best = max(cards, key=_score)
    vendor_id = best.vendor_id.lower()
    device_id = best.device_id.lower()
    vendor = _vendor_from_id(vendor_id)
    is_igpu = device_id in _AMD_IGPU_IDS

    model = (
        vnames.get((vendor_id, device_id))
        or lnames.get((vendor_id, device_id))
        or (_AMD_DEVICE_TABLE[device_id][1] if device_id in _AMD_DEVICE_TABLE else "")
        or f"{vendor.value} GPU ({vendor_id}:{device_id})"
    )
    # Clean trailing RADV suffix from vulkaninfo like "(RADV NAVI31)" -> keep readable
    clean_model = re.sub(r"\s*\(RADV\s+[^)]+\)\s*$", "", model).strip() or model

    if vendor is GpuVendor.AMD:
        arch = classify_amd_arch(device_id, model)
    elif vendor is GpuVendor.NVIDIA:
        arch = GpuArch.NVIDIA
    elif vendor is GpuVendor.INTEL:
        arch = GpuArch.INTEL
    else:
        arch = GpuArch.UNKNOWN

    vram_mib = best.vram_total_bytes // (1024 * 1024)
    vis_vram_mib = best.vis_vram_total_bytes // (1024 * 1024)
    rebar = classify_rebar(best.vram_total_bytes, best.vis_vram_total_bytes)

    return GpuInfo(
        vendor=vendor,
        arch=arch,
        model=clean_model,
        vendor_id=vendor_id,
        device_id=device_id,
        vram_mib=vram_mib,
        vis_vram_mib=vis_vram_mib,
        rebar=rebar,
        is_integrated=is_igpu,
    )


def parse_cpuinfo(text: str) -> CpuInfo:
    """Parse `/proc/cpuinfo` into `CpuInfo` with X3D / dual-CCD / hybrid detection."""
    model = "Unknown CPU"
    logical_threads = 0
    physical_pairs: set[tuple[str, str]] = set()
    cur_phys = ""
    cur_core = ""
    cpu_cores_field = 0

    for raw in text.splitlines():
        line = raw.strip()
        if not line:
            if cur_phys and cur_core:
                physical_pairs.add((cur_phys, cur_core))
            cur_phys = ""
            cur_core = ""
            continue
        if ":" not in line:
            continue
        key, _, val = line.partition(":")
        key = key.strip()
        val = val.strip()
        if key == "processor":
            logical_threads += 1
        elif key == "model name" and model == "Unknown CPU":
            model = val
        elif key == "physical id":
            cur_phys = val
        elif key == "core id":
            cur_core = val
        elif key == "cpu cores" and cpu_cores_field == 0:
            try:
                cpu_cores_field = int(val)
            except ValueError:
                pass
    if cur_phys and cur_core:
        physical_pairs.add((cur_phys, cur_core))

    physical_cores = len(physical_pairs) or cpu_cores_field or logical_threads
    upper = model.upper()
    is_x3d = "X3D" in upper
    is_5800x3d = "5800X3D" in upper or "5700X3D" in upper or "5600X3D" in upper
    is_dual_ccd_x3d = any(
        tok in upper for tok in ("7900X3D", "7950X3D", "9900X3D", "9950X3D")
    )
    is_hybrid_intel = "INTEL" in upper and bool(
        re.search(r"\b(1[234]\d{2}0|ULTRA\s+[579]|CORE\(TM\)\s+ULTRA)\b", upper)
    )
    return CpuInfo(
        model=model,
        physical_cores=physical_cores,
        logical_threads=logical_threads,
        is_x3d=is_x3d,
        is_5800x3d=is_5800x3d,
        is_dual_ccd_x3d=is_dual_ccd_x3d,
        is_hybrid_intel=is_hybrid_intel,
    )


def parse_meminfo_mib(text: str) -> int:
    """Parse `MemTotal` from `/proc/meminfo` in MiB."""
    for line in text.splitlines():
        if line.startswith("MemTotal:"):
            parts = line.split()
            if len(parts) >= 2:
                try:
                    return int(parts[1]) // 1024
                except ValueError:
                    return 0
    return 0


def pick_display_resolution(modes: list[str]) -> str:
    """Select the preferred (largest) connected WxH display mode."""
    best_res = ""
    best_pixels = 0
    for mode in modes:
        m = re.match(r"^(\d+)x(\d+)", mode.strip())
        if not m:
            continue
        w, h = int(m.group(1)), int(m.group(2))
        if w * h > best_pixels:
            best_pixels = w * h
            best_res = f"{w}x{h}"
    return best_res


def _read_text(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8", errors="replace").strip()
    except OSError:
        return ""


def _read_int(path: Path) -> int:
    raw = _read_text(path)
    try:
        return int(raw)
    except ValueError:
        return 0


def scan_sysfs_drm(sys_drm: Path = Path("/sys/class/drm")) -> tuple[list[DrmCardInfo], list[str]]:
    """Scan `/sys/class/drm` for GPU cards and connected monitor preferred modes."""
    cards: list[DrmCardInfo] = []
    connected_modes: list[str] = []
    if not sys_drm.is_dir():
        return cards, connected_modes

    for entry in sorted(sys_drm.iterdir(), key=lambda p: p.name):
        name = entry.name
        if re.match(r"^card\d+$", name):
            dev = entry / "device"
            vendor = _read_text(dev / "vendor")
            device = _read_text(dev / "device")
            if not vendor or not device:
                continue
            vram = _read_int(dev / "mem_info_vram_total")
            vis_vram = _read_int(dev / "mem_info_vis_vram_total")
            boot_vga = _read_text(dev / "boot_vga") == "1"
            cards.append(
                DrmCardInfo(
                    card_name=name,
                    vendor_id=vendor,
                    device_id=device,
                    vram_total_bytes=vram,
                    vis_vram_total_bytes=vis_vram,
                    boot_vga=boot_vga,
                )
            )
        elif re.match(r"^card\d+-", name):
            if _read_text(entry / "status") == "connected":
                modes_text = _read_text(entry / "modes")
                first_mode = modes_text.splitlines()[0].strip() if modes_text else ""
                if first_mode:
                    connected_modes.append(first_mode)
    return cards, connected_modes


def build_hardware_profile(
    *,
    cards: list[DrmCardInfo],
    connected_modes: list[str],
    cpuinfo_text: str,
    meminfo_text: str,
    vulkaninfo_text: str = "",
    lspci_text: str = "",
    fallback_resolution: str = "",
) -> HardwareProfile:
    """Assemble a complete `HardwareProfile` from collected text and sysfs data."""
    vnames = parse_vulkaninfo_devices(vulkaninfo_text)
    lnames = parse_lspci_gpus(lspci_text)
    gpu = select_primary_gpu(cards, vulkan_names=vnames, lspci_names=lnames)
    cpu = parse_cpuinfo(cpuinfo_text)
    ram_mib = parse_meminfo_mib(meminfo_text)
    res = pick_display_resolution(connected_modes) or fallback_resolution
    return HardwareProfile(
        gpu=gpu,
        cpu=cpu,
        ram_mib=ram_mib,
        display_resolution=res,
    )

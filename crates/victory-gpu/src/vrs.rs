//! Opt-in hardware Variable Rate Shading (`VICTORY_VRS=off|native|blended|opaque_1x2|opaque_2x1|force_opaque_2x2|opaque_1x2_blended_1x2|opaque_1x2_blended_2x2|force_opaque_2x2_blended_2x2`).
//!
//! Pure opt-in dynamic shading-rate control (`ID3D12GraphicsCommandList5::RSSetShadingRate`)
//! with zero shader-cache invalidation and a mandatory `1x1 + [PASSTHROUGH, PASSTHROUGH]`
//! safety contract on every blacklisted draw.

use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// D3D12 `D3D12_SHADING_RATE_1X1`.
pub(crate) const SHADING_RATE_1X1: u32 = 0x0;
/// D3D12 `D3D12_SHADING_RATE_1X2`.
pub(crate) const SHADING_RATE_1X2: u32 = 0x1;
/// D3D12 `D3D12_SHADING_RATE_2X1`.
pub(crate) const SHADING_RATE_2X1: u32 = 0x4;
/// D3D12 `D3D12_SHADING_RATE_2X2`.
pub(crate) const SHADING_RATE_2X2: u32 = 0x5;

/// D3D12 `D3D12_SHADING_RATE_COMBINER_PASSTHROUGH` (= Vulkan `KEEP`).
pub(crate) const COMBINER_PASSTHROUGH: u32 = 0;
/// Maximum valid D3D12 combiner enum value (`D3D12_SHADING_RATE_COMBINER_SUM`).
pub(crate) const COMBINER_MAX_VALID: u32 = 4;

/// Default D3D12 shading rate after command-list reset: `1x1` with `[PASSTHROUGH, PASSTHROUGH]`.
pub(crate) const DEFAULT_SHADING_RATE: (u32, [u32; 2]) = (
    SHADING_RATE_1X1,
    [COMBINER_PASSTHROUGH, COMBINER_PASSTHROUGH],
);

/// `SPI_PS_INPUT_ADDR` bits that mandate `1x1 + [PASSTHROUGH, PASSTHROUGH]`:
/// - bit 0: `PerspectiveSample`
/// - bit 3: `PerspectivePullModel`
/// - bit 4: `LinearSample`
/// - bit 14: `SampleCoverage`
/// - bit 15: `FixedPosition`
pub(crate) const PS_INPUT_ADDR_UNSAFE: u32 = (1 << 0) | (1 << 3) | (1 << 4) | (1 << 14) | (1 << 15);

/// `DB_SHADER_CONTROL` bits that mandate `1x1 + [PASSTHROUGH, PASSTHROUGH]`:
/// - bit 6: `KILL_ENABLE` (`discard`)
/// - bit 8: `MASK_EXPORT_ENABLE` (`oMask`, mandatory since RADV sets
///   `fragmentShadingRateWithShaderSampleMask = false`)
pub(crate) const DB_SHADER_CONTROL_UNSAFE: u32 = (1 << 6) | (1 << 8);

/// GFX10 `HW_REG_POPS_PACKER` hwreg id (POPS / ROV ordered sections).
pub(crate) const HW_REG_POPS_PACKER: u16 = 25;

/// Minimum interval between periodic `VICTORY_VRS` draw-routing summary logs.
const VRS_STATS_LOG_INTERVAL_SECS: u64 = 30;
/// Check the monotonic clock only once every 4096 draws so the per-draw hot path
/// never invokes a clock syscall.
const VRS_STATS_CHECK_MASK: u64 = 0xfff;
/// Flush per-thread VRS draw stats to the global atomics once per 1024 draws
/// so parallel command recording threads avoid cross-core atomic contention.
const VRS_TLS_FLUSH: u64 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VrsMode {
    /// Completely disabled (default when `VICTORY_VRS` is unset).
    Off,
    /// Forward title `RSSetShadingRate` (slot 124 / newer 0x3f0), clamped to 2x2 max fragment size
    /// and forced to `1x1 + [PASSTHROUGH, PASSTHROUGH]` on blacklisted draws.
    Native,
    /// Apply dynamic `2x2` (`[PASSTHROUGH, PASSTHROUGH]`) to non-blacklisted draws with
    /// `BlendEnable && !DepthWrite && DepthEnable && !screen_pass()`, honoring native rate elsewhere.
    Blended,
    /// Apply dynamic `1x2` (`[PASSTHROUGH, PASSTHROUGH]`) to non-blacklisted opaque draws
    /// (`!BlendEnable && DepthWrite && !screen_pass()`), preserving native `2x2` and honoring
    /// native rate on non-opaque draws.
    Opaque1x2,
    /// Apply dynamic `2x1` (`[PASSTHROUGH, PASSTHROUGH]`) to non-blacklisted opaque draws
    /// (`!BlendEnable && DepthWrite && !screen_pass()`), preserving native `2x2` and honoring
    /// native rate on non-opaque draws.
    Opaque2x1,
    /// Apply dynamic `2x2` (`[PASSTHROUGH, PASSTHROUGH]`) to all
    /// non-blacklisted opaque draws (`!BlendEnable && DepthWrite && !screen_pass()`), honoring
    /// native rate elsewhere.
    ForceOpaque2x2,
    /// Hybrid mode: apply dynamic `1x2` (`[PASSTHROUGH, PASSTHROUGH]`) to non-blacklisted
    /// opaque or blended draws unless the title already requested `2x2`, honoring clamped native
    /// rate elsewhere.
    Opaque1x2Blended1x2,
    /// Hybrid mode: apply dynamic `2x2` (`[PASSTHROUGH, PASSTHROUGH]`) to non-blacklisted
    /// blended draws, and `1x2` (`[PASSTHROUGH, PASSTHROUGH]`) to non-blacklisted opaque draws
    /// unless the title already requested `2x2`, honoring clamped native rate elsewhere.
    Opaque1x2Blended2x2,
    /// Aggressive mode: apply dynamic `2x2` (`[PASSTHROUGH, PASSTHROUGH]`) to all
    /// non-blacklisted opaque or blended draws, honoring clamped native rate elsewhere.
    ForceOpaque2x2Blended2x2,
}

impl VrsMode {
    pub(crate) fn parse(raw: Option<&str>) -> Self {
        let Some(s) = raw else {
            return Self::Off;
        };
        let trimmed = s.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("off")
            || trimmed == "0"
            || trimmed.eq_ignore_ascii_case("false")
        {
            return Self::Off;
        }
        if trimmed.eq_ignore_ascii_case("native") {
            return Self::Native;
        }
        if trimmed.eq_ignore_ascii_case("blended") {
            return Self::Blended;
        }
        if trimmed.eq_ignore_ascii_case("opaque_1x2") {
            return Self::Opaque1x2;
        }
        if trimmed.eq_ignore_ascii_case("opaque_2x1") {
            return Self::Opaque2x1;
        }
        if trimmed.eq_ignore_ascii_case("force_opaque_2x2") {
            return Self::ForceOpaque2x2;
        }
        if trimmed.eq_ignore_ascii_case("opaque_1x2_blended_1x2") {
            return Self::Opaque1x2Blended1x2;
        }
        if trimmed.eq_ignore_ascii_case("opaque_1x2_blended_2x2") {
            return Self::Opaque1x2Blended2x2;
        }
        if trimmed.eq_ignore_ascii_case("force_opaque_2x2_blended_2x2") {
            return Self::ForceOpaque2x2Blended2x2;
        }
        tracing::warn!(
            value = trimmed,
            "VICTORY_VRS: unknown mode (expected off|native|blended|opaque_1x2|opaque_2x1|force_opaque_2x2|opaque_1x2_blended_1x2|opaque_1x2_blended_2x2|force_opaque_2x2_blended_2x2), defaulting to off"
        );
        Self::Off
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Native => "native",
            Self::Blended => "blended",
            Self::Opaque1x2 => "opaque_1x2",
            Self::Opaque2x1 => "opaque_2x1",
            Self::ForceOpaque2x2 => "force_opaque_2x2",
            Self::Opaque1x2Blended1x2 => "opaque_1x2_blended_1x2",
            Self::Opaque1x2Blended2x2 => "opaque_1x2_blended_2x2",
            Self::ForceOpaque2x2Blended2x2 => "force_opaque_2x2_blended_2x2",
        }
    }
}

/// Active VRS mode from `VICTORY_VRS=off|native|blended|opaque_1x2|opaque_2x1|force_opaque_2x2|opaque_1x2_blended_1x2|opaque_1x2_blended_2x2|force_opaque_2x2_blended_2x2` (default `Off`).
#[inline]
pub(crate) fn mode() -> VrsMode {
    static MODE: OnceLock<VrsMode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let raw = std::env::var("VICTORY_VRS").ok();
        let m = VrsMode::parse(raw.as_deref());
        if m != VrsMode::Off {
            tracing::info!(?m, mode = m.as_str(), "VICTORY_VRS active");
        }
        m
    })
}

/// Host device's D3D12 Variable Shading Rate tier (`0` = unsupported, `1` = Tier 1, `2` = Tier 2).
///
/// Queried once via `D3D12_FEATURE_D3D12_OPTIONS6` when VRS is active so Tier 0 GPUs never
/// call `RSSetShadingRate` and Tier 1 GPUs pass `NULL` combiners per the D3D12 specification.
#[cfg(windows)]
#[inline]
pub(crate) fn device_vrs_tier() -> u32 {
    use windows::Win32::Graphics::Direct3D12::*;
    static TIER: OnceLock<u32> = OnceLock::new();
    *TIER.get_or_init(|| {
        let Some(host) = crate::host::host() else {
            return 0;
        };
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS6::default();
        // SAFETY: valid D3D12_FEATURE_DATA_D3D12_OPTIONS6 query against a live device.
        let ok = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS6,
                (&raw mut o).cast(),
                std::mem::size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS6>() as u32,
            )
        };
        let tier = if ok.is_ok() {
            (o.VariableShadingRateTier.0).max(0) as u32
        } else {
            0
        };
        if tier == 0 {
            tracing::warn!("VICTORY_VRS requested but host GPU reports VariableShadingRateTier=0; disabling VRS");
        } else {
            tracing::info!(
                vrs_tier = tier,
                additional_rates = o.AdditionalShadingRatesSupported.as_bool(),
                "VICTORY_VRS host capability"
            );
        }
        tier
    })
}

/// Classification bucket for periodic lock-free draw-routing statistics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VrsDrawBucket {
    OneByOneUnsafe,
    OneByOneClean,
    OneByTwoOrTwoByOne,
    TwoByTwoNative,
    TwoByTwoForced,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct VrsStatsSnapshot {
    pub(crate) draws_1x1_unsafe: u64,
    pub(crate) draws_1x1_clean: u64,
    pub(crate) draws_1x2_or_2x1: u64,
    pub(crate) draws_2x2_native: u64,
    pub(crate) draws_2x2_forced: u64,
}

impl VrsStatsSnapshot {
    #[inline]
    pub(crate) const fn total(self) -> u64 {
        self.draws_1x1_unsafe
            + self.draws_1x1_clean
            + self.draws_1x2_or_2x1
            + self.draws_2x2_native
            + self.draws_2x2_forced
    }
}

/// Lock-free relaxed atomic draw-routing counters with rate-limited summary logging.
struct VrsStats {
    draws_1x1_unsafe: AtomicU64,
    draws_1x1_clean: AtomicU64,
    draws_1x2_or_2x1: AtomicU64,
    draws_2x2_native: AtomicU64,
    draws_2x2_forced: AtomicU64,
    draws_total: AtomicU64,
    last_log_secs: AtomicU64,
}

static VRS_STATS_START: OnceLock<Instant> = OnceLock::new();
static VRS_STATS: VrsStats = VrsStats::new();

impl VrsStats {
    const fn new() -> Self {
        Self {
            draws_1x1_unsafe: AtomicU64::new(0),
            draws_1x1_clean: AtomicU64::new(0),
            draws_1x2_or_2x1: AtomicU64::new(0),
            draws_2x2_native: AtomicU64::new(0),
            draws_2x2_forced: AtomicU64::new(0),
            draws_total: AtomicU64::new(0),
            last_log_secs: AtomicU64::new(0),
        }
    }

    #[cfg(test)]
    #[inline]
    fn record_bucket(&self, bucket: VrsDrawBucket) -> u64 {
        match bucket {
            VrsDrawBucket::OneByOneUnsafe => {
                self.draws_1x1_unsafe.fetch_add(1, Ordering::Relaxed);
            }
            VrsDrawBucket::OneByOneClean => {
                self.draws_1x1_clean.fetch_add(1, Ordering::Relaxed);
            }
            VrsDrawBucket::OneByTwoOrTwoByOne => {
                self.draws_1x2_or_2x1.fetch_add(1, Ordering::Relaxed);
            }
            VrsDrawBucket::TwoByTwoNative => {
                self.draws_2x2_native.fetch_add(1, Ordering::Relaxed);
            }
            VrsDrawBucket::TwoByTwoForced => {
                self.draws_2x2_forced.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.draws_total.fetch_add(1, Ordering::Relaxed)
    }

    #[inline]
    fn record_batch(&self, counts: [u64; 5], total: u64) -> u64 {
        if counts[0] != 0 {
            self.draws_1x1_unsafe.fetch_add(counts[0], Ordering::Relaxed);
        }
        if counts[1] != 0 {
            self.draws_1x1_clean.fetch_add(counts[1], Ordering::Relaxed);
        }
        if counts[2] != 0 {
            self.draws_1x2_or_2x1.fetch_add(counts[2], Ordering::Relaxed);
        }
        if counts[3] != 0 {
            self.draws_2x2_native.fetch_add(counts[3], Ordering::Relaxed);
        }
        if counts[4] != 0 {
            self.draws_2x2_forced.fetch_add(counts[4], Ordering::Relaxed);
        }
        self.draws_total.fetch_add(total, Ordering::Relaxed)
    }

    #[inline]
    fn record(&self, mode: VrsMode, bucket: VrsDrawBucket) {
        if mode == VrsMode::Off {
            return;
        }
        let idx = match bucket {
            VrsDrawBucket::OneByOneUnsafe => 0,
            VrsDrawBucket::OneByOneClean => 1,
            VrsDrawBucket::OneByTwoOrTwoByOne => 2,
            VrsDrawBucket::TwoByTwoNative => 3,
            VrsDrawBucket::TwoByTwoForced => 4,
        };
        thread_local! {
            static LOCAL_COUNTS: Cell<[u64; 5]> = const { Cell::new([0; 5]) };
            static LOCAL_TOTAL: Cell<u64> = const { Cell::new(0) };
        }
        let mut flush: Option<([u64; 5], u64)> = None;
        LOCAL_COUNTS.with(|c| {
            let mut arr = c.get();
            arr[idx] += 1;
            LOCAL_TOTAL.with(|t| {
                let next = t.get() + 1;
                if next >= VRS_TLS_FLUSH {
                    flush = Some((arr, next));
                    c.set([0; 5]);
                    t.set(0);
                } else {
                    c.set(arr);
                    t.set(next);
                }
            });
        });
        if let Some((counts, total)) = flush {
            let prev = self.record_batch(counts, total);
            if ((prev ^ (prev + total)) & !VRS_STATS_CHECK_MASK) != 0 || prev == 0 {
                self.maybe_log(mode);
            }
        }
    }

    fn snapshot(&self) -> VrsStatsSnapshot {
        VrsStatsSnapshot {
            draws_1x1_unsafe: self.draws_1x1_unsafe.load(Ordering::Relaxed),
            draws_1x1_clean: self.draws_1x1_clean.load(Ordering::Relaxed),
            draws_1x2_or_2x1: self.draws_1x2_or_2x1.load(Ordering::Relaxed),
            draws_2x2_native: self.draws_2x2_native.load(Ordering::Relaxed),
            draws_2x2_forced: self.draws_2x2_forced.load(Ordering::Relaxed),
        }
    }

    fn try_claim_log_window(&self, elapsed_secs: u64) -> bool {
        let prev = self.last_log_secs.load(Ordering::Relaxed);
        elapsed_secs.saturating_sub(prev) >= VRS_STATS_LOG_INTERVAL_SECS
            && self
                .last_log_secs
                .compare_exchange(prev, elapsed_secs, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
    }

    #[cold]
    #[inline(never)]
    fn maybe_log(&self, mode: VrsMode) {
        let start = VRS_STATS_START.get_or_init(Instant::now);
        let elapsed = start.elapsed().as_secs();
        if self.try_claim_log_window(elapsed) {
            let s = self.snapshot();
            let total = s.total();
            tracing::info!(
                mode = mode.as_str(),
                elapsed_s = elapsed,
                total,
                draws_1x1_unsafe = s.draws_1x1_unsafe,
                draws_1x1_clean = s.draws_1x1_clean,
                draws_1x2_or_2x1 = s.draws_1x2_or_2x1,
                draws_2x2_native = s.draws_2x2_native,
                draws_2x2_forced = s.draws_2x2_forced,
                "VICTORY_VRS draw stats: 1x1_unsafe={} 1x1_clean={} 1x2_or_2x1={} 2x2_native={} 2x2_forced={}",
                s.draws_1x1_unsafe,
                s.draws_1x1_clean,
                s.draws_1x2_or_2x1,
                s.draws_2x2_native,
                s.draws_2x2_forced,
            );
        }
    }
}

/// Packs `(base, combiners)` into a single `u64` word by value so stack-allocated
/// title combiner pointers (`[rsp+0x110]`) are never retained across threads.
#[inline]
pub(crate) fn pack_shading_rate(base: u32, combiners: Option<[u32; 2]>) -> u64 {
    match combiners {
        Some([c0, c1]) => {
            u64::from(base & 0xffff)
                | (1u64 << 16)
                | (u64::from(c0 & 0xffff) << 24)
                | (u64::from(c1 & 0xffff) << 40)
        }
        None => u64::from(base & 0xffff),
    }
}

/// Unpacks a value-copied shading-rate word recorded by [`pack_shading_rate`].
#[inline]
pub(crate) fn unpack_shading_rate(word: u64) -> (u32, Option<[u32; 2]>) {
    let base = (word & 0xffff) as u32;
    let combiners = if (word >> 16) & 1 != 0 {
        Some([
            ((word >> 24) & 0xffff) as u32,
            ((word >> 40) & 0xffff) as u32,
        ])
    } else {
        None
    };
    (base, combiners)
}

/// Clamps any `4x` axis to `2x` for RDNA3 (`maxFragmentSize = 2x2`) and sanitizes unknown
/// shading-rate bits / out-of-range combiners.
#[inline]
pub(crate) fn clamp_rdna3(rate: u32, combiners: [u32; 2]) -> (u32, [u32; 2]) {
    let clamped_rate = if (rate & !0xf) != 0 {
        SHADING_RATE_1X1
    } else {
        let x = ((rate >> 2) & 0x3).min(1);
        let y = (rate & 0x3).min(1);
        (x << 2) | y
    };
    let clamped_comb = [
        if combiners[0] <= COMBINER_MAX_VALID {
            combiners[0]
        } else {
            COMBINER_PASSTHROUGH
        },
        if combiners[1] <= COMBINER_MAX_VALID {
            combiners[1]
        } else {
            COMBINER_PASSTHROUGH
        },
    ];
    (clamped_rate, clamped_comb)
}

/// Pure header-bit check for mandatory `1x1` pixel shader safety conditions.
#[inline]
pub(crate) fn ps_header_vrs_unsafe(
    input_addr: u32,
    db_shader_control: u32,
    writes_uav: bool,
    has_pops: bool,
) -> bool {
    (input_addr & PS_INPUT_ADDR_UNSAFE) != 0
        || (db_shader_control & DB_SHADER_CONTROL_UNSAFE) != 0
        || writes_uav
        || has_pops
}

/// Computes the effective `(shading_rate, combiners)` and its stats bucket in one pass.
///
/// Safety contract: whenever `draw_unsafe` is true, ALWAYS returns
/// `(SHADING_RATE_1X1, [COMBINER_PASSTHROUGH, COMBINER_PASSTHROUGH])` so neither a coarse
/// base rate nor an `OVERRIDE`/`MAX`/`SUM` combiner can remain active.
#[inline]
pub(crate) fn classify_shading_rate(
    mode: VrsMode,
    title: (u32, [u32; 2]),
    draw_unsafe: bool,
    is_blended: bool,
    is_opaque: bool,
) -> ((u32, [u32; 2]), VrsDrawBucket) {
    if mode == VrsMode::Off || draw_unsafe {
        return (DEFAULT_SHADING_RATE, VrsDrawBucket::OneByOneUnsafe);
    }
    let clamped = clamp_rdna3(title.0, title.1);
    let keep = [COMBINER_PASSTHROUGH, COMBINER_PASSTHROUGH];
    let (desired, forced_2x2) = match mode {
        VrsMode::Off => (DEFAULT_SHADING_RATE, false),
        VrsMode::Native => (clamped, false),
        VrsMode::Blended => {
            if is_blended {
                ((SHADING_RATE_2X2, keep), clamped.0 != SHADING_RATE_2X2)
            } else {
                (clamped, false)
            }
        }
        VrsMode::Opaque1x2 => {
            if is_opaque && clamped.0 != SHADING_RATE_2X2 {
                ((SHADING_RATE_1X2, keep), false)
            } else {
                (clamped, false)
            }
        }
        VrsMode::Opaque2x1 => {
            if is_opaque && clamped.0 != SHADING_RATE_2X2 {
                ((SHADING_RATE_2X1, keep), false)
            } else {
                (clamped, false)
            }
        }
        VrsMode::ForceOpaque2x2 => {
            if is_opaque {
                ((SHADING_RATE_2X2, keep), clamped.0 != SHADING_RATE_2X2)
            } else {
                (clamped, false)
            }
        }
        VrsMode::Opaque1x2Blended1x2 => {
            if (is_opaque || is_blended) && clamped.0 != SHADING_RATE_2X2 {
                ((SHADING_RATE_1X2, keep), false)
            } else {
                (clamped, false)
            }
        }
        VrsMode::Opaque1x2Blended2x2 => {
            if is_blended {
                ((SHADING_RATE_2X2, keep), clamped.0 != SHADING_RATE_2X2)
            } else if is_opaque && clamped.0 != SHADING_RATE_2X2 {
                ((SHADING_RATE_1X2, keep), false)
            } else {
                (clamped, false)
            }
        }
        VrsMode::ForceOpaque2x2Blended2x2 => {
            if is_opaque || is_blended {
                ((SHADING_RATE_2X2, keep), clamped.0 != SHADING_RATE_2X2)
            } else {
                (clamped, false)
            }
        }
    };
    let bucket = match desired.0 {
        SHADING_RATE_1X1 => VrsDrawBucket::OneByOneClean,
        SHADING_RATE_1X2 | SHADING_RATE_2X1 => VrsDrawBucket::OneByTwoOrTwoByOne,
        SHADING_RATE_2X2 => {
            if forced_2x2 {
                VrsDrawBucket::TwoByTwoForced
            } else {
                VrsDrawBucket::TwoByTwoNative
            }
        }
        _ => VrsDrawBucket::OneByOneClean,
    };
    (desired, bucket)
}

/// Computes the effective `(shading_rate, combiners)` to emit on the host command list.
///
/// Safety contract: whenever `draw_unsafe` is true, ALWAYS returns
/// `(SHADING_RATE_1X1, [COMBINER_PASSTHROUGH, COMBINER_PASSTHROUGH])` so neither a coarse
/// base rate nor an `OVERRIDE`/`MAX`/`SUM` combiner can remain active.
#[cfg(test)]
#[inline]
pub(crate) fn effective_shading_rate(
    mode: VrsMode,
    title: (u32, [u32; 2]),
    draw_unsafe: bool,
    is_blended: bool,
    is_opaque: bool,
) -> (u32, [u32; 2]) {
    classify_shading_rate(mode, title, draw_unsafe, is_blended, is_opaque).0
}

/// Per-command-list VRS state tracking title-requested vs host-emitted shading rates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VrsTracker {
    pub(crate) title_shading_rate: (u32, [u32; 2]),
    pub(crate) emitted_shading_rate: (u32, [u32; 2]),
}

impl Default for VrsTracker {
    fn default() -> Self {
        Self {
            title_shading_rate: DEFAULT_SHADING_RATE,
            emitted_shading_rate: DEFAULT_SHADING_RATE,
        }
    }
}

impl VrsTracker {
    /// Updates the title's requested shading rate. Returns `true` if it changed.
    #[inline]
    pub(crate) fn set_title(&mut self, base: u32, combiners: [u32; 2]) -> bool {
        let next = (base, combiners);
        let changed = self.title_shading_rate != next;
        self.title_shading_rate = next;
        changed
    }

    /// Resolves the effective shading rate for an upcoming draw. Returns `Some(rate)`
    /// only when the host command list needs an `RSSetShadingRate` call.
    #[cfg(test)]
    #[inline]
    pub(crate) fn resolve_for_draw(
        &mut self,
        mode: VrsMode,
        draw_unsafe: bool,
        is_blended: bool,
        is_opaque: bool,
    ) -> Option<(u32, [u32; 2])> {
        self.resolve_for_draw_tier(mode, 2, draw_unsafe, is_blended, is_opaque)
    }

    /// Resolves the effective shading rate for an upcoming draw, respecting the host
    /// device's D3D12 VRS tier (`1` ignores combiners so deduplication stays exact).
    #[inline]
    pub(crate) fn resolve_for_draw_tier(
        &mut self,
        mode: VrsMode,
        tier: u32,
        draw_unsafe: bool,
        is_blended: bool,
        is_opaque: bool,
    ) -> Option<(u32, [u32; 2])> {
        if mode == VrsMode::Off || tier == 0 {
            return None;
        }
        let (mut desired, bucket) = classify_shading_rate(
            mode,
            self.title_shading_rate,
            draw_unsafe,
            is_blended,
            is_opaque,
        );
        if tier == 1 {
            desired.1 = [COMBINER_PASSTHROUGH, COMBINER_PASSTHROUGH];
        }
        VRS_STATS.record(mode, bucket);
        if desired != self.emitted_shading_rate {
            self.emitted_shading_rate = desired;
            Some(desired)
        } else {
            None
        }
    }

    /// Returns `Some(DEFAULT_SHADING_RATE)` if the host list currently has a non-default
    /// rate active and must be reset to `1x1 + [PASSTHROUGH, PASSTHROUGH]` (e.g. before
    /// an internal host pass).
    #[inline]
    pub(crate) fn reset_host_to_default(&mut self) -> Option<(u32, [u32; 2])> {
        if self.emitted_shading_rate != DEFAULT_SHADING_RATE {
            self.emitted_shading_rate = DEFAULT_SHADING_RATE;
            Some(DEFAULT_SHADING_RATE)
        } else {
            None
        }
    }

    /// After a command-list cut (`State::replay`), the new host command list starts at
    /// D3D12 default `1x1 + [PASSTHROUGH, PASSTHROUGH]`, while the title state persists.
    #[inline]
    pub(crate) fn on_host_list_cut(&mut self) {
        self.emitted_shading_rate = DEFAULT_SHADING_RATE;
    }

    /// Command-list reset: clears both title and emitted shading rates back to `1x1 + KEEP/KEEP`.
    #[cfg(test)]
    #[inline]
    pub(crate) fn reset(&mut self) {
        self.title_shading_rate = DEFAULT_SHADING_RATE;
        self.emitted_shading_rate = DEFAULT_SHADING_RATE;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_parsing_defaults_to_off() {
        assert_eq!(VrsMode::parse(None), VrsMode::Off);
        assert_eq!(VrsMode::parse(Some("")), VrsMode::Off);
        assert_eq!(VrsMode::parse(Some("off")), VrsMode::Off);
        assert_eq!(VrsMode::parse(Some("0")), VrsMode::Off);
        assert_eq!(VrsMode::parse(Some("unknown")), VrsMode::Off);
        assert_eq!(VrsMode::parse(Some("native")), VrsMode::Native);
        assert_eq!(VrsMode::parse(Some("NATIVE")), VrsMode::Native);
        assert_eq!(VrsMode::parse(Some("blended")), VrsMode::Blended);
        assert_eq!(VrsMode::parse(Some("opaque_1x2")), VrsMode::Opaque1x2);
        assert_eq!(VrsMode::parse(Some("OPAQUE_1X2")), VrsMode::Opaque1x2);
        assert_eq!(VrsMode::parse(Some("opaque_2x1")), VrsMode::Opaque2x1);
        assert_eq!(VrsMode::parse(Some("OPAQUE_2X1")), VrsMode::Opaque2x1);
        assert_eq!(
            VrsMode::parse(Some("force_opaque_2x2")),
            VrsMode::ForceOpaque2x2
        );
        assert_eq!(
            VrsMode::parse(Some("opaque_1x2_blended_1x2")),
            VrsMode::Opaque1x2Blended1x2
        );
        assert_eq!(
            VrsMode::parse(Some("OPAQUE_1X2_BLENDED_1X2")),
            VrsMode::Opaque1x2Blended1x2
        );
        assert_eq!(
            VrsMode::parse(Some("opaque_1x2_blended_2x2")),
            VrsMode::Opaque1x2Blended2x2
        );
        assert_eq!(
            VrsMode::parse(Some("OPAQUE_1X2_BLENDED_2X2")),
            VrsMode::Opaque1x2Blended2x2
        );
        assert_eq!(
            VrsMode::parse(Some("force_opaque_2x2_blended_2x2")),
            VrsMode::ForceOpaque2x2Blended2x2
        );
        assert_eq!(
            VrsMode::parse(Some("FORCE_OPAQUE_2X2_BLENDED_2X2")),
            VrsMode::ForceOpaque2x2Blended2x2
        );
        assert_eq!(
            VrsMode::Opaque1x2Blended1x2.as_str(),
            "opaque_1x2_blended_1x2"
        );
        assert_eq!(
            VrsMode::Opaque1x2Blended2x2.as_str(),
            "opaque_1x2_blended_2x2"
        );
        assert_eq!(
            VrsMode::ForceOpaque2x2Blended2x2.as_str(),
            "force_opaque_2x2_blended_2x2"
        );
    }

    #[test]
    fn value_copy_packing_survives_stack_mutation() {
        let mut stack_combiners = [1u32, 4u32];
        let packed = pack_shading_rate(SHADING_RATE_2X2, Some(stack_combiners));
        // Overwrite the original stack buffer as RAGE 9 does after slot-124 returns.
        stack_combiners[0] = 0xdead;
        stack_combiners[1] = 0xbeef;
        assert_eq!(stack_combiners, [0xdead, 0xbeef]);
        assert_eq!(
            unpack_shading_rate(packed),
            (SHADING_RATE_2X2, Some([1, 4]))
        );
        assert_eq!(
            unpack_shading_rate(pack_shading_rate(SHADING_RATE_1X2, None)),
            (SHADING_RATE_1X2, None)
        );
    }

    #[test]
    fn clamps_4x_axes_to_2x_and_sanitizes_invalid_values() {
        const SHADING_RATE_2X4: u32 = 0x6;
        const SHADING_RATE_4X2: u32 = 0x9;
        const SHADING_RATE_4X4: u32 = 0xa;

        assert_eq!(
            clamp_rdna3(SHADING_RATE_1X1, [0, 0]),
            (SHADING_RATE_1X1, [0, 0])
        );
        assert_eq!(
            clamp_rdna3(SHADING_RATE_1X2, [1, 2]),
            (SHADING_RATE_1X2, [1, 2])
        );
        assert_eq!(
            clamp_rdna3(SHADING_RATE_2X1, [3, 4]),
            (SHADING_RATE_2X1, [3, 4])
        );
        assert_eq!(
            clamp_rdna3(SHADING_RATE_2X2, [1, 1]),
            (SHADING_RATE_2X2, [1, 1])
        );
        assert_eq!(
            clamp_rdna3(SHADING_RATE_2X4, [1, 3]),
            (SHADING_RATE_2X2, [1, 3])
        );
        assert_eq!(
            clamp_rdna3(SHADING_RATE_4X2, [2, 1]),
            (SHADING_RATE_2X2, [2, 1])
        );
        assert_eq!(
            clamp_rdna3(SHADING_RATE_4X4, [4, 4]),
            (SHADING_RATE_2X2, [4, 4])
        );
        // Unknown high rate bits fall back safely to 1x1; invalid combiners clamp to PASSTHROUGH.
        assert_eq!(
            clamp_rdna3(0x105, [9, 99]),
            (
                SHADING_RATE_1X1,
                [COMBINER_PASSTHROUGH, COMBINER_PASSTHROUGH]
            )
        );
    }

    #[test]
    fn every_blacklist_bit_forces_1x1_and_passthrough_combiners() {
        let aggressive_title = (SHADING_RATE_2X2, [1, 3]); // 2x2 + [OVERRIDE, MAX]
        let unsafe_ps_cases = [
            (
                "PerspectiveSample",
                ps_header_vrs_unsafe(1 << 0, 0, false, false),
            ),
            (
                "PerspectivePullModel",
                ps_header_vrs_unsafe(1 << 3, 0, false, false),
            ),
            (
                "LinearSample",
                ps_header_vrs_unsafe(1 << 4, 0, false, false),
            ),
            (
                "SampleCoverage",
                ps_header_vrs_unsafe(1 << 14, 0, false, false),
            ),
            (
                "FixedPosition",
                ps_header_vrs_unsafe(1 << 15, 0, false, false),
            ),
            (
                "KILL_ENABLE(discard)",
                ps_header_vrs_unsafe(0, 1 << 6, false, false),
            ),
            (
                "MASK_EXPORT_ENABLE(oMask)",
                ps_header_vrs_unsafe(0, 1 << 8, false, false),
            ),
            ("UAV store/atomic", ps_header_vrs_unsafe(0, 0, true, false)),
            ("POPS packer", ps_header_vrs_unsafe(0, 0, false, true)),
        ];
        for (name, unsafe_flag) in unsafe_ps_cases {
            assert!(unsafe_flag, "blacklist bit {name} must mark ps_vrs_unsafe");
            for mode in [
                VrsMode::Native,
                VrsMode::Blended,
                VrsMode::Opaque1x2,
                VrsMode::Opaque2x1,
                VrsMode::ForceOpaque2x2,
                VrsMode::Opaque1x2Blended1x2,
                VrsMode::Opaque1x2Blended2x2,
                VrsMode::ForceOpaque2x2Blended2x2,
            ] {
                assert_eq!(
                    classify_shading_rate(mode, aggressive_title, unsafe_flag, true, true),
                    (DEFAULT_SHADING_RATE, VrsDrawBucket::OneByOneUnsafe),
                    "mode {mode:?} + {name} must force 1x1 + [PASSTHROUGH, PASSTHROUGH]"
                );
            }
        }
        // Safe non-sample barycentrics (PerspectiveCenter, PerspectiveCentroid, LinearCenter,
        // LinearCentroid, Position xyzw, FrontFace) must NOT trigger the PS header blacklist.
        let safe_input_addr = (1 << 1) | (1 << 2) | (1 << 5) | (1 << 6) | (0xf << 8) | (1 << 12);
        assert!(!ps_header_vrs_unsafe(
            safe_input_addr,
            1 << 12,
            false,
            false
        ));
    }

    #[test]
    fn modes_apply_blended_and_force_opaque_2x2_and_track_resets() {
        let mut tracker = VrsTracker::default();
        assert_eq!(tracker.title_shading_rate, DEFAULT_SHADING_RATE);
        assert_eq!(tracker.emitted_shading_rate, DEFAULT_SHADING_RATE);

        // Title sets 4x4 + [OVERRIDE, PASSTHROUGH] -> clamped to 2x2 + [OVERRIDE, PASSTHROUGH]
        assert!(tracker.set_title(0xa, [1, 0]));
        assert!(!tracker.set_title(0xa, [1, 0]));
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Native, false, false, false),
            Some((SHADING_RATE_2X2, [1, 0]))
        );
        // Deduplicated when unchanged
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Native, false, false, false),
            None
        );
        // Blacklisted draw forces 1x1 + [PASSTHROUGH, PASSTHROUGH]
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Native, true, true, true),
            Some(DEFAULT_SHADING_RATE)
        );
        // Next safe draw re-emits clamped title rate
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Native, false, false, false),
            Some((SHADING_RATE_2X2, [1, 0]))
        );

        // Command-list cut preserves title state but resets emitted host state so next draw re-emits
        tracker.on_host_list_cut();
        assert_eq!(tracker.emitted_shading_rate, DEFAULT_SHADING_RATE);
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Native, false, false, false),
            Some((SHADING_RATE_2X2, [1, 0]))
        );

        // Command-list reset clears BOTH title and emitted state
        tracker.reset();
        assert_eq!(tracker.title_shading_rate, DEFAULT_SHADING_RATE);
        assert_eq!(tracker.emitted_shading_rate, DEFAULT_SHADING_RATE);

        // Blended mode: 2x2 + KEEP/KEEP on safe blended draw, 1x1 + KEEP/KEEP on opaque/unsafe
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Blended, false, true, false),
            Some((
                SHADING_RATE_2X2,
                [COMBINER_PASSTHROUGH, COMBINER_PASSTHROUGH]
            ))
        );
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Blended, false, false, true),
            Some(DEFAULT_SHADING_RATE)
        );

        // ForceOpaque2x2 mode: 2x2 + KEEP/KEEP on safe opaque draw, 1x1 on blended/unsafe
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::ForceOpaque2x2, false, false, true),
            Some((
                SHADING_RATE_2X2,
                [COMBINER_PASSTHROUGH, COMBINER_PASSTHROUGH]
            ))
        );
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::ForceOpaque2x2, true, false, true),
            Some(DEFAULT_SHADING_RATE)
        );
    }

    #[test]
    fn opaque_1x2_and_2x1_modes_preserve_native_2x2_and_fallback_on_non_opaque() {
        let keep = [COMBINER_PASSTHROUGH, COMBINER_PASSTHROUGH];
        let native_2x2 = (SHADING_RATE_2X2, [1, 0]);
        let native_4x4 = (0xa, [1, 0]);
        let native_2x1 = (SHADING_RATE_2X1, [1, 0]);
        let native_1x2 = (SHADING_RATE_1X2, [1, 0]);

        // Opaque draws with non-2x2 title rates emit 1x2 / 2x1 + [PASSTHROUGH, PASSTHROUGH].
        assert_eq!(
            effective_shading_rate(VrsMode::Opaque1x2, DEFAULT_SHADING_RATE, false, false, true),
            (SHADING_RATE_1X2, keep)
        );
        assert_eq!(
            effective_shading_rate(VrsMode::Opaque1x2, native_2x1, false, false, true),
            (SHADING_RATE_1X2, keep)
        );
        assert_eq!(
            effective_shading_rate(VrsMode::Opaque2x1, DEFAULT_SHADING_RATE, false, false, true),
            (SHADING_RATE_2X1, keep)
        );
        assert_eq!(
            effective_shading_rate(VrsMode::Opaque2x1, native_1x2, false, false, true),
            (SHADING_RATE_2X1, keep)
        );

        // Native 2x2 (and 4x4 clamped to 2x2) is preserved rather than refined to 1x2 or 2x1.
        for mode in [VrsMode::Opaque1x2, VrsMode::Opaque2x1] {
            assert_eq!(
                effective_shading_rate(mode, native_2x2, false, false, true),
                native_2x2
            );
            assert_eq!(
                effective_shading_rate(mode, native_4x4, false, false, true),
                native_2x2
            );

            // Non-opaque draws (blended or non-blended) honor title shading rate (same as Native).
            for is_blended in [false, true] {
                assert_eq!(
                    effective_shading_rate(mode, DEFAULT_SHADING_RATE, false, is_blended, false),
                    DEFAULT_SHADING_RATE
                );
                assert_eq!(
                    effective_shading_rate(mode, native_2x1, false, is_blended, false),
                    native_2x1
                );
                assert_eq!(
                    effective_shading_rate(mode, native_2x2, false, is_blended, false),
                    native_2x2
                );
            }

            // Blacklisted draws ALWAYS force 1x1 + [PASSTHROUGH, PASSTHROUGH].
            assert_eq!(
                effective_shading_rate(mode, native_2x2, true, false, true),
                DEFAULT_SHADING_RATE
            );
            assert_eq!(
                effective_shading_rate(mode, DEFAULT_SHADING_RATE, true, false, true),
                DEFAULT_SHADING_RATE
            );
        }

        // Tracker transitions and deduplication for Opaque1x2 and Opaque2x1.
        let mut tracker = VrsTracker::default();
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Opaque1x2, false, false, true),
            Some((SHADING_RATE_1X2, keep))
        );
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Opaque1x2, false, false, true),
            None
        );
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Opaque1x2, true, false, true),
            Some(DEFAULT_SHADING_RATE)
        );
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Opaque2x1, false, false, true),
            Some((SHADING_RATE_2X1, keep))
        );
        tracker.set_title(SHADING_RATE_2X2, [1, 0]);
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Opaque2x1, false, false, true),
            Some(native_2x2)
        );
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Opaque2x1, false, true, false),
            None
        );
    }

    #[test]
    fn storm_targeted_modes_route_opaque_blended_and_other_draws() {
        let keep = [COMBINER_PASSTHROUGH, COMBINER_PASSTHROUGH];
        let native_2x2 = (SHADING_RATE_2X2, [1, 0]);
        let native_4x4 = (0xa, [1, 0]);
        let native_2x1 = (SHADING_RATE_2X1, [2, 3]);

        // 1) Opaque1x2Blended1x2: opaque or blended -> 1x2 + KEEP/KEEP unless title requested 2x2;
        //    elsewhere -> clamped title shading rate.
        for (is_blended, is_opaque) in [(false, true), (true, false), (true, true)] {
            assert_eq!(
                classify_shading_rate(
                    VrsMode::Opaque1x2Blended1x2,
                    DEFAULT_SHADING_RATE,
                    false,
                    is_blended,
                    is_opaque,
                ),
                ((SHADING_RATE_1X2, keep), VrsDrawBucket::OneByTwoOrTwoByOne)
            );
            assert_eq!(
                classify_shading_rate(
                    VrsMode::Opaque1x2Blended1x2,
                    native_2x1,
                    false,
                    is_blended,
                    is_opaque,
                ),
                ((SHADING_RATE_1X2, keep), VrsDrawBucket::OneByTwoOrTwoByOne)
            );
            assert_eq!(
                classify_shading_rate(
                    VrsMode::Opaque1x2Blended1x2,
                    native_2x2,
                    false,
                    is_blended,
                    is_opaque,
                ),
                (native_2x2, VrsDrawBucket::TwoByTwoNative)
            );
            assert_eq!(
                classify_shading_rate(
                    VrsMode::Opaque1x2Blended1x2,
                    native_4x4,
                    false,
                    is_blended,
                    is_opaque,
                ),
                (native_2x2, VrsDrawBucket::TwoByTwoNative)
            );
        }
        assert_eq!(
            classify_shading_rate(
                VrsMode::Opaque1x2Blended1x2,
                DEFAULT_SHADING_RATE,
                false,
                false,
                false,
            ),
            (DEFAULT_SHADING_RATE, VrsDrawBucket::OneByOneClean)
        );
        assert_eq!(
            classify_shading_rate(
                VrsMode::Opaque1x2Blended1x2,
                native_2x1,
                false,
                false,
                false
            ),
            (native_2x1, VrsDrawBucket::OneByTwoOrTwoByOne)
        );
        assert_eq!(
            classify_shading_rate(
                VrsMode::Opaque1x2Blended1x2,
                native_4x4,
                false,
                false,
                false
            ),
            (native_2x2, VrsDrawBucket::TwoByTwoNative)
        );

        // 2) Opaque1x2Blended2x2: blended -> 2x2 + KEEP/KEEP; else opaque -> honor native 2x2 or
        //    emit 1x2 + KEEP/KEEP; elsewhere -> clamped title shading rate.
        assert_eq!(
            classify_shading_rate(
                VrsMode::Opaque1x2Blended2x2,
                DEFAULT_SHADING_RATE,
                false,
                true,
                false,
            ),
            ((SHADING_RATE_2X2, keep), VrsDrawBucket::TwoByTwoForced)
        );
        assert_eq!(
            classify_shading_rate(VrsMode::Opaque1x2Blended2x2, native_2x1, false, true, true),
            ((SHADING_RATE_2X2, keep), VrsDrawBucket::TwoByTwoForced)
        );
        assert_eq!(
            classify_shading_rate(VrsMode::Opaque1x2Blended2x2, native_2x2, false, true, false),
            ((SHADING_RATE_2X2, keep), VrsDrawBucket::TwoByTwoNative)
        );
        assert_eq!(
            classify_shading_rate(
                VrsMode::Opaque1x2Blended2x2,
                DEFAULT_SHADING_RATE,
                false,
                false,
                true,
            ),
            ((SHADING_RATE_1X2, keep), VrsDrawBucket::OneByTwoOrTwoByOne)
        );
        assert_eq!(
            classify_shading_rate(VrsMode::Opaque1x2Blended2x2, native_2x2, false, false, true),
            (native_2x2, VrsDrawBucket::TwoByTwoNative)
        );
        assert_eq!(
            classify_shading_rate(VrsMode::Opaque1x2Blended2x2, native_4x4, false, false, true),
            (native_2x2, VrsDrawBucket::TwoByTwoNative)
        );
        assert_eq!(
            classify_shading_rate(
                VrsMode::Opaque1x2Blended2x2,
                native_2x1,
                false,
                false,
                false
            ),
            (native_2x1, VrsDrawBucket::OneByTwoOrTwoByOne)
        );
        assert_eq!(
            classify_shading_rate(
                VrsMode::Opaque1x2Blended2x2,
                DEFAULT_SHADING_RATE,
                false,
                false,
                false,
            ),
            (DEFAULT_SHADING_RATE, VrsDrawBucket::OneByOneClean)
        );

        // 3) ForceOpaque2x2Blended2x2: opaque || blended -> 2x2 + KEEP/KEEP; elsewhere -> clamped title.
        for (is_blended, is_opaque) in [(false, true), (true, false), (true, true)] {
            assert_eq!(
                classify_shading_rate(
                    VrsMode::ForceOpaque2x2Blended2x2,
                    DEFAULT_SHADING_RATE,
                    false,
                    is_blended,
                    is_opaque,
                ),
                ((SHADING_RATE_2X2, keep), VrsDrawBucket::TwoByTwoForced)
            );
            assert_eq!(
                classify_shading_rate(
                    VrsMode::ForceOpaque2x2Blended2x2,
                    native_2x1,
                    false,
                    is_blended,
                    is_opaque,
                ),
                ((SHADING_RATE_2X2, keep), VrsDrawBucket::TwoByTwoForced)
            );
            assert_eq!(
                classify_shading_rate(
                    VrsMode::ForceOpaque2x2Blended2x2,
                    native_4x4,
                    false,
                    is_blended,
                    is_opaque,
                ),
                ((SHADING_RATE_2X2, keep), VrsDrawBucket::TwoByTwoNative)
            );
        }
        assert_eq!(
            classify_shading_rate(
                VrsMode::ForceOpaque2x2Blended2x2,
                DEFAULT_SHADING_RATE,
                false,
                false,
                false,
            ),
            (DEFAULT_SHADING_RATE, VrsDrawBucket::OneByOneClean)
        );
        assert_eq!(
            classify_shading_rate(
                VrsMode::ForceOpaque2x2Blended2x2,
                native_2x1,
                false,
                false,
                false,
            ),
            (native_2x1, VrsDrawBucket::OneByTwoOrTwoByOne)
        );

        // Mandatory blacklist safety across all 3 new modes regardless of title/opaque/blended flags.
        for mode in [
            VrsMode::Opaque1x2Blended1x2,
            VrsMode::Opaque1x2Blended2x2,
            VrsMode::ForceOpaque2x2Blended2x2,
        ] {
            for title in [DEFAULT_SHADING_RATE, native_2x1, native_2x2, native_4x4] {
                for is_blended in [false, true] {
                    for is_opaque in [false, true] {
                        assert_eq!(
                            classify_shading_rate(mode, title, true, is_blended, is_opaque),
                            (DEFAULT_SHADING_RATE, VrsDrawBucket::OneByOneUnsafe),
                            "blacklist must force 1x1 + KEEP/KEEP for {mode:?}"
                        );
                    }
                }
            }
        }

        // Tracker transitions for Opaque1x2Blended2x2.
        let mut tracker = VrsTracker::default();
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Opaque1x2Blended2x2, false, false, true),
            Some((SHADING_RATE_1X2, keep))
        );
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Opaque1x2Blended2x2, false, true, false),
            Some((SHADING_RATE_2X2, keep))
        );
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Opaque1x2Blended2x2, false, true, false),
            None
        );
        assert_eq!(
            tracker.resolve_for_draw(VrsMode::Opaque1x2Blended2x2, true, true, false),
            Some(DEFAULT_SHADING_RATE)
        );
    }

    #[test]
    fn vrs_stats_counters_and_30s_rate_limit() {
        let stats = VrsStats::new();
        stats.record_bucket(VrsDrawBucket::OneByOneUnsafe);
        stats.record_bucket(VrsDrawBucket::OneByOneClean);
        stats.record_bucket(VrsDrawBucket::OneByOneClean);
        stats.record_bucket(VrsDrawBucket::OneByTwoOrTwoByOne);
        stats.record_bucket(VrsDrawBucket::OneByTwoOrTwoByOne);
        stats.record_bucket(VrsDrawBucket::OneByTwoOrTwoByOne);
        stats.record_bucket(VrsDrawBucket::TwoByTwoNative);
        stats.record_bucket(VrsDrawBucket::TwoByTwoForced);
        stats.record_bucket(VrsDrawBucket::TwoByTwoForced);

        let snap = stats.snapshot();
        assert_eq!(snap.draws_1x1_unsafe, 1);
        assert_eq!(snap.draws_1x1_clean, 2);
        assert_eq!(snap.draws_1x2_or_2x1, 3);
        assert_eq!(snap.draws_2x2_native, 1);
        assert_eq!(snap.draws_2x2_forced, 2);
        assert_eq!(snap.total(), 9);

        // Rate limiter fires at most once every 30 seconds.
        assert!(!stats.try_claim_log_window(0));
        assert!(!stats.try_claim_log_window(29));
        assert!(stats.try_claim_log_window(30));
        assert!(!stats.try_claim_log_window(30));
        assert!(!stats.try_claim_log_window(59));
        assert!(stats.try_claim_log_window(60));
        assert!(!stats.try_claim_log_window(89));
        assert!(stats.try_claim_log_window(125));
    }
}

//! Per-build hooks placed in the title executable before its main thread runs.
//!
//! Offsets and expected instruction bytes live in [`victory_game::hooks`];
//! every detour, call-site retarget, and replacement verifies the target bytes
//! before patching.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Installs all applicable hooks for the executable identified by `blake3_hex`,
/// mapped at `base`. Must be called before title code executes.
pub fn install(blake3_hex: &str, base: usize, image_size: usize) {
    watchdog_heartbeat(blake3_hex, base);
    rain_height_range(blake3_hex, base);
    global_tables(blake3_hex, base);
    global_cbuf_upload(blake3_hex, base);
    camera_source(blake3_hex, base);
    stream_band(blake3_hex, base);
    fw_pool_guard(blake3_hex, base, image_size);
    interior_pool_aabb(blake3_hex, base, image_size);
}

fn watchdog_heartbeat(blake3_hex: &str, base: usize) {
    let Some(rva) = victory_game::hooks::hooks(blake3_hex).and_then(|h| h.watchdog_heartbeat) else {
        return;
    };
    victory_hle::modules::d3d12x::feed_watchdog_at(base + rva);
    tracing::debug!(
        rva = format_args!("{rva:#x}"),
        "hook: watchdog heartbeat wired for pipeline waits"
    );
}

static RAIN_PREPARE: AtomicUsize = AtomicUsize::new(0);

extern "system" fn rain_collision_prepared(phase: usize) -> u64 {
    // SAFETY: relocated original `pass_rain_collision_render_prepare_q`.
    let original: extern "system" fn(usize) -> u64 =
        unsafe { std::mem::transmute(RAIN_PREPARE.load(Ordering::Acquire)) };
    let result = original(phase);
    // SAFETY: `phase` is the live rain collision phase whose prepare just ran.
    unsafe { victory_hle::rainrange::prepared(phase) };
    result
}

extern "system" fn rain_height_range_read() -> usize {
    victory_hle::rainrange::read()
}

fn rain_height_range(blake3_hex: &str, base: usize) {
    let Some(r) = victory_game::hooks::hooks(blake3_hex).and_then(|h| h.rain_height_range) else {
        return;
    };
    for site in &r.reads {
        // SAFETY: image mapped at `base`; verified build hash.
        if unsafe { std::slice::from_raw_parts((base + site.rva) as *const u8, 5) } != site.bytes {
            tracing::warn!(
                rva = format_args!("{:#x}", site.rva),
                "hook: rain height range call-site bytes differ; skipped"
            );
            return;
        }
    }
    victory_hle::rainrange::hooked(r.range_at);
    let f = &r.prepare;
    // SAFETY: verified build hash, image mapped at `base`, title not running yet.
    if let Err(e) = unsafe {
        victory_loader::detour::detour(
            base + f.rva,
            f.entry,
            f.rip_relative,
            rain_collision_prepared as *const () as usize,
            &RAIN_PREPARE,
        )
    } {
        tracing::warn!(
            rva = format_args!("{:#x}", f.rva),
            error = %e,
            "hook: rain collision prepare detour not placed"
        );
        return;
    }
    for site in &r.reads {
        // SAFETY: direct 5-byte call site checked above; title not running yet.
        if let Err(e) = unsafe {
            victory_loader::detour::call_site(
                base + site.rva,
                &site.bytes,
                rain_height_range_read as *const () as usize,
            )
        } {
            panic!(
                "hook: rain height range call site at title+{:#x} failed after verification: {e}",
                site.rva
            );
        }
    }
    tracing::debug!("hook: rain height range snapshot placed");
}

static GLOBAL_TABLE_BINDS: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
static GLOBAL_TABLE_WRITTEN: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
static GLOBAL_TABLE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static GLOBAL_TABLE_COUNTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

thread_local! {
    static GLOBAL_TABLE_INSIDE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn global_table_bound<const N: usize>(context: u64, block: u64) -> u64 {
    // SAFETY: relocated original `desc_global_table_bind_{gfx,compute}_q`.
    let original: extern "system" fn(u64, u64) -> u64 =
        unsafe { std::mem::transmute(GLOBAL_TABLE_BINDS[N].load(Ordering::Acquire)) };
    let index = block as u32 as usize;
    let written = index < GLOBAL_TABLE_WRITTEN[1].load(Ordering::Relaxed)
        // SAFETY: title's `g_desc_global_table_written` array in mapped image.
        && unsafe {
            ((GLOBAL_TABLE_WRITTEN[0].load(Ordering::Relaxed) + index) as *const u8).read_volatile()
        } & 1
            != 0;
    if written || GLOBAL_TABLE_INSIDE.get() {
        return original(context, block);
    }
    let held = match GLOBAL_TABLE_LOCK.try_lock() {
        Ok(held) => held,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let waited = GLOBAL_TABLE_COUNTS[1].fetch_add(1, Ordering::Relaxed) + 1;
            if waited.is_power_of_two() {
                tracing::debug!(
                    waited,
                    first_binds = GLOBAL_TABLE_COUNTS[0].load(Ordering::Relaxed) + 1,
                    "hook: serialized concurrent first-frame global descriptor table rewrite"
                );
            }
            GLOBAL_TABLE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
        }
    };
    GLOBAL_TABLE_COUNTS[0].fetch_add(1, Ordering::Relaxed);
    GLOBAL_TABLE_INSIDE.set(true);
    let result = original(context, block);
    GLOBAL_TABLE_INSIDE.set(false);
    drop(held);
    result
}

extern "system" fn global_table_bound_gfx(context: u64, block: u64) -> u64 {
    global_table_bound::<0>(context, block)
}

extern "system" fn global_table_bound_compute(context: u64, block: u64) -> u64 {
    global_table_bound::<1>(context, block)
}

fn global_tables(blake3_hex: &str, base: usize) {
    let Some(tables) = victory_game::hooks::hooks(blake3_hex).and_then(|h| h.global_tables) else {
        return;
    };
    GLOBAL_TABLE_WRITTEN[0].store(base + tables.written, Ordering::Relaxed);
    GLOBAL_TABLE_WRITTEN[1].store(tables.blocks, Ordering::Relaxed);
    let binds = [
        (
            "desc_global_table_bind_gfx_q",
            global_table_bound_gfx as *const () as usize,
        ),
        (
            "desc_global_table_bind_compute_q",
            global_table_bound_compute as *const () as usize,
        ),
    ];
    for (((name, hook), f), original) in binds
        .into_iter()
        .zip(&tables.binds)
        .zip(&GLOBAL_TABLE_BINDS)
    {
        // SAFETY: verified build hash, image mapped at `base`, title not running yet.
        match unsafe { victory_loader::detour::detour(base + f.rva, f.entry, f.rip_relative, hook, original) }
        {
            Ok(()) => tracing::debug!(rva = format_args!("{:#x}", f.rva), "hook: {name} placed"),
            Err(e) => tracing::warn!(
                rva = format_args!("{:#x}", f.rva),
                error = %e,
                "hook: {name} not placed"
            ),
        }
    }
}

static GLOBAL_CBUF_UPLOAD: AtomicUsize = AtomicUsize::new(0);
static GLOBAL_CBUF_RING1: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
static GLOBAL_CBUF_RING1_READY: AtomicBool = AtomicBool::new(false);
static GLOBAL_CBUF_RING1_SKIPPED: AtomicU64 = AtomicU64::new(0);

/// Returns `true` when `global_cbuf_upload(ctx, table, buf)` (`0x144e310f0`)
/// would allocate `0x7fc` bytes from ring buffer pool 1 (`table != 0 && buf == 0`)
/// before startup task `0x3e459916` (`0x140cc8170`) has finished initializing
/// pool 1's backing base (`0x1477ae318`) and packed `(head, tail)` state
/// (`0x1477ae348`).
#[inline]
fn should_skip_global_cbuf_upload(
    table: u64,
    buf: u64,
    ring1_base: u64,
    ring1_state: u64,
) -> bool {
    table != 0 && buf == 0 && (ring1_base == 0 || ring1_state == 0)
}

extern "system" fn global_cbuf_upload_guarded(ctx: u64, table: u64, buf: u64) -> u64 {
    // SAFETY: relocated original `global_cbuf_upload` (`0x144e310f0`).
    let original: extern "system" fn(u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(GLOBAL_CBUF_UPLOAD.load(Ordering::Acquire)) };
    // Fast path: inline (`table == 0`) and dedicated-buffer (`buf != 0`) paths
    // never touch ring buffer pool 1; once pool 1 is initialized, it stays live
    // for the rest of the process (`0x1426784d0` only rotates non-null buffers).
    if table == 0 || buf != 0 || GLOBAL_CBUF_RING1_READY.load(Ordering::Acquire) {
        return original(ctx, table, buf);
    }
    let base_addr = GLOBAL_CBUF_RING1[0].load(Ordering::Relaxed);
    let state_addr = GLOBAL_CBUF_RING1[1].load(Ordering::Relaxed);
    // SAFETY: verified retail 1.0.2.1 8-byte-aligned globals in mapped image.
    // `0x140cc8170` writes `ring1_state` (`0x140cc8570`) before `ring1_base`
    // (`0x140cc8616`), so reading `ring1_base` before an Acquire fence ensures
    // pool 1 is completely initialized before latching `GLOBAL_CBUF_RING1_READY`.
    let ring1_base = unsafe { (base_addr as *const u64).read_volatile() };
    std::sync::atomic::fence(Ordering::Acquire);
    let ring1_state = unsafe { (state_addr as *const u64).read_volatile() };
    if should_skip_global_cbuf_upload(table, buf, ring1_base, ring1_state) {
        let skipped = GLOBAL_CBUF_RING1_SKIPPED.fetch_add(1, Ordering::Relaxed) + 1;
        if skipped == 1 || skipped.is_power_of_two() {
            tracing::info!(
                skipped,
                ring1_base = format_args!("{ring1_base:#x}"),
                ring1_state = format_args!("{ring1_state:#x}"),
                "hook: skipped early global constant buffer upload before ring pool 1 init"
            );
        }
        return 0;
    }
    GLOBAL_CBUF_RING1_READY.store(true, Ordering::Release);
    original(ctx, table, buf)
}

fn global_cbuf_upload(blake3_hex: &str, base: usize) {
    let Some(cbuf) = victory_game::hooks::hooks(blake3_hex).and_then(|h| h.global_cbuf_upload)
    else {
        return;
    };
    GLOBAL_CBUF_RING1[0].store(base + cbuf.ring1_base, Ordering::Relaxed);
    GLOBAL_CBUF_RING1[1].store(base + cbuf.ring1_state, Ordering::Relaxed);
    GLOBAL_CBUF_RING1_READY.store(false, Ordering::Relaxed);
    let f = &cbuf.upload;
    // SAFETY: verified build hash, image mapped at `base`, title not running yet.
    match unsafe {
        victory_loader::detour::detour(
            base + f.rva,
            f.entry,
            f.rip_relative,
            global_cbuf_upload_guarded as *const () as usize,
            &GLOBAL_CBUF_UPLOAD,
        )
    } {
        Ok(()) => tracing::debug!(
            rva = format_args!("{:#x}", f.rva),
            "hook: global_cbuf_upload guard placed"
        ),
        Err(e) => tracing::warn!(
            rva = format_args!("{:#x}", f.rva),
            error = %e,
            "hook: global_cbuf_upload guard not placed"
        ),
    }
}

static VIEWPORTS: OnceLock<(victory_game::hooks::Viewports, usize, u32)> = OnceLock::new();

fn camera() -> Option<victory_hle::modules::fidelityfx::Camera> {
    let (v, base, tls_index) = VIEWPORTS.get()?;
    let array: usize;
    // SAFETY: reads TEB->ThreadLocalStoragePointer (`gs:[0x58]`).
    unsafe {
        std::arch::asm!(
            "mov {}, gs:[0x58]",
            out(reg) array,
            options(nostack, readonly, preserves_flags),
        );
    }
    if array == 0 {
        return None;
    }
    // SAFETY: reads the calling title thread's static TLS block and the bounded
    // viewport record from the mapped title image.
    unsafe {
        let block = ((array + 8 * *tls_index as usize) as *const usize).read();
        if block == 0 {
            return None;
        }
        let flags = ((block + v.thread_flags) as *const u32).read_unaligned();
        let idx_rva = v.index[usize::from(flags & v.thread_mask != 0)];
        let index = ((base + idx_rva) as *const i32).read_volatile();
        if !(0..16).contains(&index) {
            return None;
        }
        let record = base + v.table + index as usize * v.record;
        let matrix = ((record + v.camera) as *const [[f32; 4]; 4]).read_volatile();
        let [near, far, fov_degrees, aspect] =
            ((record + v.perspective) as *const [f32; 4]).read_volatile();
        Some(victory_hle::modules::fidelityfx::Camera {
            matrix,
            near,
            far,
            fov_degrees,
            aspect,
        })
    }
}

fn camera_source(blake3_hex: &str, base: usize) {
    let Some(viewports) = victory_game::hooks::hooks(blake3_hex).and_then(|h| h.viewports) else {
        return;
    };
    let Some(tls_index) = victory_loader::title_tls_index() else {
        tracing::warn!("hook: no title TLS index; frame generation camera hook disabled");
        return;
    };
    let _ = VIEWPORTS.set((viewports, base, tls_index));
    victory_hle::modules::fidelityfx::set_camera_source(camera);
    tracing::debug!(tls_index, "hook: frame generation camera source wired");
}

static MIP_DROP: AtomicU32 = AtomicU32::new(0);

extern "system" fn stream_band_choice(d2: f32, thresholds: *const f32, n: u32, scale: f32) -> u32 {
    let x = d2 * scale;
    let i = if n == 0 {
        0
    } else {
        // SAFETY: title's threshold array of `n` f32 values.
        let thresholds = unsafe { std::slice::from_raw_parts(thresholds, n as usize) };
        thresholds.iter().position(|&t| t > x).unwrap_or(n as usize)
    };
    3u32.saturating_sub(i as u32)
        .saturating_sub(MIP_DROP.load(Ordering::Relaxed))
}

fn stream_band(blake3_hex: &str, base: usize) {
    let drop = std::env::var("VICTORY_MIP_DROP")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(0)
        .min(2);
    if drop == 0 {
        return;
    }
    let Some(f) = victory_game::hooks::hooks(blake3_hex).and_then(|h| h.stream_band) else {
        return;
    };
    MIP_DROP.store(drop, Ordering::Relaxed);
    // SAFETY: verified build hash, pure leaf replacement checked against `f.entry`.
    match unsafe {
        victory_loader::detour::replace(base + f.rva, f.entry, stream_band_choice as *const () as usize)
    } {
        Ok(()) => tracing::info!(
            drop,
            rva = format_args!("{:#x}", f.rva),
            "hook: tex_stream_band_from_thresholds replaced (VICTORY_MIP_DROP={drop})"
        ),
        Err(e) => tracing::warn!(
            rva = format_args!("{:#x}", f.rva),
            error = %e,
            "hook: tex_stream_band_from_thresholds not replaced"
        ),
    }
}

/// Installs the re-entrant `CRITICAL_SECTION` detour on `title+0x5247960`
/// after verifying the exact 16-byte prologue (`VICTORY_NO_FWPOOL_GUARD=1` to disable).
fn fw_pool_guard(blake3_hex: &str, base: usize, image_size: usize) {
    let Some(f) = victory_game::hooks::hooks(blake3_hex).and_then(|h| h.fw_pool_guard) else {
        tracing::debug!("hook: none for this build (fwPool race guard)");
        return;
    };
    use victory_loader::fwpool::{InstallResult, NO_FWPOOL_GUARD_ENV};
    // SAFETY: verified build hash (`blake3_hex`), mapped image of `image_size` bytes,
    // title code not yet running.
    match unsafe {
        victory_loader::fwpool::install(base, image_size, f.rva, f.entry, f.rip_relative)
    } {
        InstallResult::DisabledByEnv => tracing::info!(
            "hook: fwPool race guard at title+{:#x} disabled by {NO_FWPOOL_GUARD_ENV}",
            f.rva
        ),
        InstallResult::OutOfBounds => tracing::warn!(
            rva = format_args!("{:#x}", f.rva),
            image_size = format_args!("{image_size:#x}"),
            "hook: fwPool race guard not placed: RVA outside image"
        ),
        InstallResult::PrologueMismatch => tracing::warn!(
            rva = format_args!("{:#x}", f.rva),
            "hook: fwPool race guard not placed: 16-byte prologue mismatch"
        ),
        InstallResult::Placed => tracing::info!(
            site = format_args!("{:#x}", f.rva),
            prologue_bytes = f.entry.len(),
            "hook: fwPool 8-worker re-entrant CRITICAL_SECTION race guard placed"
        ),
        InstallResult::DetourFailed(e) => tracing::warn!(
            rva = format_args!("{:#x}", f.rva),
            error = %e,
            "hook: fwPool race guard detour failed"
        ),
    }
}

const INTERIOR_AABB_OFFSET: usize = 0x70;

/// 16-byte aligned inverted AABB (`min > max`) returned only when an allocated
/// slot in pool `0x149e58198` has a null `+0x188` pointer; `title+0x50e7337`
/// checks `vcmpleps(min, max)` and skips the slot via `jne +0x50e73e6`.
#[repr(C, align(16))]
struct EmptyAabb {
    min: [f32; 4],
    max: [f32; 4],
}

static EMPTY_AABB: EmptyAabb = EmptyAabb {
    min: [1.0, 1.0, 1.0, 0.0],
    max: [-1.0, -1.0, -1.0, 0.0],
};

static INTERIOR_AABB_NULL_SKIPPED: AtomicU64 = AtomicU64::new(0);

#[cold]
#[inline(never)]
fn interior_aabb_null_fallback() -> usize {
    let skipped = INTERIOR_AABB_NULL_SKIPPED.fetch_add(1, Ordering::Relaxed) + 1;
    if skipped == 1 || skipped.is_power_of_two() {
        tracing::info!(
            skipped,
            "hook: skipped null interior bounds pointer during pool scan (title+0x50e7329)"
        );
    }
    (&raw const EMPTY_AABB) as usize
}

extern "system" fn interior_aabb_guarded(obj: usize) -> usize {
    if obj != 0 {
        return obj + INTERIOR_AABB_OFFSET;
    }
    interior_aabb_null_fallback()
}

fn interior_pool_aabb(blake3_hex: &str, base: usize, image_size: usize) {
    let Some(spec) = victory_game::hooks::hooks(blake3_hex).and_then(|h| h.interior_pool_aabb)
    else {
        return;
    };
    if spec.aabb_offset != INTERIOR_AABB_OFFSET {
        tracing::warn!(
            expected = INTERIOR_AABB_OFFSET,
            got = spec.aabb_offset,
            "hook: interior pool AABB offset mismatch; skipped"
        );
        return;
    }
    let in_image = |rva: usize, len: usize| {
        rva.checked_add(len).is_some_and(|end| end <= image_size)
    };
    if !in_image(spec.context_rva, spec.context_bytes.len())
        || !in_image(spec.callee_rva, spec.callee_bytes.len())
        || !in_image(spec.call.rva, spec.call.bytes.len())
    {
        tracing::warn!(
            rva = format_args!("{:#x}", spec.call.rva),
            image_size = format_args!("{image_size:#x}"),
            "hook: interior pool AABB null guard not placed: RVA outside image"
        );
        return;
    }
    // SAFETY: `base..base + image_size` is the mapped title image; bounds verified above.
    let (context_ok, callee_ok) = unsafe {
        (
            std::slice::from_raw_parts(
                (base + spec.context_rva) as *const u8,
                spec.context_bytes.len(),
            ) == spec.context_bytes,
            std::slice::from_raw_parts(
                (base + spec.callee_rva) as *const u8,
                spec.callee_bytes.len(),
            ) == spec.callee_bytes,
        )
    };
    if !context_ok || !callee_ok {
        tracing::warn!(
            rva = format_args!("{:#x}", spec.call.rva),
            context_ok,
            callee_ok,
            "hook: interior pool AABB null guard bytes differ; skipped"
        );
        return;
    }
    // SAFETY: verified direct 5-byte `call rel32` site in mapped image; title not running yet.
    match unsafe {
        victory_loader::detour::call_site(
            base + spec.call.rva,
            &spec.call.bytes,
            interior_aabb_guarded as *const () as usize,
        )
    } {
        Ok(()) => tracing::info!(
            site = format_args!("{:#x}", spec.call.rva),
            "hook: interior pool AABB null guard placed"
        ),
        Err(e) => tracing::warn!(
            rva = format_args!("{:#x}", spec.call.rva),
            error = %e,
            "hook: interior pool AABB null guard not placed"
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::{
        EmptyAabb, INTERIOR_AABB_NULL_SKIPPED, INTERIOR_AABB_OFFSET, interior_aabb_guarded,
        should_skip_global_cbuf_upload,
    };

    #[test]
    fn interior_aabb_guard_preserves_nonzero_and_returns_inverted_aligned_aabb_on_null() {
        let before = INTERIOR_AABB_NULL_SKIPPED.load(Ordering::Relaxed);
        assert_eq!(interior_aabb_guarded(0x1234_5000), 0x1234_5000 + INTERIOR_AABB_OFFSET);
        assert_eq!(INTERIOR_AABB_NULL_SKIPPED.load(Ordering::Relaxed), before);

        let ptr = interior_aabb_guarded(0);
        assert_eq!(ptr % 16, 0, "vmovaps requires 16-byte alignment");
        assert_eq!(INTERIOR_AABB_NULL_SKIPPED.load(Ordering::Relaxed), before + 1);
        // SAFETY: `ptr` points to static 16-byte-aligned `EMPTY_AABB`.
        let aabb = unsafe { &*(ptr as *const EmptyAabb) };
        // Mirrors `vcmpleps xmm0, min, max; vmovmskps eax, xmm0; not al; test al, 7`:
        // every spatial axis must fail `min <= max` so `jne +0x50e73e6` skips the slot.
        let mut mask = 0u8;
        for i in 0..3 {
            if aabb.min[i] <= aabb.max[i] {
                mask |= 1 << i;
            }
        }
        assert_eq!((!mask) & 0x7, 0x7);
    }

    #[test]
    fn global_cbuf_upload_skips_only_uninitialized_ring1_table_uploads() {
        // Inline upload (table == 0) never touches ring pool 1.
        assert!(!should_skip_global_cbuf_upload(0, 0, 0, 0));
        // Dedicated buffer upload (buf != 0, e.g. 0x140123950) never touches ring pool 1.
        assert!(!should_skip_global_cbuf_upload(0x14f2_808a0, 0x15d6_00000, 0, 0));
        // Uninitialized pool 1 (both zero) during early desc_global_table_bind_gfx_q(0x10).
        assert!(should_skip_global_cbuf_upload(0x14f2_808a0, 0, 0, 0));
        // Half-initialized pool 1 between 0x140cc8570 (ring1_state) and 0x140cc8616 (ring1_base).
        assert!(should_skip_global_cbuf_upload(
            0x14f2_808a0,
            0,
            0,
            0x0120_0000u64 << 32
        ));
        // Degenerate zero state with non-zero base also skips safely.
        assert!(should_skip_global_cbuf_upload(0x14f2_808a0, 0, 0x2000_0000, 0));
        // Once pool 1 has both backing base and non-zero state, pass through normally.
        assert!(!should_skip_global_cbuf_upload(
            0x14f2_808a0,
            0,
            0x2000_0000,
            0x0120_0000u64 << 32
        ));
    }
}

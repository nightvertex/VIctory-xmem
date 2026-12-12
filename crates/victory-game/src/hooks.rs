//! Per-build title hooks: verified RVAs and expected entry bytes for known
//! title executables. Every hook compares the expected bytes before writing.

/// A title function to detour or replace.
#[derive(Debug, Clone, Copy)]
pub struct Function {
    /// Offset in the mapped image.
    pub rva: usize,
    /// First whole instructions (at least 5 bytes), verified before patching
    /// and relocated into the trampoline on a detour.
    pub entry: &'static [u8],
    /// Offsets within `entry` of 32-bit RIP-relative displacements.
    pub rip_relative: &'static [usize],
}

/// A direct 5-byte `call rel32` site in title code.
#[derive(Debug, Clone, Copy)]
pub struct CallSite {
    pub rva: usize,
    pub bytes: [u8; 5],
}

/// The rain collision volume's height range, read by
/// `pass_weathering_heightmap_build` after the next tick may have overwritten
/// it on the phase object.
#[derive(Debug, Clone, Copy)]
pub struct RainHeightRange {
    /// `pass_rain_collision_render_prepare_q(phase)` (copies view at sync).
    pub prepare: Function,
    /// Two `pass_rain_collision_phase_get()` calls in
    /// `pass_weathering_heightmap_build`, each followed by a load at
    /// `range_at` (top) and `range_at + 4` (bottom).
    pub reads: [CallSite; 2],
    /// Offset in the phase object of `[top, bottom]` (`[f32; 2]`).
    pub range_at: usize,
}

/// Shared per-frame global descriptor tables (`g_desc_global_tables`): the
/// first bind of a block in a frame rewrites every entry before setting its
/// byte in `g_desc_global_table_written`; concurrent recording threads race on
/// that first rewrite without a lock.
#[derive(Debug, Clone, Copy)]
pub struct GlobalTables {
    /// `desc_global_table_bind_gfx_q` and `desc_global_table_bind_compute_q`.
    pub binds: [Function; 2],
    /// Offset in the image of `g_desc_global_table_written` (1 byte per block).
    pub written: usize,
    /// Number of global blocks.
    pub blocks: usize,
}

/// Global constant buffer 3 upload (`0x144e310f0`): during early boot, task
/// `0x36cc186c` enables the loading screen's `desc_global_table_bind_gfx_q(0x10)`
/// path before task `0x3e459916` (`0x140cc8170`) initializes ring buffer pool 1.
/// If dirty bit `0x8` is set in that window, the `table != 0 && buf == 0` path
/// allocates `0x7fc` bytes from uninitialized pool 1 and traps with `int3` at
/// `+0x31f50` (#1086).
#[derive(Debug, Clone, Copy)]
pub struct GlobalCbufUpload {
    /// `global_cbuf_upload(ctx, table, buf)` (`0x144e310f0`).
    pub upload: Function,
    /// Backing base pointer for ring buffer pool 1 (`0x1477ae318`, stored by
    /// `0x140cc8170` after `ring1_state`).
    pub ring1_base: usize,
    /// Packed `(head, tail)` state for ring buffer pool 1 (`0x1477ae348`).
    pub ring1_state: usize,
}

/// The title's viewport records (`g_frame_viewports_q`), holding the active
/// frame camera matrix and perspective parameters for frame generation.
#[derive(Debug, Clone, Copy)]
pub struct Viewports {
    pub table: usize,
    pub record: usize,
    pub index: [usize; 2],
    pub thread_flags: usize,
    pub thread_mask: u32,
    pub camera: usize,
    pub perspective: usize,
}

/// Hooks verified for one exact executable build.
#[derive(Debug, Clone, Copy)]
pub struct Hooks {
    /// BLAKE3 of the original executable, hex.
    pub blake3: &'static str,
    /// Watchdog heartbeat timestamp (8 bytes) polled once a second by the
    /// title's 30 s GPU hang watchdog.
    pub watchdog_heartbeat: Option<usize>,
    pub rain_height_range: Option<RainHeightRange>,
    pub global_tables: Option<GlobalTables>,
    pub global_cbuf_upload: Option<GlobalCbufUpload>,
    pub viewports: Option<Viewports>,
    /// `tex_stream_band_from_thresholds(d2, thresholds, n, scale) -> band`:
    /// leaf function choosing every streamed texture's mip band (0..=3).
    pub stream_band: Option<Function>,
    /// Re-entrant `CRITICAL_SECTION` detour on `title+0x5247960` serializing
    /// the 8-worker `fwPool` archetype load phase (Win64 ABI `fn(u32)`).
    pub fw_pool_guard: Option<Function>,
    /// Null-check guard on the `call 0x1450e7610` inside `0x1450e7220`'s scan
    /// of pool `0x149e58198` (`+0x50e7329`).
    pub interior_pool_aabb: Option<InteriorPoolAabb>,
}

/// Pool `0x149e58198` bounds scan (`0x1450e7220`, called during entity
/// position/portal updates such as `SET_ENTITY_COORDS_NO_OFFSET`): unlike
/// sibling loop `0x141b58c20` (which null-checks `[entry + 0x188]`),
/// `0x1450e7321` loads `rcx = [rbx + r13 + 0x188]` and passes it straight to
/// `0x1450e7610` (`lea rax, [rcx + 0x70]; ret`), faulting at `+0x50e732e`
/// (`read 0x70`) when an allocated pool slot has a null `+0x188` pointer
/// during streaming/teardown. Retargeting only the `+0x50e7329` call site to
/// return an inverted AABB (`min > max`) on null causes the existing
/// `vcmpleps` validity check at `+0x50e7337` to jump cleanly to `+0x50e73e6`
/// (next pool slot).
#[derive(Debug, Clone, Copy)]
pub struct InteriorPoolAabb {
    /// Direct 5-byte `call 0x1450e7610` at `+0x50e7329`.
    pub call: CallSite,
    /// Surrounding 41-byte sequence (`+0x50e7321..+0x50e734a`) verified before
    /// patching so mismatched builds fail closed.
    pub context_rva: usize,
    pub context_bytes: &'static [u8],
    /// Callee `0x1450e7610` (`lea rax, [rcx + 0x70]; ret`).
    pub callee_rva: usize,
    pub callee_bytes: &'static [u8],
    /// Byte offset added by the original callee (`0x70`).
    pub aabb_offset: usize,
}

const HOOKS: &[Hooks] = &[Hooks {
    blake3: "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93",
    watchdog_heartbeat: Some(0x71B_6338),
    rain_height_range: Some(RainHeightRange {
        // push rsi; push rdi; sub rsp, 38h.
        prepare: Function {
            rva: 0x200_E050,
            entry: &[0x56, 0x57, 0x48, 0x83, 0xEC, 0x38],
            rip_relative: &[],
        },
        reads: [
            CallSite {
                rva: 0x359_DEFD,
                bytes: [0xE8, 0x2E, 0xB5, 0xC0, 0xFD],
            },
            CallSite {
                rva: 0x359_DF10,
                bytes: [0xE8, 0x1B, 0xB5, 0xC0, 0xFD],
            },
        ],
        range_at: 0xF50,
    }),
    global_tables: Some(GlobalTables {
        // Each begins with push r15; push r14; push r13; push r12.
        binds: [
            Function {
                rva: 0x4D_5880,
                entry: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54],
                rip_relative: &[],
            },
            Function {
                rva: 0x10_2830,
                entry: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54],
                rip_relative: &[],
            },
        ],
        written: 0x765_1190,
        blocks: 62,
    }),
    global_cbuf_upload: Some(GlobalCbufUpload {
        // push r14; push rsi; push rdi; push rbp; push rbx; sub rsp, 0x70.
        upload: Function {
            rva: 0x4E3_10F0,
            entry: &[0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x70],
            rip_relative: &[],
        },
        ring1_base: 0x77A_E318,
        ring1_state: 0x77A_E348,
    }),
    viewports: Some(Viewports {
        table: 0xA94_BBB0,
        record: 0x730,
        index: [0xA21_0D10, 0xA21_0D14],
        thread_flags: 0x12D8,
        thread_mask: 0x26,
        camera: 0xC0,
        perspective: 0x6D0,
    }),
    // test r8d, r8d; jz short +0x2c (verified before full replacement).
    stream_band: Some(Function {
        rva: 0x4F5_0520,
        entry: &[0x45, 0x85, 0xC0, 0x74, 0x2C],
        rip_relative: &[],
    }),
    // push r15; push r14; push r13; push r12; push rsi; push rdi; push rbp; push rbx; sub rsp, 0x48
    // Verified in game_scarlett_master.exe (.pdata [0x5247960..0x5248167), prolog_size=16,
    // 0 RIP-relative operands, 0 branch targets inside +1..+15, Win64 ABI fn(u32)).
    fw_pool_guard: Some(Function {
        rva: 0x524_7960,
        entry: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83,
            0xEC, 0x48,
        ],
        rip_relative: &[],
    }),
    // Verified in game_scarlett_master.exe:
    //   +0x50e7321: mov rcx, [rbx+r13+0x188]
    //   +0x50e7329: call 0x1450e7610 (lea rax, [rcx+0x70]; ret)
    //   +0x50e732e: vmovaps xmm1, [rax]; vmovaps xmm2, [rax+0x10]
    //   +0x50e7337: vcmpleps xmm0, xmm1, xmm2; vmovmskps eax, xmm0; not al; test al, 7; jne +0x50e73e6
    interior_pool_aabb: Some(InteriorPoolAabb {
        call: CallSite {
            rva: 0x50E_7329,
            bytes: [0xE8, 0xE2, 0x02, 0x00, 0x00],
        },
        context_rva: 0x50E_7321,
        context_bytes: &[
            0x4A, 0x8B, 0x8C, 0x2B, 0x88, 0x01, 0x00, 0x00, 0xE8, 0xE2, 0x02, 0x00, 0x00, 0xC5,
            0xF8, 0x28, 0x08, 0xC5, 0xF8, 0x28, 0x50, 0x10, 0xC5, 0xF0, 0xC2, 0xC2, 0x02, 0xC5,
            0xF8, 0x50, 0xC0, 0xF6, 0xD0, 0xA8, 0x07, 0x0F, 0x85, 0x9C, 0x00, 0x00, 0x00,
        ],
        callee_rva: 0x50E_7610,
        callee_bytes: &[0x48, 0x8D, 0x41, 0x70, 0xC3],
        aabb_offset: 0x70,
    }),
}];

/// Returns the verified hook table for an executable with this BLAKE3 hex hash.
pub fn hooks(blake3_hex: &str) -> Option<&'static Hooks> {
    HOOKS
        .iter()
        .find(|h| h.blake3.eq_ignore_ascii_case(blake3_hex))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_known_build_hooks_case_insensitively() {
        let h = hooks("B99F876B74D4A77F03AF5F878223B27BD647B5C35A79D5DECD9F716504239E93")
            .expect("Series X 1.0.2.1 hooks present");
        assert_eq!(h.watchdog_heartbeat, Some(0x71B_6338));
        assert!(h.rain_height_range.is_some());
        assert!(h.global_tables.is_some());
        assert!(h.global_cbuf_upload.is_some());
        assert!(h.viewports.is_some());
        assert!(h.stream_band.is_some());
        assert!(h.fw_pool_guard.is_some());
        assert!(h.interior_pool_aabb.is_some());
        assert!(hooks("0000000000000000").is_none());
    }

    #[test]
    fn interior_pool_aabb_retail_site_and_callee_match() {
        let spec = hooks("b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93")
            .and_then(|h| h.interior_pool_aabb)
            .expect("interior_pool_aabb entry");
        assert_eq!(spec.call.rva, 0x50E_7329);
        assert_eq!(spec.context_rva, 0x50E_7321);
        assert_eq!(spec.context_bytes.len(), 41);
        let call_off = spec.call.rva - spec.context_rva;
        assert_eq!(&spec.context_bytes[call_off..call_off + 5], &spec.call.bytes);
        let rel = i32::from_le_bytes(spec.call.bytes[1..5].try_into().unwrap());
        assert_eq!((spec.call.rva + 5).wrapping_add_signed(rel as isize), spec.callee_rva);
        assert_eq!(spec.callee_rva, 0x50E_7610);
        assert_eq!(spec.callee_bytes, &[0x48, 0x8D, 0x41, 0x70, 0xC3]);
        assert_eq!(spec.aabb_offset, 0x70);
    }

    #[test]
    fn fw_pool_guard_retail_prologue_is_verified_16_bytes() {
        let f = hooks("b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93")
            .and_then(|h| h.fw_pool_guard)
            .expect("fw_pool_guard entry");
        assert_eq!(f.rva, 0x524_7960);
        assert_eq!(
            f.entry,
            &[
                0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83,
                0xEC, 0x48
            ]
        );
        assert!(f.rip_relative.is_empty());
    }
}

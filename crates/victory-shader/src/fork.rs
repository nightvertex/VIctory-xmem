//! This fork's own number for what its translator makes.
//!
//! `TRANSLATOR_VERSION` in `lib.rs` is upstream's line and is kept as
//! upstream has it: a pick that changes it brings upstream's number, and the
//! line is never edited here, so it does not conflict. This fork's
//! translator at upstream's number is not upstream's translator at that
//! number (the records' copy, picks left out or taken ahead), so the key of
//! every cached translation (`victory-gpu`'s `shader_cache`) holds this
//! number too.
//!
//! **Bump it with any change of this fork that changes the translation of a
//! shader** (its DXIL or what the host binds for it), and with every pick
//! from upstream that does, whether or not the pick moves upstream's line.
//! Changes that do not (speed, diagnostics, tests, shaders that did not
//! translate before, a switch that is named in the key when set) leave it.
//! `victory shaders` translates again what an earlier build cached and says
//! how many came out different: if any did, the bump was due.
//!
//! 1: upstream's 11 to 20 in one round (the legacy multiply and its zero
//! addend, pure loads of records and of the directory, user-data rows loaded
//! once, the directory's shorter selection, wave32 lane numbers and masks in
//! host waves of 64) on this fork's records' copy; the early depth test
//! wherever the title asks (b97c80a); the fused multiply-add marked
//! `dx.precise`.
//! 2: `VICTORY_RECORD_PLACES=1` and `VICTORY_RECORD_RANGES=1` on by default
//! (set `=0` to disable), 16-byte record / 8-byte carried-places and directory
//! load alignment with preserved 32-byte alignment across `records_copied`, and
//! dominator-LCA (outside natural loops) placement for fixed-table descriptor
//! handles instead of unconditional entry-block hoisting.
//! 3: SALU SCC fixes (s_lshl{1..4}_add_u32 carry-out, s_min/max src0-won),
//! compute image_sample/image_sample_b quad-lane sampleGrad derivatives,
//! tbuffer_load_format halves exclusion, code_dword code_end clamp,
//! statically counted loop limit removal, BDD variable reordering, FIXED
//! write-free buffer load + SLOT_STRIDES CSE, and per-program by_hash rules
//! (PS_VoxelizeVisiblity, water volumetrics LDS init, VS_WaterResolveTiled).
//! 4: Stage 2 anti-flicker translator pass: partial `SetQuadSampleMask`
//! (`USER_QUAD_MASK` quad-masked PS variants), `VICTORY_LDS_BOUNDS` (OOB LDS
//! reads 0 / writes & atomics dropped to title header size), `VICTORY_HDR_CLAMP`
//! (32-bit colour exports clamped to ±65024 + all NaNs zeroed, known-float
//! `image_store` full NaN scrub & `+0x7FFF_FFFF` raw scrub), and helper-lane
//! masking in `quad_wide`.
//! 5: Tier 2 universal hardware BVH64 RT fixes (upstream `8aec563`, `2039e43`,
//! `c7b4e1e`, `e7e7bb4`, `a5afe77`): RADV canonical zero-based full-range BVH64
//! descriptor, `box32` 2-node tail bounds check, `[+Inf, 0, 0, 0]` hardware
//! triangle-miss normalization (`card_result`), pre-encoded biased BVH64 base
//! (`bvh64_base_words`), pointer-unit `card_pointer`, and absolute `card_contains`.
//! 6: (discarded local Stage 3 cache key; skipped to avoid colliding with
//! on-disk Stage 3 pipelines).
//! 7: Stage 4 zero-branch SALU/SMEM wave: enable `WIDE` (bit 64) by default (+ vector
//! CBV `raw_dwords`), pre-decoded `[base, len, chunk | check, second ^ MARK]` buffer
//! records written at view creation (11 SALU branch-free `record_carried`), and
//! branch-free direct `word3 & RECORD_SLOTS` resolution in `record_slot` backed by
//! L1-buffered `records::round` / `init_heap_copy` / `beside`.
//! 8: (discarded local Stage 5 cache key; skipped to avoid colliding with
//! on-disk Stage 5 pipelines).
//! 9: Stage 6 zero-SALU descriptor resolution: CPU-remapped `RootType::Table` and
//! `USER_RECORDS` locators (`records_copied` restricted to `from_memory` pointers),
//! compile-time 32-byte alignment in `fixed_locator` for GFX11 SMEM immediate
//! offset folding, and pre-validated card slots in `heap_copy`/`aside`/`uav_aside`
//! (`record_slot` = 1× `s_buffer_load_dword` / 0 SALU; `record_carried` = 1×
//! `s_buffer_load_dwordx4` / 0 SALU for SRVs and CBVs, 1 SALU for UAVs).
//! 10: Stage 7 direct hardware `V#` buffer descriptors inside `HostHeap`:
//! `records_vsharp` places `heap_copy`, `uav_aside`, and `aside` table slots
//! directly inside `HostHeap` (`4M..6.25M`) with hardware 16-byte `V#`
//! descriptors in `words[4..8]` and binds `RECORDS_SELF` (`records() + 130`)
//! to `HostHeap`'s own redzone `V#`. Buffer handles (`record_handle(11)`) index
//! `ResourceDescriptorHeap[locator >> 5]` directly with zero `record_carried`
//! SMEM indirection, zero `base + off` addition, and zero software bounds
//! checks (GFX11 hardware `V#` enforces exact per-dword OOB=0).
//! 11: Stage 8 ALU & descriptor codegen wave: exact double-float FMA
//! `format_load` (`tbuffer_load_format_*` Unorm/Snorm, 86->12 insts),
//! constant-mask `v_cmp_class_f16/f32` range checks (30->2 insts),
//! bounded-skip + compact RDNA `nan_guard` (`OEQ` + `v_maxmin_f32`),
//! 2-bounded RDNA `med3`, and zero-SALU `fixed_locator` `V#` handles backed
//! by a 4,096-slot `VSHARP_NULL` guard zone.
//! 12: Stage 9 branchless LDS bounds, `v_mbcnt` constant-mask collapse,
//! RDNA `trig_turns`, `legacy_mul` NIR `fmulz` + `legacy_fmad` hardware FTZ
//! + `Bitcast`-aware `bounded`/`finite_nonzero`, and bitmask `emit_indices`.
//! 13: Stage 15 direct hardware `T#` texture & typed-buffer descriptors inside
//! `HostHeap` (`TSHARP_BASE..TSHARP_TOTAL_SLOTS`, `+TSHARP_DELTA`) with
//! entry-hoisted `umin(base >> 5, VSHARP_NULL)`, eliminating the
//! `RECORDS_SELF -> heap_copy.word3 -> HostHeap[slot]` SMEM pointer chase.
//! 14: Stage 17 pure-GPU shader/ISA cleanup: unsigned range analysis (`FACTS`
//! upper bounds + `threads` + affine `c1*x ± c2*x` / 24-bit shift elision)
//! removing provably in-bounds `VICTORY_LDS_BOUNDS` clamps so RADV coalesces
//! `ds_write_b64/b96/b128`, 3-inst RDNA `nan_guard` on `Color16`, `Sqrt`
//! `bounded()` propagation, and exact NaN-safe `med3` paired with RADV
//! `nir_op_fmed3`/`imed3`/`umed3` (`v_med3_*`).
//! 15: Clamp `record_slot` (incl. typed-buffer integer twins) and
//! `record_carried` chunk handles against `VIEW_LIMIT` / `RECORD_TWINS - 1` so
//! out-of-range or unaligned `RECORDS_SELF` loads cannot escape `HostHeap`.
//! 16: HWRT ray-query lifting optimizations: `SKIP_PROCEDURAL_PRIMITIVES` on
//! triangle-only lifted queries (eliminating `CandidateType` branch and
//! `cb_check`), single shared `allocateRayQuery` handle per shader (restoring
//! 16-entry hardware BVH LDS stacks on multi-query shaders and collapsing LDS
//! stacks to 2 KiB), eager committed-attribute materialization guarded by
//! `CommittedStatus == 1` into private SSA-promotable vars, and exact
//! zero-barrier Wave32 lowering for lifted HWRT shaders on RDNA 3.
//! 17: Demand-side guard-select peeling (`peel_guards` in `bitcode/opt.rs`):
//! eliminates redundant intermediate `Tag::Guard` `select(g, new, old)` chains
//! and implied `i1` `and`/`or` guard checks inside predicated EXEC spans via
//! monotone backward fixpoint analysis (preserving cross-lane, derivative,
//! sampling, memory, and loop-carried phi boundaries exactly).
//! 18: RADV hardware bridges (`RADV.alu` `fma_f32_to_f16_amd`,
//! `pack_2xf16`/`f32_to_f16_lo` for native hardware `d16`,
//! `RADV.tex_gather` for `image_gather4`/`_l`/`_l_o`/`_b`, and `RADV.cube_raw`
//! for pre-projected cube coords + native `image_sample_d`), `v_dot2_f32_f16`
//! / `v_dot2c_f32_f16` lowering, and `0x120` `PA_SC_CONSERVATIVE_RASTERIZATION_CNTL`
//! / `PA_SC_MODE_CNTL_1.PS_ITER_SAMPLE` metadata parity.
//! 19: Extra `RADV.alu` hardware bridges (`v_cvt_pkrtz_f16_f32`, `v_mul/mad_{u,i}32_{u,i}24`,
//! `v_perm_b32`, `v_alignbit_b32`, `v_alignbyte_b32`), entry-hoisted `root_view`,
//! 3-VALU RDNA `NanGuard::Color16` on `d16` `image_store`, `DOM_LOADS` enabled
//! by default in `bitcode/opt`, and static upper-bound SGPR loop proof in `counted`.
//! 20: Unreachable CFG blocks pruned before SSA (old-main `31e7e781`, with
//! `ccfd8463`; there the bump was `64ced94c`, TRANSLATOR_VERSION 20 to 21).
pub const FORK_TRANSLATOR_REVISION: u32 = 20;

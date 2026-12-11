//! End-to-end tests of synthetic GFX10 VALU shaders lowered to DXIL, validated
//! by `dxil.dll` when present, and executed on the host GPU and WARP.
//!
//! Covers RDNA2 hardware semantics that differ from naive DXIL lowering:
//! `v_med3_f32`/`v_med3_f16` with NaN operands, `v_fract_f32`/`v_fract_f16`
//! near `1.0`, turn-range reduction for `v_sin_*`/`v_cos_*`, and the LDS
//! float atomics `ds_min_f32`/`ds_max_f32`.

use super::host::{Dispatch, Host, Root, View};
use super::{HostShader, lower, validator};
use crate::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use crate::{io, ir, resource, structure};

const S_ENDPGM: u32 = 0xBF81_0000;

/// SOP1 `s_mov_b32 sdst, src0`.
const fn s_mov_b32(sdst: u8, src0: u8) -> u32 {
    0xBE80_0000 | (sdst as u32) << 16 | 0x03 << 8 | src0 as u32
}

/// SOP2 `op sdst, src0, src1`.
const fn sop2(op: u8, sdst: u8, src0: u8, src1: u8) -> u32 {
    0x8000_0000
        | (op as u32 & 0x7F) << 23
        | (sdst as u32 & 0x7F) << 16
        | (src1 as u32) << 8
        | src0 as u32
}

/// SOPK `op sdst, simm16`; the compares read `sdst` as their operand.
const fn sopk(op: u8, sdst: u8, simm16: u16) -> u32 {
    0xB000_0000 | (op as u32 & 0x1F) << 23 | (sdst as u32 & 0x7F) << 16 | simm16 as u32
}

/// SMEM `s_load_dwordx4 s[dst:dst+3], s[base:base+1], 0` (soffset = null).
const fn s_load_dwordx4(dst: u8, base: u8) -> [u32; 2] {
    [
        0x3D << 26 | 0x02 << 18 | (dst as u32) << 6 | (base as u32 >> 1),
        125 << 25,
    ]
}

/// VOP1 `op vdst, src0` (`src0`: 0..105 = SGPR, 256..511 = VGPR).
pub(super) const fn vop1(op: u16, vdst: u8, src0: u16) -> u32 {
    0x7E00_0000 | (vdst as u32) << 17 | (op as u32) << 9 | (src0 as u32 & 0x1FF)
}

/// VOP3 `op vdst, src0, src1, src2` (no modifiers).
pub(super) const fn vop3(op: u16, vdst: u8, src0: u16, src1: u16, src2: u16) -> [u32; 2] {
    vop3_mod(op, vdst, src0, src1, src2, 0, 0, 0, false)
}

/// VOP3 `op vdst, src0, src1, src2` with explicit `abs`, `neg`, `omod`, `clamp`.
#[allow(clippy::too_many_arguments)]
const fn vop3_mod(
    op: u16,
    vdst: u8,
    src0: u16,
    src1: u16,
    src2: u16,
    abs: u8,
    neg: u8,
    omod: u8,
    clamp: bool,
) -> [u32; 2] {
    [
        0x35 << 26
            | (op as u32 & 0x3FF) << 16
            | (clamp as u32) << 15
            | (abs as u32 & 7) << 8
            | vdst as u32,
        (neg as u32 & 7) << 29
            | (omod as u32 & 3) << 27
            | (src0 as u32 & 0x1FF)
            | (src1 as u32 & 0x1FF) << 9
            | (src2 as u32 & 0x1FF) << 18,
    ]
}

/// MUBUF `buffer_store_dword vdata, off, s[srsrc:srsrc+3], 0 offset:byte_off`.
const fn buffer_store_dword(vdata: u8, srsrc: u8, byte_off: u16) -> [u32; 2] {
    [
        0x38 << 26 | 0x1C << 18 | (byte_off as u32 & 0xFFF),
        0x80 << 24 | ((srsrc as u32 >> 2) & 0x1F) << 16 | (vdata as u32) << 8,
    ]
}

const fn sgpr(n: u8) -> u16 {
    n as u16
}

pub(super) const fn vgpr(n: u8) -> u16 {
    256 + n as u16
}

/// Builds and lowers a 1-thread synthetic RDNA2 compute shader that receives
/// 4 dwords of root constants in `s0..s3`, runs `body` (leaving its result in
/// `v0`), and stores `v0` to dword 0 of the raw UAV at heap index 0.
pub(super) fn build_valu_cs(body: &[u32]) -> HostShader {
    build_cs(body, 1, 0)
}

/// [`build_valu_cs`] with `threads` threads in x (thread index in `v0`
/// on entry, before `body`) and `lds_bytes` of LDS (a multiple of 512).
fn build_cs(body: &[u32], threads: u32, lds_bytes: u32) -> HostShader {
    let mut words = Vec::new();
    // s[4:5] = descriptor table address (heap index 0 -> byte offset 0).
    words.push(s_mov_b32(5, 0x80)); // inline constant 0
    words.extend_from_slice(&s_load_dwordx4(8, 4));
    // Copy root constants s0..s3 into v1..v4 so VALU instructions operate on
    // VGPRs just as they do in real shaders.
    for i in 0..4u8 {
        words.push(vop1(0x001, i + 1, sgpr(i))); // v_mov_b32
    }
    words.extend_from_slice(body);
    words.extend_from_slice(&buffer_store_dword(0, 8, 0));
    words.push(S_ENDPGM);

    let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 8,
        layout: vec![
            RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 4,
            user_data: 4,
            slot: 1,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: (5 << 1) | ((lds_bytes / 512) << 15), // 5 user SGPRs: s0..s4
            threads: [threads, 1, 1],
        }),
        code,
    };

    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res =
        resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource::track");
    let io = io::raise(&p, &native).expect("io::raise");
    let lowered = lower::lower(&lower::Parts {
        native: &native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    })
    .expect("lower");

    let shader = HostShader {
        stage: HwStage::Cs,
        dxil: lowered.dxil,
        user_data: lowered.user_data,
        samplers: lowered.samplers,
        static_samplers: Vec::new(),
        root_cbvs: lowered.root_cbvs,
        root_srvs: lowered.root_srvs,
        root_uavs: lowered.root_uavs,
        root_indexed_views: res.root_indexed_views,
        half_views: Vec::new(),
    };

    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = shader.dxil.clone();
        let ours = copy[4..20].to_vec();
        v.validate(&mut copy).expect("DXIL validation failed");
        assert_eq!(copy[4..20], ours[..], "container hash mismatch");
    }

    shader
}

/// One GPU test at a time. With these tests on the hardware adapter and WARP
/// from several test threads at once, now and then none of their dispatches
/// ever completes and the test binary hangs; and two GPU tests at once on
/// WARP can end the test process with an access violation. Other GPU test
/// modules take this lock too.
pub(super) static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Runs `shader` on every available SM 6.6 host (hardware GPU and WARP) for
/// each 4-dword input set and invokes `check(backend, case_index, inputs, result_dword)`.
pub(super) fn run_cases(
    shader: &HostShader,
    cases: &[[u32; 4]],
    check: impl FnMut(&str, usize, [u32; 4], u32),
) {
    run_cases_on(shader, cases, &[("hardware", false), ("warp", true)], check);
}

fn run_cases_on(
    shader: &HostShader,
    cases: &[[u32; 4]],
    devices: &[(&str, bool)],
    mut check: impl FnMut(&str, usize, [u32; 4], u32),
) {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut ran = 0;
    let mut no_wave32 = false;
    for &(label, warp) in devices {
        let host = match Host::new(warp) {
            Ok(host) => host,
            Err(e) => {
                eprintln!("no SM 6.6 {label} device ({e}); skipped");
                continue;
            }
        };
        let (root, pso) = match host.compute_pipeline(shader) {
            Ok(p) => p,
            // A 64-lane-only host refuses a pipeline that declares WaveSize(32).
            Err(e) if !host.runs_wave32() => {
                eprintln!("{label}: no 32-lane waves, compute_pipeline skipped ({e})");
                no_wave32 = true;
                continue;
            }
            Err(e) => panic!("{label}: compute_pipeline failed: {e}"),
        };
        for (i, &inputs) in cases.iter().enumerate() {
            let mut ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
            for u in &shader.user_data {
                ud[u.index as usize] = match (u.root, u.slot) {
                    (RootType::Constants, 0) => inputs[u.dword as usize],
                    (RootType::Table, 1) => 0,
                    other => panic!("unexpected user data {other:?}"),
                };
            }
            let out = host
                .dispatch(
                    &root,
                    &pso,
                    &Dispatch {
                        roots: vec![(0, Root::Constants(ud))],
                        views: &[View::RawUav(1)],
                        samplers: &[],
                        groups: [1, 1, 1],
                    },
                )
                .unwrap_or_else(|e| panic!("{label}: dispatch failed: {e}"));
            check(label, i, inputs, out[0][0]);
        }
        ran += 1;
    }
    if ran == 0 && no_wave32 {
        // The pipeline needs 32-lane waves, which this host does not run.
        return;
    }
    if ran == 0 && devices.iter().all(|&(_, warp)| !warp) {
        // A case for the hardware adapter alone, on a machine without one.
        eprintln!("no SM 6.6 hardware device; a hardware-only case not run");
        return;
    }
    assert!(ran > 0, "no SM 6.6 device available ({devices:?})");
}

#[test]
fn scalar_quad_masks_pack_nibbles_and_set_scc() {
    let pack_words = |opcode: u32| {
        [
            0xBE90_0000 | opcode << 8, // s_quadmask s16, s0 (pairs for b64)
            sop2(0x0a, 18, 129, 128),  // s_cselect_b32 s18, 1, 0
            sop2(0x1e, 18, 18, 144),   // s_lshl_b32 s18, s18, 16
            sop2(0x10, 16, 16, 18),    // s_or_b32 s16, s16, s18
            vop1(1, 0, sgpr(16)),      // v_mov_b32 v0, s16
        ]
    };
    let cases = [
        ([0, 0, 0, 0], [0, 0]),
        ([0x8000_0420, 0x0100_0001, 0, 0], [0x1_0086, 0x1_4186]),
        ([0, 0x8000_0000, 0, 0], [0, 0x1_8000]),
        ([u32::MAX, u32::MAX, 0, 0], [0x1_00ff, 0x1_ffff]),
    ];
    let inputs = cases.map(|(input, _)| input);
    for (wide, opcode) in [0x2c, 0x2d].into_iter().enumerate() {
        let shader = build_valu_cs(&pack_words(opcode));
        run_cases(&shader, &inputs, |backend, i, _, got| {
            assert_eq!(got, cases[i].1[wide], "{backend}, opcode {opcode:#x}");
        });
    }
    let high = build_valu_cs(&[
        0xBE90_2D00, // s_quadmask_b64 s[16:17], s[0:1]
        vop1(1, 0, sgpr(17)),
    ]);
    run_cases(&high, &inputs, |backend, _, _, got| {
        assert_eq!(got, 0, "{backend}: high dword");
    });
}

fn is_f16_nan(bits: u16) -> bool {
    (bits & 0x7FFF) > 0x7C00
}

#[test]
fn a_branch_to_fallthrough_keeps_both_values_at_a_join() {
    let shader = build_valu_cs(&[
        0xBF06_0100,             // s_cmp_eq_u32 s0, s1
        0xBF85_0002,             // s_cbranch_scc1 -> the s2 = 1 path
        s_mov_b32(2, 128),       // s2 = 0
        0xBF82_0002,             // s_branch -> the join
        s_mov_b32(2, 129),       // s2 = 1
        0xBF85_0000,             // s_cbranch_scc1 -> the following instruction
        vop1(0x001, 0, sgpr(2)), // join: v0 = s2
    ]);
    run_cases(
        &shader,
        &[[7, 7, 0, 0], [7, 5, 0, 0]],
        |backend, _, inputs, actual| {
            assert_eq!(actual, u32::from(inputs[0] == inputs[1]), "{backend}");
        },
    );
}

fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = (bits >> 10) & 0x1F;
    let mant = bits & 0x3FF;
    let f32_bits = match exp {
        0 => {
            if mant == 0 {
                sign
            } else {
                let mut m = u32::from(mant);
                let mut e = 127 - 14;
                while (m & 0x400) == 0 {
                    m <<= 1;
                    e -= 1;
                }
                sign | (e << 23) | ((m & 0x3FF) << 13)
            }
        }
        0x1F => sign | (0xFF << 23) | (u32::from(mant) << 13),
        _ => sign | ((u32::from(exp) + 112) << 23) | (u32::from(mant) << 13),
    };
    f32::from_bits(f32_bits)
}

/// MTBUF `op vdata, off, s[srsrc:srsrc+3], 0 format:format` (at byte 0).
const fn mtbuf(op: u8, vdata: u8, srsrc: u8, format: u8) -> [u32; 2] {
    [
        0x3A << 26 | (format as u32 & 0x7F) << 19 | (op as u32 & 7) << 16,
        0x80 << 24
            | (op as u32 >> 3 & 1) << 21
            | (srsrc as u32 >> 2 & 0x1F) << 16
            | (vdata as u32) << 8,
    ]
}

/// Stores `v1` to the buffer, then reads it back into `v0` with the tbuffer
/// load `op` in buffer format `format`.
fn tbuffer_load_of_v1(op: u8, format: u8) -> HostShader {
    let mut body = buffer_store_dword(1, 8, 0).to_vec();
    body.extend(mtbuf(op, 0, 8, format));
    build_valu_cs(&body)
}

#[test]
fn tbuffer_d16_loads_pack_two_channels_per_dword() {
    // tbuffer_load_format_d16_x and tbuffer_load_format_d16_xy.
    let (x, xy) = (8, 9);
    // (opcode, format, dword stored, dword loaded)
    let cases: &[(u8, u8, u32, u32)] = &[
        // 16_16_FLOAT: the f16 pair (1.0, 2.0) as it was stored.
        (xy, 29, 0x4000_3C00, 0x4000_3C00),
        // 16_16_UINT: the 16-bit integers as they were stored.
        (xy, 27, 0xBEEF_1234, 0xBEEF_1234),
        // 16_16_UNORM: 0.0 and 1.0, as f16.
        (xy, 23, 0xFFFF_0000, 0x3C00_0000),
        // 16_FLOAT, one channel: the high half is 0.
        (x, 13, 0x4000_3C00, 0x0000_3C00),
    ];
    for &(op, format, stored, want) in cases {
        let shader = tbuffer_load_of_v1(op, format);
        run_cases(&shader, &[[stored, 0, 0, 0]], |backend, _, _, got| {
            assert_eq!(
                got, want,
                "{backend}: d16 opcode {op} format {format} of {stored:#010x} = {got:#010x}, want {want:#010x}",
            );
        });
    }
}

#[test]
fn normalized_buffer_formats_load_their_ends_exactly() {
    // tbuffer_load_format_x.
    let x = 0;
    // (format, dword stored, value loaded)
    let cases: &[(u8, u32, f32)] = &[
        (1, 0xFF, 1.0),   // 8_UNORM
        (7, 0xFFFF, 1.0), // 16_UNORM
        (2, 0x7F, 1.0),   // 8_SNORM: the top, the one above the lowest, the lowest
        (2, 0x81, -1.0),
        (2, 0x80, -1.0),
        (8, 0x7FFF, 1.0), // 16_SNORM
        (8, 0x8001, -1.0),
        (8, 0x8000, -1.0),
    ];
    for &(format, stored, want) in cases {
        let shader = tbuffer_load_of_v1(x, format);
        run_cases(&shader, &[[stored, 0, 0, 0]], |backend, _, _, got| {
            assert_eq!(
                got,
                want.to_bits(),
                "{backend}: format {format} of {stored:#x} = {got:#010x}, want {want}",
            );
        });
    }
}

/// Codes of the normalized formats sampled below: every 8-bit code; for
/// 16 bits a stride, the RX 6700 XT's division misses (257, 261, ...) and
/// the ends.
fn normalized_codes(bits: u32) -> Vec<u32> {
    if bits <= 10 {
        return (0..1 << bits).collect();
    }
    let edges = [
        1, 2, 3, 255, 256, 257, 261, 265, 269, 511, 512, 1000, 0x7FFF, 0x8000, 0x8001, 0xFFFE,
    ];
    (0..=0xFFFF).step_by(257).chain(edges).collect()
}

/// Every normalized code loads as the float nearest its exact quotient,
/// as the console's buffer unit converts it, not as the host divides (the
/// RX 6700 XT gave 125 of the 8-bit codes one ulp high and 16-bit codes
/// such as 257 one ulp low): unsigned and signed, 8, 10 (the x channel of
/// 2_10_10_10) and 16 bits, the signed formats' two lowest codes -1.0.
#[test]
fn normalized_buffer_formats_load_correctly_rounded_quotients() {
    let x = 0;
    // (format, bits, signed): 8_UNORM, 16_UNORM, 8_SNORM, 16_SNORM,
    // 2_10_10_10_UNORM and _SNORM.
    for (format, bits, signed) in [
        (1u8, 8u32, false),
        (7, 16, false),
        (2, 8, true),
        (8, 16, true),
        (50, 10, false),
        (51, 10, true),
    ] {
        let shader = tbuffer_load_of_v1(x, format);
        let cases: Vec<[u32; 4]> = normalized_codes(bits)
            .iter()
            .map(|&a| [a, 0, 0, 0])
            .collect();
        run_cases(&shader, &cases, |backend, _, [a, ..], got| {
            let want = if signed {
                let top = (1i32 << (bits - 1)) - 1;
                let s = ((a << (32 - bits)) as i32) >> (32 - bits);
                (s.max(-top) as f32 / top as f32).to_bits()
            } else {
                (a as f32 / ((1u32 << bits) - 1) as f32).to_bits()
            };
            let sign = if signed { "signed" } else { "unsigned" };
            assert_eq!(
                got, want,
                "{backend}: {bits}-bit {sign} normalized {a:#x} loads as {got:#010x}, want {want:#010x}"
            );
        });
    }
}

/// A title truncates `x * (2^n - 1)` back to the code it stored (the
/// material index a mesh program reads from a vertex colour's alpha, as
/// `v_mul_legacy_f32` by 255.0 then `v_cvt_u32_f32`): every code comes back
/// as itself, on hardware and WARP, which a quotient one ulp low breaks.
#[test]
fn normalized_codes_truncate_back_to_themselves() {
    let x = 0;
    for (format, bits) in [(1u8, 8u32), (7, 16)] {
        let scale = (((1u32 << bits) - 1) as f32).to_bits();
        let mut body = buffer_store_dword(1, 8, 0).to_vec();
        body.extend(mtbuf(x, 0, 8, format));
        // v_mul_legacy_f32 v0, literal, v0; v_cvt_u32_f32 v0, v0.
        body.extend([0x07 << 25 | 0xFF, scale]);
        body.push(vop1(0x07, 0, vgpr(0)));
        let shader = build_valu_cs(&body);
        let cases: Vec<[u32; 4]> = normalized_codes(bits)
            .iter()
            .map(|&a| [a, 0, 0, 0])
            .collect();
        run_cases(&shader, &cases, |backend, _, [a, ..], got| {
            assert_eq!(got, a, "{backend}: {bits}-bit code {a} comes back as {got}");
        });
    }
}

#[test]
fn packed_add_selects_halves_of_inline_constants() {
    // Add the inline constant 1/(2*pi) to v1 (zero) to read back its two halves.
    // The same GFX10 source field (248) has a different bit pattern for a
    // packed floating-point and a packed integer instruction.
    let cases = [
        // v_pk_add_f16 v0, 0x3118, v1
        ([0xcc0f4000, 0x1a0202f8], 0x0000_3118),
        // v_pk_add_f16 v0, 0x3118, v1 op_sel_hi:[0,1] (use low twice)
        ([0xcc0f4000, 0x120202f8], 0x3118_3118),
        // v_pk_add_u16 v0, 0x3e22f983, v1
        ([0xcc0a4000, 0x1a0202f8], 0x3e22_f983),
    ];
    for (words, expected) in cases {
        let shader = build_valu_cs(&words);
        run_cases(&shader, &[[0; 4]], |backend, _, _, got| {
            assert_eq!(got, expected, "{backend}: {words:08x?}");
        });
    }
}

/// The float `v_cvt_f32_f64` gives for `x`: Rust's rounding (to nearest
/// even), with results below the smallest normal float flushed to signed
/// zero as the console's default float mode does.
fn cvt_f32_f64_reference(x: f64) -> u32 {
    let r = x as f32;
    if r.is_subnormal() || (r == 0.0 && x != 0.0) {
        r.to_bits() & 0x8000_0000
    } else {
        r.to_bits()
    }
}

#[test]
#[ignore = "expects results below the smallest normal float flushed to zero; the IEEE lowering (v_cvt_f32_f64_matches_ieee754) is kept until the console's mode is checked"]
fn v_cvt_f32_f64_rounds_to_nearest_even() {
    // v_cvt_f32_f64 v0, v[1:2] (VOP1 opcode 0x0f)
    let shader = build_valu_cs(&[vop1(0x00f, 0, vgpr(1))]);
    let tie_even = 1.0f64 + f64::from(f32::EPSILON) / 2.0; // ties to 1.0
    let tie_odd = 1.0f64 + 1.5 * f64::from(f32::EPSILON); // ties up to 1 + 2 ulp
    let values = [
        0.0,
        -0.0,
        1.0,
        -2.5,
        std::f64::consts::PI,
        1.0e-3,
        123_456_789.123,
        tie_even,
        tie_odd,
        1.0 + f64::from(f32::EPSILON) * 0.75,
        f64::from(f32::MAX),
        f64::from(f32::MAX) * 1.000_000_1, // rounds to infinity
        1.0e300,
        -1.0e300,
        1.0e-40, // a float denormal: flushed
        -1.0e-300,
        f64::from(f32::MIN_POSITIVE),
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ];
    let inputs: Vec<[u32; 4]> = values
        .iter()
        .map(|x| {
            let b = x.to_bits();
            [b as u32, (b >> 32) as u32, 0, 0]
        })
        .collect();
    run_cases(&shader, &inputs, |backend, i, _, got| {
        let x = values[i];
        if x.is_nan() {
            assert!(
                f32::from_bits(got).is_nan(),
                "{backend}: cvt({x}) = {got:#010x}, want NaN"
            );
            return;
        }
        let want = cvt_f32_f64_reference(x);
        assert_eq!(
            got, want,
            "{backend}: cvt({x:e}) = {got:#010x}, want {want:#010x}"
        );
    });
}

/// The lane `v_permlane16_b32` (`cross` false) or `v_permlanex16_b32` reads
/// for `lane`, with selector dwords `s1` (lanes 0-7 of a row) and `s2`.
fn permlane_source(lane: u32, s1: u32, s2: u32, cross: bool) -> u32 {
    let sel = u64::from(s1) | u64::from(s2) << 32;
    let pick = (sel >> (4 * (lane & 15)) & 15) as u32;
    let row = if cross {
        (lane & !31) | ((lane & 16) ^ 16)
    } else {
        lane & !15
    };
    row | pick
}

#[test]
fn v_permlane16_and_x16_read_the_lanes_their_selectors_pick() {
    // 32 lanes, each with its lane number in v0; v1 = permute(v0, s0, s1);
    // lane `read` of v1 into s12, then into v0 for the store.
    let selectors: [(u32, u32); 3] = [
        (0x7654_3210, 0xfedc_ba98), // identity within the row
        (0x89ab_cdef, 0x0123_4567), // reversed
        (0x1111_1111, 0xf0f0_f0f0), // repeats
    ];
    for (op, cross) in [(0x377u16, false), (0x378, true)] {
        for read in [0u8, 5, 15, 16, 22, 31] {
            let mut body = Vec::new();
            body.extend_from_slice(&vop3(op, 1, vgpr(0), sgpr(0), sgpr(1)));
            // v_readlane_b32 s12, v1, read (inline constant 128 + read)
            body.extend_from_slice(&vop3(0x360, 12, vgpr(1), 128 + u16::from(read), 0));
            body.push(vop1(0x001, 0, sgpr(12))); // v_mov_b32 v0, s12
            let shader = build_cs(&body, 32, 0);
            let inputs: Vec<[u32; 4]> = selectors.iter().map(|&(a, b)| [a, b, 0, 0]).collect();
            // Cross-lane code declares WaveSize(32), which WARP's pipeline
            // creation refuses: hardware only.
            run_cases_on(
                &shader,
                &inputs,
                &[("hardware", false)],
                |backend, i, inp, got| {
                    let want = permlane_source(u32::from(read), inp[0], inp[1], cross);
                    assert_eq!(
                        got, want,
                        "{backend}: op {op:#x} selectors {:08x?}, lane {read}",
                        selectors[i]
                    );
                },
            );
        }
    }
}

#[test]
fn v_med3_f32_matches_rdna2_with_nan() {
    // v_med3_f32 v0, v1, v2, v3 (VOP3 opcode 0x157)
    let shader = build_valu_cs(&vop3(0x157, 0, vgpr(1), vgpr(2), vgpr(3)));
    let nan = f32::NAN.to_bits();
    let f = f32::to_bits;

    let cases: &[([u32; 4], Option<f32>)] = &[
        // Normal medians (all orderings).
        ([f(1.0), f(2.0), f(3.0), 0], Some(2.0)),
        ([f(3.0), f(1.0), f(2.0), 0], Some(2.0)),
        ([f(-5.0), f(0.0), f(5.0), 0], Some(0.0)),
        ([f(1.0), f(1.0), f(2.0), 0], Some(1.0)),
        // One NaN: RDNA2 returns min3 of the non-NaN operands.
        ([f(1.0), f(2.0), nan, 0], Some(1.0)),
        ([nan, f(1.0), f(0.0), 0], Some(0.0)),
        ([nan, f(0.0), f(1.0), 0], Some(0.0)),
        ([f(2.0), nan, f(1.0), 0], Some(1.0)),
        ([f(-3.0), nan, f(4.0), 0], Some(-3.0)),
        // Two NaNs: returns the sole non-NaN operand.
        ([nan, f(5.0), nan, 0], Some(5.0)),
        ([nan, nan, f(-2.0), 0], Some(-2.0)),
        ([f(7.0), nan, nan, 0], Some(7.0)),
        // Three NaNs: returns NaN.
        ([nan, nan, nan, 0], None),
    ];

    let inputs: Vec<[u32; 4]> = cases.iter().map(|c| c.0).collect();
    run_cases(&shader, &inputs, |backend, i, inp, got| {
        let expect = cases[i].1;
        let got_f = f32::from_bits(got);
        match expect {
            Some(want) => assert_eq!(
                got_f,
                want,
                "{backend}: v_med3_f32({:?}, {:?}, {:?}) = {got_f} ({got:#010x}), want {want}",
                f32::from_bits(inp[0]),
                f32::from_bits(inp[1]),
                f32::from_bits(inp[2]),
            ),
            None => assert!(
                got_f.is_nan(),
                "{backend}: v_med3_f32(NaN, NaN, NaN) = {got_f} ({got:#010x}), want NaN",
            ),
        }
    });
}

/// RDNA2 orders -0 below +0 in its maximums and minimums; DXIL's FMax and
/// FMin compare and select, which can give either zero.
#[test]
fn max_and_min_order_negative_zero_below_positive_zero() {
    let (pz, nz) = (0_u32, 0x8000_0000_u32);
    // Each case has a -0 and a +0 among its first two operands.
    let cases = [
        [nz, pz, nz, 0],
        [pz, nz, nz, 0],
        [nz, pz, pz, 0],
        [pz, nz, pz, 0],
    ];
    let ops = [
        ("v_max_f32", 0x110, pz),
        ("v_min_f32", 0x10F, nz),
        ("v_max3_f32", 0x154, pz),
        ("v_min3_f32", 0x151, nz),
    ];
    for (name, op, want) in ops {
        let shader = build_valu_cs(&vop3(op, 0, vgpr(1), vgpr(2), vgpr(3)));
        run_cases(&shader, &cases, |backend, _, inp, got| {
            assert_eq!(got, want, "{backend}: {name} {inp:x?}");
        });
    }
}

/// The f16 forms go through the same `max_min` helper, after widening to f32.
#[test]
fn f16_max_and_min_order_negative_zero_below_positive_zero() {
    let (pz, nz) = (0_u32, 0x8000_u32);
    let cases = [
        [nz, pz, nz, 0],
        [pz, nz, nz, 0],
        [nz, pz, pz, 0],
        [pz, nz, pz, 0],
    ];
    let ops = [
        ("v_max_f16", 0x139, pz),
        ("v_min_f16", 0x13A, nz),
        ("v_max3_f16", 0x354, pz),
        ("v_min3_f16", 0x351, nz),
    ];
    for (name, op, want) in ops {
        let shader = build_valu_cs(&vop3(op, 0, vgpr(1), vgpr(2), vgpr(3)));
        run_cases(&shader, &cases, |backend, _, inp, got| {
            // The f16 result is the low half of v0.
            assert_eq!(got & 0xFFFF, want, "{backend}: {name} {inp:x?}");
        });
    }
}

#[test]
fn v_min3_max3_med3_integer_forms_match_rdna2() {
    // v_{min3,max3,med3}_{i32,u32} v0, v1, v2, v3 (VOP3 0x152..0x159).
    type Pick = fn([u32; 3]) -> u32;
    let ops: [(&str, u16, Pick); 6] = [
        ("v_min3_i32", 0x152, |t| {
            t.into_iter().min_by_key(|&x| x as i32).unwrap()
        }),
        ("v_min3_u32", 0x153, |t| t.into_iter().min().unwrap()),
        ("v_max3_i32", 0x155, |t| {
            t.into_iter().max_by_key(|&x| x as i32).unwrap()
        }),
        ("v_max3_u32", 0x156, |t| t.into_iter().max().unwrap()),
        ("v_med3_i32", 0x158, |mut t| {
            t.sort_by_key(|&x| x as i32);
            t[1]
        }),
        ("v_med3_u32", 0x159, |mut t| {
            t.sort_unstable();
            t[1]
        }),
    ];
    // Every ordering of three values, with the sign bit set on some so that
    // the signed and unsigned answers differ.
    let values = [0u32, 1, 0x7FFF_FFFF, 0x8000_0000, 0xFFFF_FFFF];
    let mut cases = Vec::new();
    for a in values {
        for b in values {
            for c in values {
                cases.push([a, b, c, 0]);
            }
        }
    }
    for (name, op, pick) in ops {
        let shader = build_valu_cs(&vop3(op, 0, vgpr(1), vgpr(2), vgpr(3)));
        run_cases(&shader, &cases, |backend, _, inp, got| {
            let want = pick([inp[0], inp[1], inp[2]]);
            assert_eq!(
                got, want,
                "{backend}: {name}({:#010x}, {:#010x}, {:#010x}) = {got:#010x}, want {want:#010x}",
                inp[0], inp[1], inp[2],
            );
        });
    }
}

#[test]
fn v_med3_f16_matches_rdna2_with_nan() {
    // v_med3_f16 v0, v1, v2, v3 (VOP3 opcode 0x357)
    let shader = build_valu_cs(&vop3(0x357, 0, vgpr(1), vgpr(2), vgpr(3)));
    let h0 = 0x0000u32; // 0.0
    let h1 = 0x3C00u32; // 1.0
    let h2 = 0x4000u32; // 2.0
    let h3 = 0x4200u32; // 3.0
    let h5 = 0x4500u32; // 5.0
    let hn2 = 0xC000u32; // -2.0
    let nan = 0x7E00u32;

    let cases: &[([u32; 4], Option<u16>)] = &[
        ([h1, h2, h3, 0], Some(h2 as u16)),
        ([hn2, h0, h3, 0], Some(h0 as u16)),
        ([h1, h2, nan, 0], Some(h1 as u16)),
        ([nan, h1, h0, 0], Some(h0 as u16)),
        ([nan, h0, h1, 0], Some(h0 as u16)),
        ([h2, nan, h1, 0], Some(h1 as u16)),
        ([nan, h5, nan, 0], Some(h5 as u16)),
        ([nan, nan, nan, 0], None),
    ];

    let inputs: Vec<[u32; 4]> = cases.iter().map(|c| c.0).collect();
    run_cases(&shader, &inputs, |backend, i, inp, got| {
        let expect = cases[i].1;
        let got_h = got as u16;
        match expect {
            Some(want) => assert_eq!(
                got_h, want,
                "{backend}: v_med3_f16({:#06x}, {:#06x}, {:#06x}) = {got_h:#06x}, want {want:#06x}",
                inp[0], inp[1], inp[2],
            ),
            None => assert!(
                is_f16_nan(got_h),
                "{backend}: v_med3_f16(NaN, NaN, NaN) = {got_h:#06x}, want NaN",
            ),
        }
    });
}

/// `v_cmp_lg_*` is "less or greater": ordered and not equal, so false when
/// either operand is a NaN (RDNA2 ISA; the same on gfx1036 hardware).
#[test]
fn v_cmp_lg_is_false_for_nan() {
    // v_cmp_lg_{f32,f16}_e64 s20, v1, v2 (VOPC 0x005 / 0x0cd in VOP3);
    // v_cndmask_b32_e64 v0, 0, 1, s20 (VOP3 0x101)
    let nan = f32::NAN.to_bits();
    let (inf, ninf) = (f32::INFINITY.to_bits(), f32::NEG_INFINITY.to_bits());
    let f = f32::to_bits;
    let f32_cases: &[([u32; 4], u32)] = &[
        ([f(1.0), f(2.0), 0, 0], 1),
        ([f(2.0), f(1.0), 0, 0], 1),
        ([f(1.0), f(1.0), 0, 0], 0),
        ([f(0.0), f(-0.0), 0, 0], 0),
        ([inf, ninf, 0, 0], 1),
        ([inf, inf, 0, 0], 0),
        ([nan, f(1.0), 0, 0], 0),
        ([f(1.0), nan, 0, 0], 0),
        ([nan, nan, 0, 0], 0),
        ([0x7F80_0001, f(0.0), 0, 0], 0), // a signalling NaN
    ];
    let f16_cases: &[([u32; 4], u32)] = &[
        ([0x3C00, 0x4000, 0, 0], 1),
        ([0x4000, 0x3C00, 0, 0], 1),
        ([0x3C00, 0x3C00, 0, 0], 0),
        ([0x0000, 0x8000, 0, 0], 0),
        ([0x7C00, 0xFC00, 0, 0], 1),
        ([0x7E00, 0x3C00, 0, 0], 0),
        ([0x3C00, 0x7E00, 0, 0], 0),
        ([0x7E00, 0x7E00, 0, 0], 0),
        ([0x7C01, 0x0000, 0, 0], 0),           // a signalling NaN
        ([0xABCD_3C00, 0x1234_7E00, 0, 0], 0), // only the low halves are read
    ];
    for (op, what, cases) in [
        (0x005u16, "v_cmp_lg_f32", f32_cases),
        (0x0cd, "v_cmp_lg_f16", f16_cases),
    ] {
        let mut body = vop3(op, 20, vgpr(1), vgpr(2), 0x80).to_vec();
        body.extend_from_slice(&vop3(0x101, 0, 0x80, 0x81, sgpr(20)));
        let shader = build_valu_cs(&body);
        let inputs: Vec<[u32; 4]> = cases.iter().map(|c| c.0).collect();
        run_cases(&shader, &inputs, |backend, i, inp, got| {
            let want = cases[i].1;
            assert_eq!(
                got, want,
                "{backend}: {what}({:#010x}, {:#010x}) = {got}, want {want}",
                inp[0], inp[1],
            );
        });
    }
}

#[test]
fn v_cvt_off_f32_i4_uses_the_signed_low_nibble() {
    // v_cvt_off_f32_i4 v0, v1 (VOP1 opcode 0x00e)
    let shader = build_valu_cs(&[vop1(0x00e, 0, vgpr(1))]);
    let nibble = |n: u32| (((n as i32) << 28) >> 28) as f32 / 16.0;

    let mut cases: Vec<u32> = (0..16).collect();
    // Bits above the low nibble are ignored.
    cases.extend([
        0xABCD_EF05,
        0xFFFF_FFF8,
        0x1234_5670,
        0x8000_000F,
        0x0000_00F7,
    ]);
    let inputs: Vec<[u32; 4]> = cases.iter().map(|&x| [x, 0, 0, 0]).collect();
    run_cases(&shader, &inputs, |backend, i, inp, got| {
        let want = nibble(cases[i]).to_bits();
        assert_eq!(
            got,
            want,
            "{backend}: v_cvt_off_f32_i4({:#010x}) = {got:#010x} ({:?}), want {want:#010x}",
            inp[0],
            f32::from_bits(got),
        );
    });
    // Spot-check the reference itself: 0x5 -> 0.3125, 0x8 -> -0.5, 0xF -> -0.0625.
    assert_eq!(nibble(0xABCD_EF05), 0.3125);
    assert_eq!(nibble(8), -0.5);
    assert_eq!(nibble(0xF), -0.0625);
}

#[test]
fn v_fract_f32_never_returns_one() {
    // v_fract_f32 v0, v1 (VOP1 opcode 0x020)
    let shader = build_valu_cs(&[vop1(0x020, 0, vgpr(1))]);
    let f = f32::to_bits;
    let below_one = 0x3F7F_FFFFu32;

    let cases: &[(u32, Option<u32>)] = &[
        // Tiny negatives: must clamp strictly below 1.0 (not 0x3f800000).
        (f(-1e-10), Some(below_one)),
        (f(-1e-8), Some(below_one)),
        (f(-2.0f32.powi(-25)), Some(below_one)),
        (f(-2.0f32.powi(-24)), Some(below_one)),
        // Normal values.
        (f(0.0), Some(f(0.0))),
        (f(-0.0), Some(f(0.0))),
        (f(0.25), Some(f(0.25))),
        (f(3.75), Some(f(0.75))),
        (f(-0.25), Some(f(0.75))),
        (f(-3.25), Some(f(0.75))),
        (f(1.0), Some(f(0.0))),
        (f(-1.0), Some(f(0.0))),
        // Non-finite inputs yield NaN.
        (f(f32::NAN), None),
        (f(f32::INFINITY), None),
        (f(f32::NEG_INFINITY), None),
    ];

    let inputs: Vec<[u32; 4]> = cases.iter().map(|&(x, _)| [x, 0, 0, 0]).collect();
    run_cases(&shader, &inputs, |backend, i, inp, got| {
        let expect = cases[i].1;
        match expect {
            Some(want) => assert_eq!(
                got,
                want,
                "{backend}: v_fract_f32({:?} / {:#010x}) = {got:#010x} ({:?}), want {want:#010x}",
                f32::from_bits(inp[0]),
                inp[0],
                f32::from_bits(got),
            ),
            None => assert!(
                f32::from_bits(got).is_nan(),
                "{backend}: v_fract_f32({:?}) = {got:#010x}, want NaN",
                f32::from_bits(inp[0]),
            ),
        }
    });
}

#[test]
fn v_fract_f16_never_returns_one() {
    // v_fract_f16 v0, v1 (VOP1 opcode 0x05f)
    let shader = build_valu_cs(&[vop1(0x05f, 0, vgpr(1))]);
    let below_one = 0x3BFFu16; // 1.0 - 2^-11

    assert_eq!(f16_to_f32(0x9400), -2.0f32.powi(-10));
    assert_eq!(f16_to_f32(0x9000), -2.0f32.powi(-11));
    assert_eq!(f16_to_f32(0x8C00), -2.0f32.powi(-12));

    let cases: &[(u16, Option<u16>)] = &[
        // Negatives in (-2^-11, 0): must clamp to 0x3BFF, never 0x3C00 (1.0).
        (0x8C00, Some(below_one)), // -2^-12
        (0x8400, Some(below_one)), // -2^-14
        (0x8001, Some(below_one)), // -2^-24 (smallest negative f16 subnormal)
        (0x9000, Some(below_one)), // -2^-11 (exact 1 - 2^-11 = 0x3BFF)
        (0x9400, Some(0x3BFE)),    // -2^-10 (exact 1 - 2^-10 = 0x3BFE)
        // Normal values.
        (0x0000, Some(0x0000)), // 0.0 -> 0.0
        (0x3400, Some(0x3400)), // 0.25 -> 0.25
        (0xB400, Some(0x3A00)), // -0.25 -> 0.75
        (0x4300, Some(0x3800)), // 3.5 -> 0.5
        (0x3C00, Some(0x0000)), // 1.0 -> 0.0
        // Non-finite inputs yield NaN.
        (0x7E00, None), // NaN
        (0x7C00, None), // +inf
        (0xFC00, None), // -inf
    ];

    let inputs: Vec<[u32; 4]> = cases
        .iter()
        .map(|&(x, _)| [u32::from(x), 0, 0, 0])
        .collect();
    run_cases(&shader, &inputs, |backend, i, inp, got| {
        let expect = cases[i].1;
        let got_h = got as u16;
        match expect {
            Some(want) => assert_eq!(
                got_h, want,
                "{backend}: v_fract_f16({:#06x}) = {got_h:#06x}, want {want:#06x}",
                inp[0],
            ),
            None => assert!(
                is_f16_nan(got_h),
                "{backend}: v_fract_f16({:#06x}) = {got_h:#06x}, want NaN",
                inp[0],
            ),
        }
    });
}

/// RDNA2's flt16_to_snorm16 / flt16_to_unorm16: clamp, scale by 32767 or
/// 65535, round the exact product to nearest even; NaN gives 0.
fn cvt_norm16_reference(bits: u16, signed: bool) -> u16 {
    let x = f16_to_f32(bits);
    if x.is_nan() {
        return 0;
    }
    let (lo, scale) = if signed {
        (-1.0, 32767.0)
    } else {
        (0.0, 65535.0)
    };
    // f64 holds the product of an f16 and a 16-bit scale exactly.
    let p = f64::from(x.clamp(lo, 1.0)) * scale;
    p.round_ties_even() as i32 as u16
}

#[test]
fn v_cvt_norm_i16_and_u16_f16_round_the_exact_product() {
    // Every 251st f16 pattern, plus the values where an f32 product would
    // round before the rounding to an integer, ties, and the edges.
    let mut bits: Vec<u16> = (0..=u16::MAX).step_by(251).collect();
    bits.extend([
        0x0000, 0x8000, 0x0001, 0x8001, 0x03FF, 0x0400, 0x3800, 0xB800, 0x3801, 0xB801, 0x37FF,
        0x3BFF, 0xBBFF, 0x3C00, 0xBC00, 0x3C01, 0x7BFF, 0x7C00, 0xFC00, 0x7E00, 0xFE00, 0x7C01,
        0x3A9B, 0xBA9B, 0x2E66, 0x1400,
    ]);
    for (op, signed, what) in [
        (0x063u16, true, "v_cvt_norm_i16_f16"),
        (0x064, false, "v_cvt_norm_u16_f16"),
    ] {
        // v_cvt_norm_*16_f16 v0, v1 (VOP1); v0's high half starts at 0.
        let shader = build_valu_cs(&[vop1(0x001, 0, 128), vop1(op, 0, vgpr(1))]);
        let inputs: Vec<[u32; 4]> = bits.iter().map(|&b| [u32::from(b), 0, 0, 0]).collect();
        run_cases(&shader, &inputs, |backend, i, _, got| {
            let want = cvt_norm16_reference(bits[i], signed);
            assert_eq!(
                got,
                u32::from(want),
                "{backend}: {what}({:#06x}) = {got:#010x}, want {want:#06x}",
                bits[i],
            );
        });
    }
}

#[test]
fn v_sin_and_v_cos_f32_reduce_large_turns() {
    let sin_shader = build_valu_cs(&[vop1(0x035, 0, vgpr(1))]);
    let cos_shader = build_valu_cs(&[vop1(0x036, 0, vgpr(1))]);
    let f = f32::to_bits;
    let half_sqrt2 = std::f32::consts::FRAC_1_SQRT_2;

    let sin_cases: &[(f32, Option<f32>)] = &[
        (0.0, Some(0.0)),
        (0.25, Some(1.0)),
        (255.0, Some(0.0)),
        (255.25, Some(1.0)),
        (255.5, Some(0.0)),
        (-255.25, Some(-1.0)),
        (10_000.125, Some(half_sqrt2)),
        (f32::NAN, None),
        (f32::INFINITY, None),
        (f32::NEG_INFINITY, None),
    ];
    let sin_inputs: Vec<[u32; 4]> = sin_cases.iter().map(|&(x, _)| [f(x), 0, 0, 0]).collect();
    run_cases(&sin_shader, &sin_inputs, |backend, i, inp, got| {
        let expect = sin_cases[i].1;
        let got_f = f32::from_bits(got);
        match expect {
            Some(want) => assert!(
                (got_f - want).abs() < 1e-5,
                "{backend}: v_sin_f32({}) = {got_f}, want {want} (err = {})",
                f32::from_bits(inp[0]),
                (got_f - want).abs(),
            ),
            None => assert!(
                got_f.is_nan(),
                "{backend}: v_sin_f32({}) = {got_f}, want NaN",
                f32::from_bits(inp[0]),
            ),
        }
    });

    let cos_cases: &[(f32, Option<f32>)] = &[
        (0.0, Some(1.0)),
        (0.25, Some(0.0)),
        (255.0, Some(1.0)),
        (255.25, Some(0.0)),
        (255.5, Some(-1.0)),
        (-255.5, Some(-1.0)),
        (10_000.125, Some(half_sqrt2)),
        (f32::NAN, None),
        (f32::INFINITY, None),
        (f32::NEG_INFINITY, None),
    ];
    let cos_inputs: Vec<[u32; 4]> = cos_cases.iter().map(|&(x, _)| [f(x), 0, 0, 0]).collect();
    run_cases(&cos_shader, &cos_inputs, |backend, i, inp, got| {
        let expect = cos_cases[i].1;
        let got_f = f32::from_bits(got);
        match expect {
            Some(want) => assert!(
                (got_f - want).abs() < 1e-5,
                "{backend}: v_cos_f32({}) = {got_f}, want {want} (err = {})",
                f32::from_bits(inp[0]),
                (got_f - want).abs(),
            ),
            None => assert!(
                got_f.is_nan(),
                "{backend}: v_cos_f32({}) = {got_f}, want NaN",
                f32::from_bits(inp[0]),
            ),
        }
    });

    // Main's `trig_turns` preserves sin(-0.0) = -0.0 and produces exact +0.0 at
    // half-turns (sin) and quarter-turns (cos).
    let exact_sin: &[(u32, u32)] = &[
        (0x8000_0000, 0x8000_0000), // sin(-0.0) = -0.0
        (f(255.0), 0),              // sin(255.0) = +0.0
        (f(255.5), 0),              // sin(255.5) = +0.0
    ];
    let exact_sin_in: Vec<[u32; 4]> = exact_sin.iter().map(|&(x, _)| [x, 0, 0, 0]).collect();
    run_cases(&sin_shader, &exact_sin_in, |backend, i, inp, got| {
        let want = exact_sin[i].1;
        assert_eq!(
            got, want,
            "{backend}: v_sin_f32({:#010x}) = {got:#010x}, want {want:#010x}",
            inp[0],
        );
    });
    let exact_cos: &[(u32, u32)] = &[
        (f(0.25), 0),   // cos(0.25) = +0.0
        (f(255.25), 0), // cos(255.25) = +0.0
    ];
    let exact_cos_in: Vec<[u32; 4]> = exact_cos.iter().map(|&(x, _)| [x, 0, 0, 0]).collect();
    run_cases(&cos_shader, &exact_cos_in, |backend, i, inp, got| {
        let want = exact_cos[i].1;
        assert_eq!(
            got, want,
            "{backend}: v_cos_f32({:#010x}) = {got:#010x}, want {want:#010x}",
            inp[0],
        );
    });
}

#[test]
fn v_cvt_u16_and_i16_f16_saturate() {
    // v_mov_b32 v0, 0; v_cvt_u16_f16 / v_cvt_i16_f16 v0, v1 (VOP1 0x052 / 0x053).
    let cases: &[(u16, u16, u16)] = &[
        // (f16 input, u16 result, i16 result)
        (0x0000, 0, 0),          // 0
        (0x8000, 0, 0),          // -0
        (0x3E00, 1, 1),          // 1.5 -> 1 (toward zero)
        (0xBE00, 0, 0xFFFF),     // -1.5 -> 0 / -1
        (0x57D0, 125, 125),      // 125.0
        (0x7800, 32768, 32767),  // 32768 saturates i16
        (0x77FF, 32752, 32752),  // 32752, the largest f16 below 32768
        (0xF800, 0, 0x8000),     // -32768 fits i16
        (0xF801, 0, 0x8000),     // -32800 saturates i16
        (0x7BFF, 65504, 32767),  // max finite f16
        (0xFBFF, 0, 0x8000),     // -65504
        (0x7C00, 0xFFFF, 32767), // +inf
        (0xFC00, 0, 0x8000),     // -inf
        (0x7E00, 0, 0),          // NaN
        (0xFE00, 0, 0),          // -NaN
        (0x0001, 0, 0),          // smallest subnormal
    ];
    for (op, what, pick) in [
        (0x052u16, "v_cvt_u16_f16", 0usize),
        (0x053, "v_cvt_i16_f16", 1),
    ] {
        let shader = build_valu_cs(&[vop1(0x001, 0, 128), vop1(op, 0, vgpr(1))]);
        let inputs: Vec<[u32; 4]> = cases.iter().map(|c| [u32::from(c.0), 0, 0, 0]).collect();
        run_cases(&shader, &inputs, |backend, i, _, got| {
            let want = if pick == 0 { cases[i].1 } else { cases[i].2 };
            assert_eq!(
                got,
                u32::from(want),
                "{backend}: {what}({:#06x}) = {got:#010x}, want {want:#06x}",
                cases[i].0,
            );
        });
    }
}

/// `v_cvt_pk_u16_u32` / `v_cvt_pk_i16_i32` as Mesa's NIR defines `pack_uint_2x16` /
/// `pack_sint_2x16`, which ACO selects them for: each source saturated to 16 bits, src0 into the
/// low half, src1 into the high half.
fn cvt_pk16_reference(a: u32, b: u32, signed: bool) -> u32 {
    let half = |x: u32| {
        if signed {
            (x as i32).clamp(-32768, 32767) as u32 & 0xFFFF
        } else {
            x.min(0xFFFF)
        }
    };
    half(a) | half(b) << 16
}

#[test]
fn v_cvt_pk_u16_u32_and_i16_i32_saturate_each_half() {
    // The edges of both ranges, one past them, the ends of 32 bits, and values whose low 16
    // bits alone would read as in range (a truncation would pass them).
    let values = [
        0u32,
        1,
        0x7FFE,
        0x7FFF,
        0x8000,
        0xFFFE,
        0xFFFF,
        0x1_0000,
        0x1_0001,
        0x1_2345,
        0x7FFF_FFFF,
        0x8000_0000,
        0xFFFF_7FFF,
        0xFFFF_8000,
        0xFFFF_8001,
        0xFFFF_FFFE,
        0xFFFF_FFFF,
        0xDEAD_BEEF,
    ];
    let mut inputs = Vec::new();
    for &a in &values {
        for &b in &values {
            inputs.push([a, b, 0, 0]);
        }
    }
    for (op, signed, what) in [
        (0x36Au16, false, "v_cvt_pk_u16_u32"),
        (0x36B, true, "v_cvt_pk_i16_i32"),
    ] {
        // v_cvt_pk_*16_*32 v0, v1, v2 (VOP3); the root constants are in v1..v4.
        let shader = build_valu_cs(&vop3(op, 0, vgpr(1), vgpr(2), 0));
        run_cases(&shader, &inputs, |backend, _, [a, b, ..], got| {
            let want = cvt_pk16_reference(a, b, signed);
            assert_eq!(
                got, want,
                "{backend}: {what}({a:#x}, {b:#x}) = {got:#010x}, want {want:#010x}"
            );
        });
    }
}

#[test]
fn v_cvt_f16_u16_and_i16_widen_the_integer_first() {
    // v_mov_b32 v0, 0; v_cvt_f16_u16 / v_cvt_f16_i16 v0, v1 (VOP1 0x050 / 0x051).
    // Only integers f16 holds exactly: how the others round is the narrowing's
    // business, not this conversion's. `None`: the result depends on rounding.
    let cases: &[(u16, Option<u16>, Option<u16>)] = &[
        // (u16 / i16 input bits, f16 of the unsigned value, f16 of the signed value)
        (0x0000, Some(0x0000), Some(0x0000)), // 0
        (0x0001, Some(0x3C00), Some(0x3C00)), // 1.0
        (0x07FF, Some(0x67FF), Some(0x67FF)), // 2047, the last integer below 2048 that f16 holds
        (0x8000, Some(0x7800), Some(0xF800)), // 32768 / -32768
        (0xFC00, Some(0x7BE0), Some(0xE400)), // 64512 / -1024
        (0xFFFE, None, Some(0xC000)),         // 65534 does not fit f16 / -2
        (0xFFFF, None, Some(0xBC00)),         // 65535 does not fit f16 / -1
    ];
    for (op, what, pick) in [
        (0x050u16, "v_cvt_f16_u16", 0usize),
        (0x051, "v_cvt_f16_i16", 1),
    ] {
        let shader = build_valu_cs(&[vop1(0x001, 0, 128), vop1(op, 0, vgpr(1))]);
        let inputs: Vec<[u32; 4]> = cases.iter().map(|c| [u32::from(c.0), 0, 0, 0]).collect();
        run_cases(&shader, &inputs, |backend, i, _, got| {
            let want = if pick == 0 { cases[i].1 } else { cases[i].2 };
            let Some(want) = want else { return };
            assert_eq!(
                got,
                u32::from(want),
                "{backend}: {what}({:#06x}) = {got:#010x}, want {want:#06x}",
                cases[i].0,
            );
        });
    }
}

/// `v_fmac_f32` in the VOP3 encoding takes `neg[2]` (`-acc`) and `abs[2]` (`|acc|`) on its
/// accumulator, the destination register (upstream #3158). The rows are measured on RDNA2
/// (gfx1031, IEEE mode off, f32 denormals flushed) as published by the AnyPS5 project
/// (`VFmacF32AccumulatorModifiers.cpp`, 85129d854d); a NaN is compared as any NaN, as hosts
/// give NaNs bits of their own.
#[test]
fn v_fmac_f32_takes_the_accumulator_modifiers() {
    // ([a, b, acc], with neg[2], with abs[2])
    const ROWS: [([u32; 3], u32, u32); 16] = [
        (
            [0x3F80_0000, 0x4000_0000, 0x3F80_0000],
            0x3F80_0000,
            0x4040_0000,
        ),
        (
            [0x3F80_0000, 0x4000_0000, 0xBF80_0000],
            0x4040_0000,
            0x4040_0000,
        ),
        (
            [0x4000_0000, 0x4040_0000, 0xC0C0_0000],
            0x4140_0000,
            0x4140_0000,
        ),
        (
            [0x4000_0000, 0xC040_0000, 0xC0C0_0000],
            0x0000_0000,
            0x0000_0000,
        ),
        (
            [0x0000_0000, 0xBF80_0000, 0x0000_0000],
            0x8000_0000,
            0x0000_0000,
        ),
        (
            [0x0000_0000, 0xBF80_0000, 0x8000_0000],
            0x0000_0000,
            0x0000_0000,
        ),
        (
            [0x3F80_0000, 0x3F80_0000, 0x7F80_0000],
            0xFF80_0000,
            0x7F80_0000,
        ),
        (
            [0x3F80_0000, 0x3F80_0000, 0xFF80_0000],
            0x7F80_0000,
            0x7F80_0000,
        ),
        (
            [0x7F80_0000, 0x3F80_0000, 0xFF80_0000],
            0x7F80_0000,
            0x7F80_0000,
        ),
        (
            [0x3F80_0000, 0x3F80_0000, 0x7FC0_0001],
            0xFFC0_0001,
            0x7FC0_0001,
        ),
        (
            [0x3F80_0000, 0x3F80_0000, 0xFFA0_0000],
            0x7FA0_0000,
            0x7FA0_0000,
        ),
        (
            [0x3F80_0000, 0x3F80_0000, 0x0000_0001],
            0x3F80_0000,
            0x3F80_0000,
        ),
        (
            [0x0080_0000, 0x3F80_0000, 0x8080_0001],
            0x0100_0000,
            0x0100_0000,
        ),
        (
            [0x4040_0000, 0x3EAA_AAAB, 0xBF80_0000],
            0x4000_0000,
            0x4000_0000,
        ),
        (
            [0x7F7F_FFFF, 0x4000_0000, 0xFF7F_FFFF],
            0x7F80_0000,
            0x7F80_0000,
        ),
        (
            [0xBF80_0000, 0x4000_0000, 0x4000_0000],
            0xC080_0000,
            0x0000_0000,
        ),
    ];
    let nan = |x: u32| x & 0x7FFF_FFFF > 0x7F80_0000;
    let cases: Vec<[u32; 4]> = ROWS
        .iter()
        .map(|&([a, b, acc], _, _)| [a, b, acc, 0])
        .collect();
    for (label, abs, neg) in [("neg[2]", 0, 4), ("abs[2]", 4, 0)] {
        // v_mov_b32 v5, v3; v_fmac_f32 v5, v1, v2 (VOP3, the modifier on src2); v_mov_b32 v0, v5
        let mut body = vec![vop1(0x001, 5, vgpr(3))];
        body.extend(vop3_mod(0x12B, 5, vgpr(1), vgpr(2), 0, abs, neg, 0, false));
        body.push(vop1(0x001, 0, vgpr(5)));
        let shader = build_valu_cs(&body);
        run_cases(&shader, &cases, |backend, i, _, got| {
            let want = if neg != 0 { ROWS[i].1 } else { ROWS[i].2 };
            assert!(
                got == want || nan(got) && nan(want),
                "{backend}: {label} row {i}: {got:#010x}, want {want:#010x}"
            );
        });
    }
}

#[test]
fn s_cmpk_compares_against_the_extended_immediate() {
    // s_cmpk_<cond>_<type> s0, imm; s_cselect_b32 s6, 1, 0 (SOP2 0x0a, on SCC);
    // v_mov_b32 v0, s6. The signed forms sign-extend the 16-bit immediate, the
    // unsigned forms zero-extend it.
    type Cond = fn(i64, i64) -> bool;
    let conds: [(&str, Cond); 6] = [
        ("eq", |a, b| a == b),
        ("lg", |a, b| a != b),
        ("gt", |a, b| a > b),
        ("ge", |a, b| a >= b),
        ("lt", |a, b| a < b),
        ("le", |a, b| a <= b),
    ];
    // An immediate below and one at the sign bit; operands around each extension.
    let imms: [u16; 2] = [0x0005, 0x8000];
    let operands: [u32; 9] = [
        0,
        4,
        5,
        6,
        0x7FFF,
        0x8000,
        0xFFFF_8000,
        0xFFFF_FFFF,
        0x8000_0000,
    ];
    for (signed, first_op) in [(true, 0x003u8), (false, 0x009)] {
        for (k, (cond, holds)) in conds.iter().enumerate() {
            for imm in imms {
                let shader = build_valu_cs(&[
                    sopk(first_op + k as u8, 0, imm),
                    sop2(0x0a, 6, 129, 128),
                    vop1(0x001, 0, sgpr(6)),
                ]);
                let name = format!("s_cmpk_{cond}_{}32", if signed { "i" } else { "u" });
                let inputs: Vec<[u32; 4]> = operands.iter().map(|&v| [v, 0, 0, 0]).collect();
                run_cases(&shader, &inputs, |backend, i, _, got| {
                    let (a, b) = if signed {
                        (i64::from(operands[i] as i32), i64::from(imm as i16))
                    } else {
                        (i64::from(operands[i]), i64::from(imm))
                    };
                    let want = u32::from(holds(a, b));
                    assert_eq!(
                        got, want,
                        "{backend}: {name}({:#010x}, {imm:#06x}) = {got}, want {want}",
                        operands[i],
                    );
                });
            }
        }
    }
}

#[test]
fn v_sin_and_v_cos_f16_reduce_large_turns() {
    let sin_shader = build_valu_cs(&[vop1(0x060, 0, vgpr(1))]);
    let cos_shader = build_valu_cs(&[vop1(0x061, 0, vgpr(1))]);

    // Sanity-check the f16 bit encodings of large turns.
    assert_eq!(f16_to_f32(0x5BF8), 255.0);
    assert_eq!(f16_to_f32(0x5BFA), 255.25);
    assert_eq!(f16_to_f32(0x5BFC), 255.5);
    assert_eq!(f16_to_f32(0x7BFF), 65504.0);

    let sin_cases: &[(u16, Option<f32>)] = &[
        (0x5BF8, Some(0.0)),  // 255.0
        (0x5BFA, Some(1.0)),  // 255.25
        (0x5BFC, Some(0.0)),  // 255.5
        (0xDBFA, Some(-1.0)), // -255.25
        (0x7BFF, Some(0.0)),  // 65504.0 (largest finite f16, exact integer)
        (0x7E00, None),       // NaN
        (0x7C00, None),       // +inf
        (0xFC00, None),       // -inf
    ];
    let sin_inputs: Vec<[u32; 4]> = sin_cases
        .iter()
        .map(|&(x, _)| [u32::from(x), 0, 0, 0])
        .collect();
    run_cases(&sin_shader, &sin_inputs, |backend, i, inp, got| {
        let expect = sin_cases[i].1;
        let got_h = got as u16;
        match expect {
            Some(want) => {
                let got_f = f16_to_f32(got_h);
                assert!(
                    (got_f - want).abs() < 1e-3,
                    "{backend}: v_sin_f16({:#06x} = {}) = {got_f} ({got_h:#06x}), want {want}",
                    inp[0],
                    f16_to_f32(inp[0] as u16),
                );
            }
            None => assert!(
                is_f16_nan(got_h),
                "{backend}: v_sin_f16({:#06x}) = {got_h:#06x}, want NaN",
                inp[0],
            ),
        }
    });

    let cos_cases: &[(u16, Option<f32>)] = &[
        (0x5BF8, Some(1.0)),  // 255.0
        (0x5BFA, Some(0.0)),  // 255.25
        (0x5BFC, Some(-1.0)), // 255.5
        (0x7BFF, Some(1.0)),  // 65504.0 (largest finite f16, exact integer)
        (0x7E00, None),       // NaN
        (0x7C00, None),       // +inf
        (0xFC00, None),       // -inf
    ];
    let cos_inputs: Vec<[u32; 4]> = cos_cases
        .iter()
        .map(|&(x, _)| [u32::from(x), 0, 0, 0])
        .collect();
    run_cases(&cos_shader, &cos_inputs, |backend, i, inp, got| {
        let expect = cos_cases[i].1;
        let got_h = got as u16;
        match expect {
            Some(want) => {
                let got_f = f16_to_f32(got_h);
                assert!(
                    (got_f - want).abs() < 1e-3,
                    "{backend}: v_cos_f16({:#06x} = {}) = {got_f} ({got_h:#06x}), want {want}",
                    inp[0],
                    f16_to_f32(inp[0] as u16),
                );
            }
            None => assert!(
                is_f16_nan(got_h),
                "{backend}: v_cos_f16({:#06x}) = {got_h:#06x}, want NaN",
                inp[0],
            ),
        }
    });
}

/// A 32-bit literal in a signed 64-bit operand is sign-extended (an
/// unsigned one's is zero-extended): -100 compared with `v[1:2]`, and
/// shifted by `s_ashr_i64`.
#[test]
fn signed_64_bit_operands_sign_extend_their_literal() {
    const MINUS_100: u32 = -100_i32 as u32;
    let check = |name: &str, body: &[u32], cases: &[([u32; 4], u32)]| {
        let shader = build_valu_cs(body);
        let inputs: Vec<[u32; 4]> = cases.iter().map(|c| c.0).collect();
        run_cases(&shader, &inputs, |backend, i, inp, got| {
            let want = cases[i].1;
            assert_eq!(got, want, "{backend}: {name} {inp:x?}");
        });
    };
    // v_cmp_*_i64 s6, v[1:2], -100 (VOP3, literal src1), then
    // v_cndmask_b32 v0, 0, 1, s6.
    let compare = |op: u16| {
        let [a, b] = vop3(op, 6, vgpr(1), 255, 0);
        let [c, d] = vop3(0x101, 0, 0x80, 0x81, sgpr(6));
        [a, b, MINUS_100, c, d]
    };
    // An i64 as the two input dwords of `v[1:2]`.
    let pair = |n: i64| [n as u32, (n >> 32) as u32, 0, 0];
    let eq = [(pair(-100), 1), ([MINUS_100, 0, 0, 0], 0), (pair(0), 0)];
    check("v_cmp_eq_i64", &compare(0x0A2), &eq);
    let lt = [(pair(-200), 1), (pair(-50), 0), (pair(0), 0)];
    check("v_cmp_lt_i64", &compare(0x0A1), &lt);
    // s_ashr_i64 s[6:7], -100, 4; v_mov_b32 v0, s7: the high dword.
    let ashr = [sop2(0x23, 6, 255, 0x84), MINUS_100, vop1(0x001, 0, sgpr(7))];
    check("s_ashr_i64", &ashr, &[([0; 4], u32::MAX)]);
}

#[test]
fn bfe_signed_and_unsigned_match_rdna2() {
    // v_bfe_i32 v0, v1, v2, v3 (VOP3 opcode 0x149)
    let v_signed = build_valu_cs(&vop3(0x149, 0, vgpr(1), vgpr(2), vgpr(3)));
    // v_bfe_u32 v0, v1, v2, v3 (VOP3 opcode 0x148)
    let v_unsigned = build_valu_cs(&vop3(0x148, 0, vgpr(1), vgpr(2), vgpr(3)));
    // s_bfe_i32 s6, s0, s1 (SOP2 opcode 0x28: s1 = off[4:0] | width[22:16]); v_mov_b32 v0, s6
    let s_signed = build_valu_cs(&[sop2(0x28, 6, 0, 1), vop1(0x001, 0, sgpr(6))]);
    // s_bfe_u32 s6, s0, s1 (SOP2 opcode 0x27: s1 = off[4:0] | width[22:16]); v_mov_b32 v0, s6
    let s_unsigned = build_valu_cs(&[sop2(0x27, 6, 0, 1), vop1(0x001, 0, sgpr(6))]);
    // SCC = (result != 0), consumed by s_cselect_b32 s7, s2, s3.
    let s_signed_scc = build_valu_cs(&[
        sop2(0x28, 6, 0, 1),
        sop2(0x0A, 7, 2, 3),
        vop1(0x001, 0, sgpr(7)),
    ]);
    let s_unsigned_scc = build_valu_cs(&[
        sop2(0x27, 6, 0, 1),
        sop2(0x0A, 7, 2, 3),
        vop1(0x001, 0, sgpr(7)),
    ]);

    let signed_cases: &[([u32; 4], u32)] = &[
        // Field crosses bit 31: extends from bit 31.
        ([0xd2f9_0159, 28, 16, 0], 0xffff_fffd),
        ([0x8000_0000, 31, 4, 0], 0xffff_ffff),
        ([0x7000_0000, 28, 8, 0], 0x0000_0007),
        // Normal fields inside 32 bits.
        ([0x0000_0080, 4, 4, 0], 0xffff_fff8),
        ([0x0000_0070, 4, 4, 0], 0x0000_0007),
        // Edge widths: 0 yields 0; v_bfe masks width to 5 bits (32 -> 0),
        // while 31 extracts all remaining bits from offset 4.
        ([0xffff_ffff, 4, 0, 0], 0),
        ([0x8000_0000, 4, 31, 0], 0xf800_0000),
    ];
    let v_in: Vec<[u32; 4]> = signed_cases.iter().map(|c| c.0).collect();
    run_cases(&v_signed, &v_in, |backend, i, inp, got| {
        let want = signed_cases[i].1;
        assert_eq!(
            got, want,
            "{backend}: v_bfe_i32({:#010x}, {}, {}) = {got:#010x}, want {want:#010x}",
            inp[0], inp[1], inp[2],
        );
    });
    // v_bfe_{i32,u32} width is 5-bit (src2[4:0]), so width=32 wraps to 0.
    for (name, shader) in [("v_bfe_i32", &v_signed), ("v_bfe_u32", &v_unsigned)] {
        run_cases(shader, &[[0x8000_0000, 4, 32, 0]], |backend, _, _, got| {
            assert_eq!(got, 0, "{backend}: {name} width 32 should mask to 0");
        });
    }

    const WHEN_NZ: u32 = 0xAAAA_5555;
    const WHEN_ZERO: u32 = 0x1111_2222;
    let pack = |off: u32, width: u32| (off & 31) | ((width & 0x7F) << 16);

    // s_bfe_i32 width is 7-bit (src1[22:16]), so widths >= 32 keep all remaining bits
    // with sign extension from bit 31 (including width=64 where width & 31 == 0).
    let mut s_cases = signed_cases.to_vec();
    s_cases.extend([
        ([0x8000_0000, 4, 32, 0], 0xf800_0000),
        ([0x8000_0000, 0, 32, 0], 0x8000_0000),
        ([0x8000_0000, 4, 64, 0], 0xf800_0000),
        ([0xd2f9_0159, 28, 127, 0], 0xffff_fffd),
        ([0x0000_000f, 4, 32, 0], 0),
    ]);
    let mut s_in: Vec<[u32; 4]> = s_cases
        .iter()
        .map(|&(inp, _)| [inp[0], pack(inp[1], inp[2]), WHEN_NZ, WHEN_ZERO])
        .collect();
    // Unused bits src1[15:5] and src1[31:23] are ignored by hardware.
    s_cases.push(([0x8000_0000, 4, 32, 0], 0xf800_0000));
    s_in.push([0x8000_0000, 0xFF80_FFE0 | pack(4, 32), WHEN_NZ, WHEN_ZERO]);
    s_cases.push(([0xffff_ffff, 4, 0, 0], 0));
    s_in.push([0xffff_ffff, 0xFF80_FFE4, WHEN_NZ, WHEN_ZERO]);
    run_cases(&s_signed, &s_in, |backend, i, inp, got| {
        let want = s_cases[i].1;
        assert_eq!(
            got, want,
            "{backend}: s_bfe_i32({:#010x}, {:#010x}) = {got:#010x}, want {want:#010x}",
            inp[0], inp[1],
        );
    });
    run_cases(&s_signed_scc, &s_in, |backend, i, inp, got| {
        let want = if s_cases[i].1 != 0 {
            WHEN_NZ
        } else {
            WHEN_ZERO
        };
        assert_eq!(
            got, want,
            "{backend}: s_bfe_i32 SCC({:#010x}, {:#010x}) = {got:#010x}, want {want:#010x}",
            inp[0], inp[1],
        );
    });

    let unsigned_cases: &[([u32; 4], u32)] = &[
        ([0xd2f9_0159, 28, 16, 0], 0x0000_000d),
        ([0x8000_0000, 31, 4, 0], 0x0000_0001),
        ([0x0000_0080, 4, 4, 0], 0x0000_0008),
        ([0xffff_ffff, 4, 0, 0], 0),
        ([0x8000_0000, 4, 31, 0], 0x0800_0000),
    ];
    let u_in: Vec<[u32; 4]> = unsigned_cases.iter().map(|c| c.0).collect();
    run_cases(&v_unsigned, &u_in, |backend, i, inp, got| {
        let want = unsigned_cases[i].1;
        assert_eq!(
            got, want,
            "{backend}: v_bfe_u32({:#010x}, {}, {}) = {got:#010x}, want {want:#010x}",
            inp[0], inp[1], inp[2],
        );
    });

    // s_bfe_u32 width is 7-bit (src1[22:16]): widths >= 32 shift without sign extension.
    let mut su_cases = unsigned_cases.to_vec();
    su_cases.extend([
        ([0x8000_0000, 4, 32, 0], 0x0800_0000),
        ([0x8000_0000, 0, 32, 0], 0x8000_0000),
        ([0x8000_0000, 4, 64, 0], 0x0800_0000),
        ([0xd2f9_0159, 28, 127, 0], 0x0000_000d),
        ([0x0000_000f, 4, 32, 0], 0),
    ]);
    let mut su_in: Vec<[u32; 4]> = su_cases
        .iter()
        .map(|&(inp, _)| [inp[0], pack(inp[1], inp[2]), WHEN_NZ, WHEN_ZERO])
        .collect();
    su_cases.push(([0x8000_0000, 4, 32, 0], 0x0800_0000));
    su_in.push([0x8000_0000, 0xFF80_FFE0 | pack(4, 32), WHEN_NZ, WHEN_ZERO]);
    su_cases.push(([0xffff_ffff, 4, 0, 0], 0));
    su_in.push([0xffff_ffff, 0xFF80_FFE4, WHEN_NZ, WHEN_ZERO]);
    run_cases(&s_unsigned, &su_in, |backend, i, inp, got| {
        let want = su_cases[i].1;
        assert_eq!(
            got, want,
            "{backend}: s_bfe_u32({:#010x}, {:#010x}) = {got:#010x}, want {want:#010x}",
            inp[0], inp[1],
        );
    });
    run_cases(&s_unsigned_scc, &su_in, |backend, i, inp, got| {
        let want = if su_cases[i].1 != 0 {
            WHEN_NZ
        } else {
            WHEN_ZERO
        };
        assert_eq!(
            got, want,
            "{backend}: s_bfe_u32 SCC({:#010x}, {:#010x}) = {got:#010x}, want {want:#010x}",
            inp[0], inp[1],
        );
    });

    // Literal src1 (`0xFF` followed by 32-bit immediate) for both s_bfe_u32 and s_bfe_i32:
    // offset=4 (with ignored bits [15:5]), width=32/64/0 (with ignored bits [31:23]).
    let literals: [(u8, u32, u32, u32, u32); 6] = [
        (0x27, 0x8020_FFE4, 0x8000_0000, 0x0800_0000, WHEN_NZ),
        (0x28, 0x8020_FFE4, 0x8000_0000, 0xf800_0000, WHEN_NZ),
        (0x27, 0x0040_001C, 0xd2f9_0159, 0x0000_000d, WHEN_NZ),
        (0x28, 0x0040_001C, 0xd2f9_0159, 0xffff_fffd, WHEN_NZ),
        (0x27, 0xFF80_FFE4, 0xffff_ffff, 0, WHEN_ZERO),
        (0x28, 0xFF80_FFE4, 0xffff_ffff, 0, WHEN_ZERO),
    ];
    for (op, lit, src0, want, want_scc) in literals {
        let val_cs = build_valu_cs(&[sop2(op, 6, 0, 255), lit, vop1(0x001, 0, sgpr(6))]);
        run_cases(&val_cs, &[[src0, 0, 0, 0]], |backend, _, _, got| {
            assert_eq!(
                got, want,
                "{backend}: literal sop2({op:#x}, {src0:#010x}, {lit:#010x}) = {got:#010x}, want {want:#010x}",
            );
        });
        let scc_cs = build_valu_cs(&[
            sop2(op, 6, 0, 255),
            lit,
            sop2(0x0A, 7, 2, 3),
            vop1(0x001, 0, sgpr(7)),
        ]);
        run_cases(
            &scc_cs,
            &[[src0, 0, WHEN_NZ, WHEN_ZERO]],
            |backend, _, _, got| {
                assert_eq!(
                    got, want_scc,
                    "{backend}: literal sop2({op:#x}) SCC({src0:#010x}, {lit:#010x}) = {got:#010x}",
                );
            },
        );
    }
}

/// SOP1 `op sdst, ssrc0`.
const fn sop1(op: u8, sdst: u8, src0: u8) -> u32 {
    0xBE80_0000 | (sdst as u32) << 16 | (op as u32) << 8 | src0 as u32
}

#[test]
fn scalar_64_bit_operations_match_the_rdna2_definitions() {
    // The pair s[0:1] and s[2:3] as 64-bit operands (and s2 as a count), the
    // result in s[6:7], read back as the low and then the high dword.
    #[allow(clippy::type_complexity)]
    let operations: &[(&str, u32, fn(u64, u64) -> u64)] = &[
        ("s_and_b64", sop2(0x0f, 6, 0, 2), |a, b| a & b),
        ("s_or_b64", sop2(0x11, 6, 0, 2), |a, b| a | b),
        ("s_xor_b64", sop2(0x13, 6, 0, 2), |a, b| a ^ b),
        ("s_andn2_b64", sop2(0x15, 6, 0, 2), |a, b| a & !b),
        ("s_orn2_b64", sop2(0x17, 6, 0, 2), |a, b| a | !b),
        ("s_nand_b64", sop2(0x19, 6, 0, 2), |a, b| !(a & b)),
        ("s_nor_b64", sop2(0x1b, 6, 0, 2), |a, b| !(a | b)),
        ("s_xnor_b64", sop2(0x1d, 6, 0, 2), |a, b| !(a ^ b)),
        // The shift count is the low six bits of the second operand's low dword.
        ("s_lshl_b64", sop2(0x1f, 6, 0, 2), |a, b| a << (b & 63)),
        ("s_lshr_b64", sop2(0x21, 6, 0, 2), |a, b| a >> (b & 63)),
        ("s_ashr_i64", sop2(0x23, 6, 0, 2), |a, b| {
            ((a as i64) >> (b & 63)) as u64
        }),
        ("s_not_b64", sop1(0x08, 6, 0), |a, _| !a),
        ("s_brev_b64", sop1(0x0c, 6, 0), |a, _| a.reverse_bits()),
        // Counts and finds: one dword in s6 (-1 for none), the high one unused.
        ("s_bcnt1_i32_b64", sop1(0x10, 6, 0), |a, _| {
            u64::from(a.count_ones())
        }),
        ("s_ff1_i32_b64", sop1(0x14, 6, 0), |a, _| {
            if a == 0 {
                0xffff_ffff
            } else {
                u64::from(a.trailing_zeros())
            }
        }),
    ];
    let halves = [0u32, 1, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff, 0x1234_5678];
    let mut cases = Vec::new();
    for &a_lo in &halves {
        for &a_hi in &halves {
            for &(b_lo, b_hi) in &[
                (0u32, 0u32),
                (1, 0),
                (33, 7),
                (63, 0xffff_ffff),
                (0xffff_ffc1, 0x8000_0000),
            ] {
                cases.push([a_lo, a_hi, b_lo, b_hi]);
            }
        }
    }
    let mut failures = Vec::new();
    for &(name, word, reference) in operations {
        let low = build_valu_cs(&[word, vop1(0x001, 0, sgpr(6))]);
        let high = build_valu_cs(&[word, vop1(0x001, 0, sgpr(7))]);
        // The counts and finds write one dword.
        let one_dword = name.contains("_i32_b64");
        for (half, shader) in [("low", &low), ("high", &high)] {
            if one_dword && half == "high" {
                continue;
            }
            run_cases(shader, &cases, |backend, _, inp, got| {
                let a = u64::from(inp[1]) << 32 | u64::from(inp[0]);
                let b = u64::from(inp[3]) << 32 | u64::from(inp[2]);
                let want = reference(a, b);
                let want = if half == "low" {
                    want as u32
                } else {
                    (want >> 32) as u32
                };
                if got != want && failures.len() < 40 {
                    failures.push(format!(
                        "{backend}: {name}({a:#x}, {b:#x}) {half} dword = {got:#x}, want {want:#x}"
                    ));
                }
            });
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn f16_omod_applies_before_clamp() {
    // VOP3 v_add_f16 (0x132 = 0x100 + VOP2 0x32): v0 = (v1 + v2) * omod [clamp]
    let mul2 = build_valu_cs(&vop3_mod(0x132, 0, vgpr(1), vgpr(2), 0, 0, 0, 1, false));
    let mul4 = build_valu_cs(&vop3_mod(0x132, 0, vgpr(1), vgpr(2), 0, 0, 0, 2, false));
    let div2 = build_valu_cs(&vop3_mod(0x132, 0, vgpr(1), vgpr(2), 0, 0, 0, 3, false));
    let div2_clamp = build_valu_cs(&vop3_mod(0x132, 0, vgpr(1), vgpr(2), 0, 0, 0, 3, true));

    // f16 constants: 0.25=0x3400, 0.5=0x3800, 0.75=0x3A00, 1.0=0x3C00, 1.5=0x3E00, 2.0=0x4000, -0.5=0xB800
    run_cases(
        &mul2,
        &[[0x3400, 0x3800, 0, 0]], // (0.25 + 0.5) * 2 = 1.5 (0x3E00)
        |backend, _, _, got| {
            assert_eq!(got as u16, 0x3E00, "{backend}: v_add_f16 mul:2");
        },
    );
    run_cases(
        &mul4,
        &[[0x3400, 0x3400, 0, 0]], // (0.25 + 0.25) * 4 = 2.0 (0x4000)
        |backend, _, _, got| {
            assert_eq!(got as u16, 0x4000, "{backend}: v_add_f16 mul:4");
        },
    );
    run_cases(
        &div2,
        &[[0x3E00, 0x3E00, 0, 0]], // (1.5 + 1.5) / 2 = 1.5 (0x3E00)
        |backend, _, _, got| {
            assert_eq!(got as u16, 0x3E00, "{backend}: v_add_f16 div:2");
        },
    );
    // Ordering check: (0.75 + 0.75) = 1.5; div:2 before clamp gives 0.75 (0x3A00),
    // whereas clamp before div:2 would give 0.5 (0x3800).
    let clamp_cases: &[(u16, u16, u16)] = &[
        (0x3A00, 0x3A00, 0x3A00), // (0.75 + 0.75) / 2 = 0.75 -> 0.75
        (0x3E00, 0x3E00, 0x3C00), // (1.5 + 1.5) / 2 = 1.5 -> clamped to 1.0
        (0xB800, 0xB800, 0x0000), // (-0.5 + -0.5) / 2 = -0.5 -> clamped to 0.0
    ];
    let inputs: Vec<[u32; 4]> = clamp_cases
        .iter()
        .map(|&(a, b, _)| [u32::from(a), u32::from(b), 0, 0])
        .collect();
    run_cases(&div2_clamp, &inputs, |backend, i, _, got| {
        let want = clamp_cases[i].2;
        assert_eq!(
            got as u16, want,
            "{backend}: v_add_f16 div:2 clamp case {i}: got {:#06x}, want {want:#06x}",
            got as u16,
        );
    });
}

#[test]
fn cvt_16bit_int_from_f16_saturates_and_honors_modifiers() {
    // VOP3 v_cvt_u16_f16 = 0x1D2 (0x180 + VOP1 0x52)
    // VOP3 v_cvt_i16_f16 = 0x1D3 (0x180 + VOP1 0x53)
    let cvt_u16 = build_valu_cs(&vop3_mod(0x1D2, 0, vgpr(1), 0, 0, 0, 0, 0, false));
    let cvt_u16_abs = build_valu_cs(&vop3_mod(0x1D2, 0, vgpr(1), 0, 0, 1, 0, 0, false));
    let cvt_i16 = build_valu_cs(&vop3_mod(0x1D3, 0, vgpr(1), 0, 0, 0, 0, 0, false));
    let cvt_i16_neg = build_valu_cs(&vop3_mod(0x1D3, 0, vgpr(1), 0, 0, 0, 1, 0, false));

    let u16_cases: &[(u16, u16)] = &[
        (0xBC00, 0),      // -1.0 -> 0
        (0xFC00, 0),      // -inf -> 0
        (0x7E00, 0),      // NaN -> 0
        (0x57BC, 123),    // 123.75 -> 123
        (0x7BFF, 65504),  // 65504.0 (max finite f16) -> 65504
        (0x7C00, 0xFFFF), // +inf -> 65535 (saturated)
    ];
    let u16_in: Vec<[u32; 4]> = u16_cases
        .iter()
        .map(|&(x, _)| [u32::from(x), 0, 0, 0])
        .collect();
    run_cases(&cvt_u16, &u16_in, |backend, i, inp, got| {
        let want = u16_cases[i].1;
        assert_eq!(
            got as u16, want,
            "{backend}: v_cvt_u16_f16({:#06x}) = {:#06x}, want {want:#06x}",
            inp[0], got as u16,
        );
    });
    run_cases(
        &cvt_u16_abs,
        &[[0xD7BC, 0, 0, 0]], // |-123.75| -> 123
        |backend, _, _, got| {
            assert_eq!(got as u16, 123, "{backend}: v_cvt_u16_f16 |src0|");
        },
    );

    let i16_cases: &[(u16, u16)] = &[
        (0xFC00, 0x8000),           // -inf -> -32768
        (0xF8E2, 0x8000),           // -40000.0 -> -32768 (saturated, not wrapped)
        (0xD7BC, (-123i16) as u16), // -123.75 -> -123
        (0x7E00, 0),                // NaN -> 0
        (0x57BC, 123),              // 123.75 -> 123
        (0x78E2, 0x7FFF),           // +40000.0 -> 32767 (saturated, not wrapped)
        (0x7C00, 0x7FFF),           // +inf -> 32767
    ];
    let i16_in: Vec<[u32; 4]> = i16_cases
        .iter()
        .map(|&(x, _)| [u32::from(x), 0, 0, 0])
        .collect();
    run_cases(&cvt_i16, &i16_in, |backend, i, inp, got| {
        let want = i16_cases[i].1;
        assert_eq!(
            got as u16, want,
            "{backend}: v_cvt_i16_f16({:#06x}) = {:#06x}, want {want:#06x}",
            inp[0], got as u16,
        );
    });
    run_cases(
        &cvt_i16_neg,
        &[[0x57BC, 0, 0, 0], [0x78E2, 0, 0, 0]], // -(123.75) -> -123; -(40000.0) -> -32768
        |backend, i, _, got| {
            let want = [(-123i16) as u16, 0x8000][i];
            assert_eq!(got as u16, want, "{backend}: v_cvt_i16_f16 -src0 case {i}");
        },
    );
}

const S_BARRIER: u32 = 0xBF8A_0000;

/// VOP2 `op vdst, src0, vsrc1`.
const fn vop2(op: u8, vdst: u8, src0: u16, vsrc1: u8) -> u32 {
    (op as u32 & 0x3F) << 25 | (vdst as u32) << 17 | (vsrc1 as u32) << 9 | (src0 as u32 & 0x1FF)
}

/// DS `op vdst, addr, data0` at offset 0.
const fn ds(op: u8, vdst: u8, addr: u8, data0: u8) -> [u32; 2] {
    [
        0x36 << 26 | (op as u32) << 18,
        (vdst as u32) << 24 | (data0 as u32) << 8 | addr as u32,
    ]
}

const DS_WRITE_B32: u8 = 0x0D;
const DS_MIN_F32: u8 = 0x12;
const DS_MAX_F32: u8 = 0x13;
const DS_MIN_RTN_F32: u8 = 0x32;
const DS_MAX_RTN_F32: u8 = 0x33;
const DS_READ_B32: u8 = 0x36;

/// What RDNA2 writes for `ds_max_f32` / `ds_min_f32` over a dword holding
/// `old` with `data` (bits), as measured on gfx1036 with f32 denormals kept:
/// an sNaN, data first, then memory, is written quieted; otherwise a NaN
/// loses to a number (two quiet NaNs give the data); numbers compare as
/// floats with -0 below +0.
fn lds_min_max_ref(old: u32, data: u32, max: bool) -> u32 {
    let nan = |x: u32| x & 0x7FFF_FFFF > 0x7F80_0000;
    let snan = |x: u32| nan(x) && x & 0x40_0000 == 0;
    let key = |x: u32| {
        let b = x as i32;
        if b < 0 { b ^ 0x7FFF_FFFF } else { b }
    };
    if snan(data) {
        return data | 0x40_0000;
    }
    if snan(old) {
        return old | 0x40_0000;
    }
    match (nan(data), nan(old)) {
        (true, true) | (false, true) => return data,
        (true, false) => return old,
        (false, false) => {}
    }
    let take = if max {
        key(data) > key(old)
    } else {
        key(data) < key(old)
    };
    if take { data } else { old }
}

#[test]
fn ds_min_max_f32_order_floats_and_return_the_old_value() {
    let values = [
        0.0f32,
        -0.0,
        1.0,
        -1.0,
        2.5,
        -2.5,
        1e-30,
        -1e-30,
        f32::from_bits(1), // denormal
        f32::from_bits(0x8000_0001),
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::MAX,
        f32::MIN,
    ];
    // Quiet and signalling NaNs of both signs, in memory and as data.
    let nans = [
        0x7FC0_0000u32,
        0xFFC0_0000,
        0x7F80_0001,
        0xFFA0_0000,
        0x7FBF_FFFF,
    ];
    let bits: Vec<u32> = values.iter().map(|v| v.to_bits()).chain(nans).collect();
    let mut cases: Vec<[u32; 4]> = Vec::new();
    for &old in &bits {
        for &data in &bits {
            cases.push([old, data, 0, 0]);
        }
    }
    for (rtn, plain, max, what) in [
        (DS_MAX_RTN_F32, DS_MAX_F32, true, "ds_max"),
        (DS_MIN_RTN_F32, DS_MIN_F32, false, "ds_min"),
    ] {
        // v5 = 0; LDS[v5] = v1; the atomic with v2; v0 = the old value
        // (rtn) or the dword afterwards (read back).
        let mut returns_old = vec![vop1(0x001, 5, 0x80)];
        returns_old.extend(ds(DS_WRITE_B32, 0, 5, 1));
        returns_old.extend(ds(rtn, 0, 5, 2));
        let mut returns_new = vec![vop1(0x001, 5, 0x80)];
        returns_new.extend(ds(DS_WRITE_B32, 0, 5, 1));
        returns_new.extend(ds(plain, 0, 5, 2));
        returns_new.extend(ds(DS_READ_B32, 0, 5, 0));
        for (body, old_result) in [(returns_old, true), (returns_new, false)] {
            // One thread with LDS declares WaveSize(32), which WARP's
            // pipeline creation refuses: hardware only (the 64-thread test
            // below runs on WARP too).
            let shader = build_cs(&body, 1, 512);
            run_cases_on(
                &shader,
                &cases,
                &[("hardware", false)],
                |backend, _, inp, got| {
                    let (old, data) = (f32::from_bits(inp[0]), f32::from_bits(inp[1]));
                    let want = if old_result {
                        inp[0]
                    } else {
                        lds_min_max_ref(inp[0], inp[1], max)
                    };
                    assert_eq!(
                        got,
                        want,
                        "{backend}: {what}_f32 on {old:e} [{:#010x}] with {data:e} [{:#010x}] gave {got:#010x}, want {want:#010x} ({})",
                        inp[0],
                        inp[1],
                        if old_result {
                            "old value"
                        } else {
                            "dword after"
                        },
                    );
                },
            );
        }
    }
}

#[test]
fn ds_min_max_f32_are_atomic_across_waves() {
    // 64 threads (two host waves of 32 or one of 64): LDS[0] = v1, then
    // every thread applies (thread - 32) as a float; v0 = LDS[0].
    for (op, max, init, want) in [
        (DS_MAX_F32, true, f32::NEG_INFINITY, 31.0f32),
        (DS_MAX_F32, true, 100.0, 100.0),
        (DS_MIN_F32, false, f32::INFINITY, -32.0),
        (DS_MIN_F32, false, -0.0, -32.0),
    ] {
        let mut body = vec![vop1(0x001, 5, 0x80)];
        body.extend(ds(DS_WRITE_B32, 0, 5, 1));
        body.push(S_BARRIER);
        body.push(vop2(0x26, 6, vgpr(0), 3)); // v_sub_nc_u32 v6, v0, v3
        body.push(vop1(0x005, 6, vgpr(6))); // v_cvt_f32_i32
        body.extend(ds(op, 0, 5, 6));
        body.push(S_BARRIER);
        body.extend(ds(DS_READ_B32, 0, 5, 0));
        let shader = build_cs(&body, 64, 512);
        run_cases(
            &shader,
            &[[init.to_bits(), 0, 32, 0]],
            |backend, _, _, got| {
                assert_eq!(
                    f32::from_bits(got),
                    want,
                    "{backend}: {} from {init} over 64 threads",
                    if max { "max" } else { "min" },
                );
            },
        );
    }
}

/// DS `op vdst, addr, data0, data1` at offset 0.
const fn ds2(op: u8, vdst: u8, addr: u8, data0: u8, data1: u8) -> [u32; 2] {
    [
        0x36 << 26 | (op as u32) << 18,
        (vdst as u32) << 24 | (data1 as u32) << 16 | (data0 as u32) << 8 | addr as u32,
    ]
}

/// The 32-bit LDS atomics against the instruction set document: for each,
/// the new content of the dword and (the `_rtn` form) the old content it
/// returns, from an initial value and two operands. One thread, one dword.
#[test]
fn lds_atomics_match_the_rdna2_definitions() {
    // (name, opcode of the form without a result, reference of the new
    // content from the old one and the two operands). The `_rtn` opcode is
    // 0x20 above.
    #[allow(clippy::type_complexity)]
    let operations: &[(&str, u8, fn(u32, u32, u32) -> u32)] = &[
        ("ds_add_u32", 0x00, |m, a, _| m.wrapping_add(a)),
        ("ds_sub_u32", 0x01, |m, a, _| m.wrapping_sub(a)),
        ("ds_min_i32", 0x05, |m, a, _| {
            (m as i32).min(a as i32) as u32
        }),
        ("ds_max_i32", 0x06, |m, a, _| {
            (m as i32).max(a as i32) as u32
        }),
        ("ds_min_u32", 0x07, |m, a, _| m.min(a)),
        ("ds_max_u32", 0x08, |m, a, _| m.max(a)),
        ("ds_and_b32", 0x09, |m, a, _| m & a),
        ("ds_or_b32", 0x0a, |m, a, _| m | a),
        ("ds_xor_b32", 0x0b, |m, a, _| m ^ a),
        // Stores the second operand when the content equals the first.
        ("ds_cmpst_b32", 0x10, |m, a, b| if m == a { b } else { m }),
    ];
    let values = [
        0u32,
        1,
        2,
        5,
        0x7fff_ffff,
        0x8000_0000,
        0xffff_fffe,
        0xffff_ffff,
    ];
    let mut cases = Vec::new();
    for &m in &values {
        for &a in &values {
            for b in [0u32, 0xf0f0_f0f0] {
                cases.push([m, a, b, 0]);
            }
        }
    }
    // One thread with LDS declares WaveSize(32), which WARP's pipeline
    // creation refuses: hardware only, as the other single-thread LDS tests.
    let hardware = &[("hardware", false)];
    if std::env::var("VICTORY_WARP").is_ok_and(|v| v == "1") {
        eprintln!("the hardware adapter is WARP; skipped");
        return;
    }
    let mut failures = Vec::new();
    for &(name, opcode, reference) in operations {
        // v5 = 0 (the address); LDS[0] = v1; op (v2, v3); then either the
        // result register or a read of the dword.
        let prefix = |op: u32, result: u8| {
            let mut body = vec![vop1(0x001, 5, 0x80)];
            body.extend(ds(DS_WRITE_B32, 0, 5, 1));
            body.push(S_BARRIER);
            body.extend(ds2(op as u8, result, 5, 2, 3));
            body.push(S_BARRIER);
            body
        };
        let mut new_content = prefix(u32::from(opcode), 0);
        new_content.extend(ds(DS_READ_B32, 0, 5, 0));
        let new_content = build_cs(&new_content, 1, 512);
        let old_content = build_cs(&prefix(u32::from(opcode) + 0x20, 0), 1, 512);
        run_cases_on(&new_content, &cases, hardware, |backend, _, inp, got| {
            let want = reference(inp[0], inp[1], inp[2]);
            if got != want && failures.len() < 40 {
                failures.push(format!(
                    "{backend}: {name}({:#x}; {:#x}, {:#x}) leaves {got:#x}, want {want:#x}",
                    inp[0], inp[1], inp[2]
                ));
            }
        });
        run_cases_on(&old_content, &cases, hardware, |backend, _, inp, got| {
            if got != inp[0] && failures.len() < 40 {
                failures.push(format!(
                    "{backend}: {name}_rtn({:#x}; {:#x}, {:#x}) returns {got:#x}, want the old {:#x}",
                    inp[0], inp[1], inp[2], inp[0]
                ));
            }
        });
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn v_cmp_class_f16_matches_rdna2() {
    // v_cmp_class_f16_e64 s6, v1, v2 (VOP3 opcode 0x08f); v_cndmask_b32_e64 v0, 0, 1, s6
    let cmp_lo = build_valu_cs(&[
        vop3(0x08f, 6, vgpr(1), vgpr(2), 0)[0],
        vop3(0x08f, 6, vgpr(1), vgpr(2), 0)[1],
        vop3(0x101, 0, 0x80, 0x81, sgpr(6))[0],
        vop3(0x101, 0, 0x80, 0x81, sgpr(6))[1],
    ]);
    // Same with op_sel:[1,0] (high half of v1) + neg on src0 (bit 29 of w1).
    let [mut w0, mut w1] = vop3(0x08f, 6, vgpr(1), vgpr(2), 0);
    w0 |= 1 << 11; // opsel[0] = 1 (high half)
    w1 |= 1 << 29; // neg[0] = 1
    let cmp_hi_neg = build_valu_cs(&[
        w0,
        w1,
        vop3(0x101, 0, 0x80, 0x81, sgpr(6))[0],
        vop3(0x101, 0, 0x80, 0x81, sgpr(6))[1],
    ]);

    // All 10 IEEE-754 binary16 classes: bit k corresponds to class k.
    let classes: &[(u32, u32)] = &[
        (0x7C01, 0), // sNaN (+sNaN, quiet bit 0x0200 clear)
        (0xFDFF, 0), // -sNaN (sign ignored for NaNs)
        (0x7E00, 1), // +qNaN
        (0xFE01, 1), // -qNaN
        (0xFC00, 2), // -inf
        (0xBC00, 3), // -normal (-1.0)
        (0x8001, 4), // -denormal
        (0x8000, 5), // -0.0
        (0x0000, 6), // +0.0
        (0x0001, 7), // +denormal
        (0x3C00, 8), // +normal (+1.0)
        (0x7C00, 9), // +inf
    ];
    let mut cases = Vec::new();
    for &(bits, cls) in classes {
        // Exact class bit -> true; complement of class bit across all 10 bits -> false.
        cases.push(([bits, 1u32 << cls, 0, 0], 1u32));
        cases.push(([bits, 0x3FF & !(1u32 << cls), 0, 0], 0u32));
    }
    let inputs: Vec<[u32; 4]> = cases.iter().map(|c| c.0).collect();
    run_cases(&cmp_lo, &inputs, |backend, i, inp, got| {
        let want = cases[i].1;
        assert_eq!(
            got, want,
            "{backend}: v_cmp_class_f16({:#06x}, {:#05x}) = {got}, want {want}",
            inp[0], inp[1],
        );
    });

    // High half with neg: high half 0x3C00 (+1.0) negated -> -normal (class 3);
    // high half 0x7C01 (+sNaN) negated -> still sNaN (class 0, not quieted).
    let hi_cases: &[([u32; 4], u32)] = &[
        ([0x3C00_0000, 1 << 3, 0, 0], 1),
        ([0x3C00_0000, 1 << 8, 0, 0], 0),
        ([0x7C01_FFFF, 1 << 0, 0, 0], 1),
        ([0x7C01_FFFF, 1 << 1, 0, 0], 0),
    ];
    let hi_in: Vec<[u32; 4]> = hi_cases.iter().map(|c| c.0).collect();
    run_cases(&cmp_hi_neg, &hi_in, |backend, i, inp, got| {
        let want = hi_cases[i].1;
        assert_eq!(
            got, want,
            "{backend}: v_cmp_class_f16(-hi({:#010x}), {:#05x}) = {got}, want {want}",
            inp[0], inp[1],
        );
    });
}

#[test]
fn v_cmp_class_f32_and_f16_constant_masks_match_rdna2() {
    let masks: &[u32] = &[
        0x000, // none
        0x3FF, // all
        0x204, // ±inf (symmetric 1-interval equality)
        0x003, // NaN (symmetric 1-interval upper)
        0x207, // !finite (symmetric 1-interval upper)
        0x1F8, // finite (symmetric 1-interval lower)
        0x060, // ±0 (symmetric 1-interval equality)
        0x0F0, // ±0 | ±denorm (symmetric 1-interval lower)
        0x108, // ±normal (symmetric 1-interval middle)
        0x30C, // ±normal | ±inf (symmetric 1-interval middle)
        0x1FB, // !±inf (symmetric complement 1-interval)
        0x264, // ±0 | ±inf (symmetric 2-interval)
        0x168, // ±0 | ±normal (symmetric 2-interval)
        0x29B, // complement of ±0 | ±normal (symmetric 2-interval complement)
        0x200, // +inf (asymmetric 1-interval)
        0x004, // -inf (asymmetric 1-interval)
        0x040, // +0 (asymmetric 1-interval)
        0x020, // -0 (asymmetric 1-interval)
        0x03C, // negative finite/inf (asymmetric 1-interval)
        0x3C0, // positive finite/inf (asymmetric 1-interval)
        0x3FF ^ 0x200, // !+inf (asymmetric 1-interval complement)
        0x200 | 0x040, // +0 | +inf (asymmetric 2-interval)
        0x001, // sNaN only (fallback path)
        0x002, // qNaN only (fallback path)
    ];

    let f32_classes: &[(u32, u32)] = &[
        (0x7F80_0001, 0), // +sNaN
        (0xFFBF_FFFF, 0), // -sNaN
        (0x7FC0_0000, 1), // +qNaN
        (0xFFFF_FFFF, 1), // -qNaN
        (0xFF80_0000, 2), // -inf
        (0xBF80_0000, 3), // -1.0
        (0x8000_0001, 4), // -denorm
        (0x8000_0000, 5), // -0.0
        (0x0000_0000, 6), // +0.0
        (0x0000_0001, 7), // +denorm
        (0x3F80_0000, 8), // +1.0
        (0x7F80_0000, 9), // +inf
    ];
    let f32_inputs: Vec<[u32; 4]> = f32_classes.iter().map(|&(b, _)| [b, 0, 0, 0]).collect();

    let f16_classes: &[(u32, u32)] = &[
        (0x7C01, 0),
        (0xFDFF, 0),
        (0x7E00, 1),
        (0xFE01, 1),
        (0xFC00, 2),
        (0xBC00, 3),
        (0x8001, 4),
        (0x8000, 5),
        (0x0000, 6),
        (0x0001, 7),
        (0x3C00, 8),
        (0x7C00, 9),
    ];
    let f16_inputs: Vec<[u32; 4]> = f16_classes.iter().map(|&(b, _)| [b, 0, 0, 0]).collect();

    for &mask in masks {
        let [w0, w1] = vop3(0x088, 6, vgpr(1), 0xFF, 0);
        let [c0, c1] = vop3(0x101, 0, 0x80, 0x81, sgpr(6));
        let shader32 = build_valu_cs(&[w0, w1, mask, c0, c1]);
        run_cases(&shader32, &f32_inputs, |backend, i, inp, got| {
            let want = u32::from((mask >> f32_classes[i].1) & 1 != 0);
            assert_eq!(
                got, want,
                "{backend}: v_cmp_class_f32({:#010x}, {mask:#05x}) = {got}, want {want}",
                inp[0],
            );
        });

        let [h0, h1] = vop3(0x08f, 6, vgpr(1), 0xFF, 0);
        let shader16 = build_valu_cs(&[h0, h1, mask, c0, c1]);
        run_cases(&shader16, &f16_inputs, |backend, i, inp, got| {
            let want = u32::from((mask >> f16_classes[i].1) & 1 != 0);
            assert_eq!(
                got, want,
                "{backend}: v_cmp_class_f16({:#06x}, {mask:#05x}) = {got}, want {want}",
                inp[0],
            );
        });
    }
}

#[test]
fn v_cmp_class_f64_matches_rdna2() {
    // v_cmp_class_f64_e64 s6, v[1:2], v3; turn its result into a stored 0 or 1.
    let cmp = vop3(0x0a8, 6, vgpr(1), vgpr(3), 0x80);
    let select = vop3(0x101, 0, 0x80, 0x81, sgpr(6));
    let shader = build_valu_cs(&[cmp, select].concat());
    // AMD RDNA 2 ISA §12.9. Include NaNs and subnormals with payloads only in the low dword.
    let classes = [
        (0x7ff0_0000_0000_0001u64, 0), // signaling NaN
        (0xfff0_0000_0000_0001, 0),    // negative signaling NaN
        (0x7ff8_0000_0000_0000, 1),    // quiet NaN
        (0xfff8_0000_0000_0001, 1),    // negative quiet NaN
        (0xfff0_0000_0000_0000, 2),    // negative infinity
        (0xbff0_0000_0000_0000, 3),    // negative normal
        (0x8000_0000_0000_0001, 4),    // negative subnormal
        (0x8000_0000_0000_0000, 5),    // negative zero
        (0x0000_0000_0000_0000, 6),    // positive zero
        (0x0000_0000_0000_0001, 7),    // positive subnormal
        (0x3ff0_0000_0000_0000, 8),    // positive normal
        (0x7ff0_0000_0000_0000, 9),    // positive infinity
    ];
    let cases: Vec<_> = classes
        .into_iter()
        .flat_map(|(bits, class)| {
            let (lo, hi) = (bits as u32, (bits >> 32) as u32);
            let bit = 1 << class;
            [[lo, hi, bit, 0], [lo, hi, !bit, 0]]
        })
        .collect();
    run_cases(&shader, &cases, |backend, i, [lo, hi, mask, _], got| {
        assert_eq!(
            got,
            u32::from(i % 2 == 0),
            "{backend}: {hi:08x}{lo:08x}, mask {mask:#x}"
        );
    });

    // abs and neg both apply to the source's sign bit, even for zero and NaNs.
    let modified = vop3_mod(0x0a8, 6, vgpr(1), vgpr(3), 0x80, 1, 1, 0, false);
    let shader = build_valu_cs(&[modified, select].concat());
    let cases = [
        [0, 0xbff0_0000, 1 << 3, 0], // -abs(-1.0) remains negative
        [0, 0, 1 << 5, 0],           // -abs(+0.0) is negative zero
        [1, 0x7ff0_0000, 1, 0],      // -abs(sNaN) is still signaling
        [1, 0x7ff0_0000, 1 << 1, 0],
    ];
    run_cases(&shader, &cases, |backend, i, input, got| {
        assert_eq!(got, u32::from(i < 3), "{backend}: abs/neg {input:x?}");
    });
}

#[test]
fn v_cmp_class_f64_accepts_inline_sources_and_literals() {
    let select = vop3(0x101, 0, 0x80, 0x81, sgpr(6));
    for (source, literal, class) in [
        (129, None, 7),              // inline 1 is a positive subnormal
        (193, None, 1),              // inline -1 sign-extends to a quiet NaN
        (240, None, 8),              // inline 0.5 is a positive normal
        (255, Some(0xfff0_0000), 2), // the literal supplies the high dword of -inf
    ] {
        let mut body = vop3(0x0a8, 6, source, vgpr(3), 0x80).to_vec();
        body.extend(literal);
        body.extend(select);
        let shader = build_valu_cs(&body);
        let cases = [[0, 0, 1 << class, 0], [0, 0, !(1 << class), 0]];
        run_cases(&shader, &cases, |backend, i, [_, _, mask, _], got| {
            assert_eq!(
                got,
                u32::from(i == 0),
                "{backend}: source {source}, mask {mask:#x}"
            );
        });
    }
}

#[test]
fn v_cmpx_class_f64_updates_exec() {
    let shader = build_valu_cs(&[
        s_mov_b32(6, 126),    // save exec_lo
        vop1(0x001, 0, 0x80), // v0 = 0
        0x7d70_0701,          // v_cmpx_class_f64_e32 v[1:2], v3
        vop1(0x001, 0, 0x81), // v0 = 1 under the new EXEC
        s_mov_b32(126, 6),    // restore exec_lo for the store
    ]);
    let cases = [[1, 0, 1 << 7, 0], [1, 0, 1 << 6, 0]];
    run_cases(&shader, &cases, |backend, i, input, got| {
        assert_eq!(got, u32::from(i == 0), "{backend}: CMPX {input:x?}");
    });
}

#[test]
fn v_cvt_f32_f64_matches_ieee754() {
    // v_cvt_f32_f64 v0, v[1:2] (VOP1 opcode 0x00f -> VOP3 opcode 0x18f).
    let plain = build_valu_cs(&[vop1(0x00f, 0, vgpr(1))]);
    // Same with abs + neg on src0 (VOP3: abs[0] = bit 8 of w0, neg[0] = bit 29 of w1).
    let [mut w0, mut w1] = vop3(0x18f, 0, vgpr(1), 0, 0);
    w0 |= 1 << 8;
    w1 |= 1 << 29;
    let neg_abs = build_valu_cs(&[w0, w1]);

    let values: &[f64] = &[
        0.0,
        -0.0,
        1.0,
        -1.0,
        3.5,
        -123456.75,
        // Tie-to-even: even mantissa stays, odd mantissa rounds up.
        f64::from_bits(0x3FF0_0000_1000_0000), // 1.0 + 0.5 ulp(f32) -> 1.0
        f64::from_bits(0x3FF0_0000_3000_0000), // (1.0 + 1 ulp) + 0.5 ulp -> 1.0 + 2 ulp
        f64::from_bits(0x3FF0_0000_1000_0001), // > 0.5 ulp -> rounds up
        // Largest finite f32 and overflow to +Inf / -Inf.
        f64::from(f32::MAX),
        f64::from(f32::MAX) * 1.000_001,
        -f64::from(f32::MAX) * 1.000_001,
        1e300,
        // Subnormal range (exp64 in [874, 896]), including carry into smallest normal.
        f64::from(f32::MIN_POSITIVE),
        f64::from(f32::MIN_POSITIVE) * 0.5,
        f64::from(f32::MIN_POSITIVE) * 0.75,
        f64::from(f32::from_bits(0x007F_FFFF)),
        f64::from_bits(0x380F_FFFF_F000_0000), // max subnormal + 0.5 ulp -> min normal
        // exp64 == 873: exact 2^-150 ties to 0; strictly greater rounds to min subnormal (1).
        f64::from_bits(0x3690_0000_0000_0000),
        f64::from_bits(0x3690_0000_0000_0001),
        f64::from_bits(0xB690_0000_0000_0001),
        // Deep underflow -> +/-0.0.
        1e-200,
        -1e-200,
        // Infinities and NaNs.
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::from_bits(0x7FF8_0000_0000_0000), // +qNaN
        f64::from_bits(0x7FF0_0000_0000_0001), // +sNaN -> quieted
    ];
    let inputs: Vec<[u32; 4]> = values
        .iter()
        .map(|&x| {
            let b = x.to_bits();
            [b as u32, (b >> 32) as u32, 0, 0]
        })
        .collect();
    run_cases(&plain, &inputs, |backend, i, _, got| {
        let x = values[i];
        let want = (x as f32).to_bits();
        if x.is_nan() {
            assert!(
                f32::from_bits(got).is_nan() && (got & 0x0040_0000) != 0,
                "{backend}: v_cvt_f32_f64({:#018x}) = {got:#010x}, expected qNaN",
                x.to_bits(),
            );
        } else {
            assert_eq!(
                got,
                want,
                "{backend}: v_cvt_f32_f64({x} / {:#018x}) = {got:#010x}, want {want:#010x}",
                x.to_bits(),
            );
        }
    });

    // -|x| via VOP3 abs + neg modifiers.
    let mod_values: &[f64] = &[2.5, -2.5, 0.0, f64::INFINITY];
    let mod_in: Vec<[u32; 4]> = mod_values
        .iter()
        .map(|&x| {
            let b = x.to_bits();
            [b as u32, (b >> 32) as u32, 0, 0]
        })
        .collect();
    run_cases(&neg_abs, &mod_in, |backend, i, _, got| {
        let x = mod_values[i];
        let want = (-(x.abs()) as f32).to_bits();
        assert_eq!(
            got, want,
            "{backend}: v_cvt_f32_f64(-|{x}|) = {got:#010x}, want {want:#010x}",
        );
    });
}

/// `v_mad_legacy_f32` and `v_mac_legacy_f32` as RDNA 2 runs them (fork PR #1026): fused,
/// as `v_fma_legacy_f32` and `v_fmac_legacy_f32`, with subnormal sources flushed and the
/// legacy rule that a zero factor makes the product +0.
#[test]
fn legacy_multiply_adds_fuse_their_product_and_flush_their_sources() {
    let mad = build_valu_cs(&vop3(0x140, 0, vgpr(1), vgpr(2), vgpr(3)));
    // v_mac_legacy_f32 v3, v1, v2; v_mov_b32 v0, v3
    let mac = build_valu_cs(&[vop2(0x06, 3, vgpr(1), 2), vop1(0x001, 0, vgpr(3))]);
    let cases = [
        // (1 + 2^-23) * (1 - 2^-23) - 1 is -2^-46 exactly: kept by one rounding,
        // lost when the product is rounded before the add.
        [0x3f80_0001, 0x3f7f_fffe, 0xbf80_0000, 0],
        // A subnormal source flushes to zero: subnormal * 1.0 + 0.0 == 0.0.
        [0x0000_0001, 0x3f80_0000, 0x0000_0000, 0],
        // A flushed subnormal factor is a zero factor, even against +inf.
        [0x0000_0001, 0x7f80_0000, 0x3f80_0000, 0],
        // A zero factor gives a +0 product even with an infinite factor.
        [0, 0x7f80_0000, 0x3f80_0000, 0],
        // A zero factor's product is +0 whatever the other factor's sign: +0 + -0 is +0.
        [0, 0xbf80_0000, 0x8000_0000, 0],
    ];
    let want = [
        0xa880_0000u32,
        0x0000_0000,
        0x3f80_0000,
        0x3f80_0000,
        0x0000_0000,
    ];
    for (name, shader) in [("v_mad_legacy_f32", &mad), ("v_mac_legacy_f32", &mac)] {
        run_cases(shader, &cases, |backend, i, _, got| {
            if backend == "warp" && i == 0 {
                // WARP rounds the product before the add; the hardware's single
                // rounding is the reference for the fused form.
                eprintln!("{backend}: fused rounding differs on WARP; skipped");
                return;
            }
            assert_eq!(got, want[i], "{backend}: {name} case {i}");
        });
    }
}

#[test]
fn v_cmp_f_and_t_64bit_match_rdna2() {
    use crate::dxbc::{Container, FourCC};

    // v_cmp_{f,t}_{i64,u64}_e64 s6, v[1:2], v[3:4]; v_cndmask_b32_e64 v0, 0, 1, s6
    for (op, name, want) in [
        (0x0a0u16, "v_cmp_f_i64", 0u32),
        (0x0a7, "v_cmp_t_i64", 1),
        (0x0e0, "v_cmp_f_u64", 0),
        (0x0e7, "v_cmp_t_u64", 1),
    ] {
        let cmp = vop3(op, 6, vgpr(1), vgpr(3), 0);
        let sel = vop3(0x101, 0, 0x80, 0x81, sgpr(6));
        let shader = build_valu_cs(&[cmp[0], cmp[1], sel[0], sel[1]]);
        // Constant 64-bit compares must not require the Int64 feature bit (0x8000).
        let host = Container::parse(&shader.dxil).expect("Container::parse");
        let sfi0 = host.part(FourCC::SFI0).expect("SFI0").data;
        let features = u64::from_le_bytes(sfi0.try_into().unwrap());
        assert_eq!(
            features & 0x8000,
            0,
            "{name} should not set Int64 SFI0 flag: {features:#x}"
        );
        run_cases(
            &shader,
            &[[0, 0, 0, 0], [0xFFFF_FFFF, 0x7FFF_FFFF, 1, 0x8000_0000]],
            |backend, _, inp, got| {
                assert_eq!(
                    got, want,
                    "{backend}: {name}({inp:08x?}) = {got}, want {want}"
                );
            },
        );
    }
}

#[test]
fn whole_wave_f64_sum_and_cvt_f32_f64() {
    let s_or_saveexec_b32 =
        |sdst: u8, src0: u8| 0xBE80_0000 | (sdst as u32) << 16 | 0x3D << 8 | src0 as u32;
    let v_mov_dpp8 =
        |vdst: u8, vsrc: u8, sel: u32| [vop1(0x001, vdst, 0xE9), vsrc as u32 | (sel << 8)];
    let v_mov_row_mirror = |vdst: u8, vsrc: u8| {
        [
            vop1(0x001, vdst, 0xFA),
            vsrc as u32 | (0x140 << 8) | (1 << 19) | (0xF << 24) | (0xF << 28),
        ]
    };

    let mut words = Vec::new();
    words.push(s_mov_b32(5, 0x80));
    words.extend_from_slice(&s_load_dwordx4(8, 4));
    // Per-lane f64 input in v[6:7] = (s0, s1).
    words.push(vop1(0x001, 6, sgpr(0)));
    words.push(vop1(0x001, 7, sgpr(1)));
    // Whole-wave f64 sum over Wave32 with s_mov_b32 copy before EXEC restore.
    words.push(s_or_saveexec_b32(12, 0xC1));
    words.extend_from_slice(&vop3(0x101, 2, 0x80, vgpr(6), sgpr(12)));
    words.extend_from_slice(&vop3(0x101, 3, 0x80, vgpr(7), sgpr(12)));
    for sel in [14570689u32, 9658386, 2340] {
        words.extend_from_slice(&v_mov_dpp8(4, 2, sel));
        words.extend_from_slice(&v_mov_dpp8(5, 3, sel));
        words.extend_from_slice(&vop3(0x164, 2, vgpr(4), vgpr(2), 0)); // v_add_f64
    }
    words.extend_from_slice(&v_mov_row_mirror(4, 2));
    words.extend_from_slice(&v_mov_row_mirror(5, 3));
    words.extend_from_slice(&vop3(0x164, 2, vgpr(4), vgpr(2), 0));
    words.extend_from_slice(&vop3(0x378, 4, vgpr(2), 0x80, 0x80)); // v_permlanex16_b32
    words.extend_from_slice(&vop3(0x378, 5, vgpr(3), 0x80, 0x80));
    words.extend_from_slice(&vop3(0x164, 2, vgpr(4), vgpr(2), 0));
    words.extend_from_slice(&vop3(0x360, 14, vgpr(2), 0x80, 0)); // v_readlane_b32 s14, v2, 0
    words.extend_from_slice(&vop3(0x360, 15, vgpr(3), 0x80, 0)); // v_readlane_b32 s15, v3, 0
    words.push(s_mov_b32(16, 14));
    words.push(s_mov_b32(17, 15));
    words.push(s_mov_b32(126, 12)); // restore exec_lo
    words.push(vop1(0x00f, 0, sgpr(16))); // v_cvt_f32_f64 v0, s[16:17]
    words.extend_from_slice(&buffer_store_dword(0, 8, 0));
    words.push(S_ENDPGM);

    let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 12,
        layout: vec![
            RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 4,
            user_data: 4,
            slot: 1,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 5 << 1,
            threads: [4, 1, 1],
        }),
        code,
    };

    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res =
        resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource::track");
    let io = io::raise(&p, &native).expect("io::raise");
    let lowered = lower::lower(&lower::Parts {
        native: &native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    })
    .expect("lower");

    let shader = HostShader {
        stage: HwStage::Cs,
        dxil: lowered.dxil,
        user_data: lowered.user_data,
        samplers: lowered.samplers,
        static_samplers: Vec::new(),
        root_cbvs: lowered.root_cbvs,
        root_srvs: lowered.root_srvs,
        root_uavs: lowered.root_uavs,
        root_indexed_views: Vec::new(),
        half_views: lowered.half_views,
    };
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = shader.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }

    let cases: &[(f64, f32)] = &[(1.25, 5.0), (-0.75, -3.0)];
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    for (label, warp) in [("hardware", false), ("warp", true)] {
        let Ok(host) = Host::new(warp) else {
            continue;
        };
        let (root, pso) = match host.compute_pipeline(&shader) {
            Ok(p) => p,
            // WARP does not support fixed WaveSize(32) on SM 6.6, nor does a
            // 64-lane-only host.
            Err(e) if warp || !host.runs_wave32() => {
                eprintln!("{label}: compute_pipeline skipped ({e})");
                continue;
            }
            Err(e) => panic!("{label}: compute_pipeline failed: {e}"),
        };
        for &(x, want) in cases {
            let b = x.to_bits();
            let inputs = [b as u32, (b >> 32) as u32, 0, 0];
            let mut ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
            for u in &shader.user_data {
                ud[u.index as usize] = match (u.root, u.slot) {
                    (RootType::Constants, 0) => inputs[u.dword as usize],
                    (RootType::Table, 1) => 0,
                    other => panic!("unexpected user data {other:?}"),
                };
            }
            let out = host
                .dispatch(
                    &root,
                    &pso,
                    &Dispatch {
                        roots: vec![(0, Root::Constants(ud))],
                        views: &[View::RawUav(1)],
                        samplers: &[],
                        groups: [1, 1, 1],
                    },
                )
                .unwrap_or_else(|e| panic!("{label}: dispatch failed: {e}"));
            assert_eq!(
                out[0][0],
                want.to_bits(),
                "{label}: wave f64 sum({x}) = {:#010x}, want {:#010x}",
                out[0][0],
                want.to_bits(),
            );
        }
    }
}

/// Whether the hardware adapter is an AMD RDNA card's: what the translator
/// writes for one ([`super::rdna`]) holds there.
fn rdna_card() -> bool {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::*;
    let Ok(host) = Host::new(false) else {
        return false;
    };
    let mut waves = D3D12_FEATURE_DATA_D3D12_OPTIONS1::default();
    // SAFETY: plain queries.
    unsafe {
        let amd = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter1>(host.device.GetAdapterLuid()))
            .and_then(|a| a.GetDesc1())
            .is_ok_and(|d| d.VendorId == 0x1002);
        amd && host
            .device
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS1,
                (&raw mut waves).cast(),
                size_of_val(&waves) as u32,
            )
            .is_ok()
            && waves.WaveLaneCountMin == 32
            && waves.WaveLaneCountMax == 64
    }
}

/// The forms written for the console's own kind of hardware give, on such a
/// card, what the ones spelled out for every host give; a legacy product's
/// zero may have the other sign.
#[test]
fn rdna_forms_give_what_the_spelled_out_ones_give() {
    if !rdna_card() {
        eprintln!("no RDNA card; skipped");
        return;
    }
    const ONE: u16 = 242;
    const MINUS_ONE: u16 = 243;
    let (a, b, c) = (vgpr(1), vgpr(2), vgpr(3));
    let saturated = vop3_mod(0x110, 5, vgpr(1), vgpr(1), 0, 0, 0, 0, true);
    let two = |x: [u32; 2], y: [u32; 2]| [x, y].concat();
    let bodies: [(&str, Vec<u32>, bool); 13] = [
        ("max", vop3(0x110, 0, a, b, 0).to_vec(), true),
        ("min", vop3(0x10F, 0, a, b, 0).to_vec(), true),
        ("max3", vop3(0x154, 0, a, b, c).to_vec(), true),
        ("min3", vop3(0x151, 0, a, b, c).to_vec(), true),
        ("med3 0 1", vop3(0x157, 0, a, 128, ONE).to_vec(), true),
        ("med3 1 0", vop3(0x157, 0, ONE, a, 128).to_vec(), true),
        (
            "med3 1 -1",
            vop3(0x157, 0, ONE, MINUS_ONE, a).to_vec(),
            true,
        ),
        ("fract", vec![vop1(0x020, 0, a)], true),
        ("mul_legacy", vop3(0x107, 0, a, b, 0).to_vec(), false),
        (
            "mul_legacy by itself",
            vop3(0x107, 0, a, a, 0).to_vec(),
            false,
        ),
        (
            "mul_legacy by a constant",
            vop3(0x107, 0, a, MINUS_ONE, 0).to_vec(),
            false,
        ),
        (
            "mul_legacy of a saturated",
            two(saturated, vop3(0x107, 0, vgpr(5), b, 0)),
            false,
        ),
        (
            "max of a mul_legacy",
            two(vop3(0x107, 5, a, b, 0), vop3(0x110, 0, vgpr(5), c, 0)),
            false,
        ),
    ];
    let numbers = [
        0.0f32,
        -0.0,
        1.0,
        -1.0,
        0.3,
        -2.5e-7,
        3e38,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
    ];
    let mut cases = Vec::new();
    for (i, x) in numbers.iter().enumerate() {
        for (j, y) in numbers.iter().enumerate() {
            let z = numbers[(3 * i + j) % numbers.len()];
            cases.push([x.to_bits(), y.to_bits(), z.to_bits(), 0]);
        }
    }
    for (name, body, exact) in bodies {
        let mut got: Vec<Vec<u32>> = Vec::new();
        let mut written = Vec::new();
        for bits in [0, super::rdna::ALL] {
            lower::TEST_RDNA.set(Some(bits));
            let shader = build_valu_cs(&body);
            lower::TEST_RDNA.set(None);
            written.push(shader.dxil.clone());
            let mut all = Vec::new();
            run_cases_on(&shader, &cases, &[("hardware", false)], |_, _, _, r| {
                all.push(r)
            });
            got.push(all);
        }
        assert_ne!(written[0], written[1], "{name}: written alike");
        for (case, (&was, &is)) in cases.iter().zip(got[0].iter().zip(&got[1])) {
            let (x, y) = (f32::from_bits(was), f32::from_bits(is));
            let same = was == is || x.is_nan() && y.is_nan() || !exact && x == 0.0 && y == 0.0;
            assert!(
                same,
                "{name} of {:?}: {x} ({was:#x}), now {y} ({is:#x})",
                case.map(f32::from_bits)
            );
        }
    }
}

#[test]
fn v_mul_legacy_f32_treats_denormals_as_zero() {
    // v_mul_legacy_f32 v0, v1, v2 (VOP2 opcode 0x007 in its VOP3 encoding)
    let shader = build_valu_cs(&vop3(0x107, 0, vgpr(1), vgpr(2), vgpr(0)));
    let f = f32::to_bits;
    let (denorm, neg_denorm, min_normal) = (0x0000_0001u32, 0x8040_0000u32, 0x0080_0000u32);

    let cases: &[(u32, u32, u32)] = &[
        // Zero or denormal times anything, non-finite included, is +0.
        (f(0.0), f(f32::INFINITY), f(0.0)),
        (f(-0.0), f(f32::NAN), f(0.0)),
        (f(f32::NAN), f(0.0), f(0.0)),
        (denorm, f(f32::INFINITY), f(0.0)),
        (f(f32::NAN), neg_denorm, f(0.0)),
        (denorm, f(2.0f32.powi(100)), f(0.0)),
        // The smallest normal is not zero.
        (min_normal, f(2.0), f(f32::MIN_POSITIVE * 2.0)),
        // Ordinary products.
        (f(1.5), f(-4.0), f(-6.0)),
        (f(3.0), f(0.5), f(1.5)),
    ];

    let inputs: Vec<[u32; 4]> = cases.iter().map(|&(a, b, _)| [a, b, 0, 0]).collect();
    run_cases(&shader, &inputs, |backend, i, inp, got| {
        let want = cases[i].2;
        assert_eq!(
            got, want,
            "{backend}: v_mul_legacy_f32({:#010x}, {:#010x}) = {got:#010x}, want {want:#010x}",
            inp[0], inp[1],
        );
    });
}

#[test]
fn stage9_rdna_trig_legacy_fmad_legacy_mul_and_lds_sink_match_hardware() {
    let f = f32::to_bits;
    lower::TEST_RDNA.set(Some(super::rdna::ALL));
    let sin_shader = build_valu_cs(&[vop1(0x035, 0, vgpr(1))]);
    let cos_shader = build_valu_cs(&[vop1(0x036, 0, vgpr(1))]);
    let mad_shader = build_valu_cs(&vop3(0x140, 0, vgpr(1), vgpr(2), vgpr(3)));
    let mac_shader = build_valu_cs(&[vop2(0x06, 3, vgpr(1), 2), vop1(0x001, 0, vgpr(3))]);
    let mul_shader = build_valu_cs(&vop3(0x107, 0, vgpr(1), vgpr(2), vgpr(0)));
    // Branchless VICTORY_LDS_BOUNDS sink: 512 bytes = 128 title dwords, sink at dword 128.
    // v5 = 508 (last valid dword); LDS[508] = v3; LDS[v1] = v2; v0 = LDS[v4].
    let mut lds_body = vec![vop1(0x001, 5, 255), 508];
    lds_body.extend(ds(DS_WRITE_B32, 0, 5, 3));
    lds_body.extend(ds(DS_WRITE_B32, 0, 1, 2));
    lds_body.extend(ds(DS_READ_B32, 0, 4, 0));
    let lds_sink_shader = build_cs(&lds_body, 1, 512);
    lower::TEST_RDNA.set(None);

    // 1. RDNA trig_turns (v_sin_f32 / v_cos_f32)
    let half_sqrt2 = std::f32::consts::FRAC_1_SQRT_2;
    let sin_cases: &[(u32, Option<f32>, Option<u32>)] = &[
        (0x0000_0000, Some(0.0), Some(0x0000_0000)),
        (0x8000_0000, Some(-0.0), Some(0x8000_0000)),
        (f(0.25), Some(1.0), None),
        (f(0.5), Some(0.0), Some(0x0000_0000)),
        (f(255.0), Some(0.0), Some(0x0000_0000)),
        (f(255.5), Some(0.0), Some(0x0000_0000)),
        (f(255.25), Some(1.0), None),
        (f(10_000.125), Some(half_sqrt2), None),
        (f(f32::INFINITY), None, None),
        (f(f32::NEG_INFINITY), None, None),
        (f(f32::NAN), None, None),
    ];
    let sin_in: Vec<[u32; 4]> = sin_cases.iter().map(|&(x, _, _)| [x, 0, 0, 0]).collect();
    run_cases_on(&sin_shader, &sin_in, &[("hardware", false)], |b, i, inp, got| {
        let (_, approx, exact) = sin_cases[i];
        if let Some(w) = exact {
            assert_eq!(got, w, "{b}: rdna v_sin_f32({:#010x}) = {got:#010x}, want {w:#010x}", inp[0]);
        } else if let Some(w) = approx {
            let gf = f32::from_bits(got);
            assert!((gf - w).abs() < 1e-5, "{b}: rdna v_sin_f32({}) = {gf}, want {w}", f32::from_bits(inp[0]));
        } else {
            assert!(f32::from_bits(got).is_nan(), "{b}: rdna v_sin_f32({}) = {got:#010x}, want NaN", f32::from_bits(inp[0]));
        }
    });
    let cos_cases: &[(u32, Option<f32>, Option<u32>)] = &[
        (f(0.0), Some(1.0), None),
        (f(0.25), Some(0.0), Some(0x0000_0000)),
        (f(255.0), Some(1.0), None),
        (f(255.25), Some(0.0), Some(0x0000_0000)),
        (f(255.5), Some(-1.0), None),
        (f(-255.5), Some(-1.0), None),
        (f(10_000.125), Some(half_sqrt2), None),
        (f(f32::INFINITY), None, None),
        (f(f32::NAN), None, None),
    ];
    let cos_in: Vec<[u32; 4]> = cos_cases.iter().map(|&(x, _, _)| [x, 0, 0, 0]).collect();
    run_cases_on(&cos_shader, &cos_in, &[("hardware", false)], |b, i, inp, got| {
        let (_, approx, exact) = cos_cases[i];
        if let Some(w) = exact {
            assert_eq!(got, w, "{b}: rdna v_cos_f32({:#010x}) = {got:#010x}, want {w:#010x}", inp[0]);
        } else if let Some(w) = approx {
            let gf = f32::from_bits(got);
            assert!((gf - w).abs() < 1e-5, "{b}: rdna v_cos_f32({}) = {gf}, want {w}", f32::from_bits(inp[0]));
        } else {
            assert!(f32::from_bits(got).is_nan(), "{b}: rdna v_cos_f32({}) = {got:#010x}, want NaN", f32::from_bits(inp[0]));
        }
    });

    // 2. RDNA legacy_fmad (v_mad_legacy_f32 / v_mac_legacy_f32)
    let mad_cases = [
        [0x3f80_0001, 0x3f7f_fffe, 0xbf80_0000, 0],
        [0x0000_0001, 0x3f80_0000, 0x0000_0000, 0],
        [0x0000_0001, 0x7f80_0000, 0x3f80_0000, 0],
        [0, 0x7f80_0000, 0x3f80_0000, 0],
        [0, 0xbf80_0000, 0x8000_0000, 0],
        [0, 0x3f80_0000, 0x0000_0001, 0],
    ];
    let mad_want = [
        0xa880_0000u32,
        0x0000_0000,
        0x3f80_0000,
        0x3f80_0000,
        0x0000_0000,
        0x0000_0000,
    ];
    for (name, sh) in [("v_mad_legacy_f32", &mad_shader), ("v_mac_legacy_f32", &mac_shader)] {
        run_cases_on(sh, &mad_cases, &[("hardware", false)], |b, i, _, got| {
            assert_eq!(got, mad_want[i], "{b}: rdna {name} case {i}: got {got:#010x}, want {:#010x}", mad_want[i]);
        });
    }

    // 3. RDNA legacy_mul with denormals
    let (denorm, neg_denorm, min_normal) = (0x0000_0001u32, 0x8040_0000u32, 0x0080_0000u32);
    let mul_cases: &[(u32, u32, u32)] = &[
        (f(0.0), f(f32::INFINITY), f(0.0)),
        (f(-0.0), f(f32::NAN), f(0.0)),
        (f(f32::NAN), f(0.0), f(0.0)),
        (denorm, f(f32::INFINITY), f(0.0)),
        (f(f32::NAN), neg_denorm, f(0.0)),
        (denorm, f(2.0f32.powi(100)), f(0.0)),
        (min_normal, f(2.0), f(f32::MIN_POSITIVE * 2.0)),
        (f(1.5), f(-4.0), f(-6.0)),
    ];
    let mul_in: Vec<[u32; 4]> = mul_cases.iter().map(|&(a, b, _)| [a, b, 0, 0]).collect();
    run_cases_on(&mul_shader, &mul_in, &[("hardware", false)], |b, i, inp, got| {
        assert_eq!(got, mul_cases[i].2, "{b}: rdna v_mul_legacy_f32({:#010x}, {:#010x}) = {got:#010x}, want {:#010x}", inp[0], inp[1], mul_cases[i].2);
    });

    // 4. Branchless LDS sink: OOB writes hit sink (dword 128), never clobbering dword 127,
    // and OOB reads return 0 (never reading back OOB sink writes).
    let lds_cases: &[([u32; 4], u32)] = &[
        ([512, 0xDEAD_BEEF, 0xCAFE_BABE, 508], 0xCAFE_BABE),
        ([1024, 0xDEAD_BEEF, 0xCAFE_BABE, 508], 0xCAFE_BABE),
        ([0xFFFF_FFF0, 0xDEAD_BEEF, 0xCAFE_BABE, 508], 0xCAFE_BABE),
        ([512, 0xDEAD_BEEF, 0xCAFE_BABE, 512], 0x0000_0000),
        ([508, 0xDEAD_BEEF, 0xCAFE_BABE, 508], 0xDEAD_BEEF),
        ([0, 0x1234_5678, 0xCAFE_BABE, 0], 0x1234_5678),
    ];
    let lds_in: Vec<[u32; 4]> = lds_cases.iter().map(|&(c, _)| c).collect();
    run_cases_on(&lds_sink_shader, &lds_in, &[("hardware", false)], |b, i, inp, got| {
        assert_eq!(
            got, lds_cases[i].1,
            "{b}: lds_sink case {i} (write@{}, read@{}) = {got:#010x}, want {:#010x}",
            inp[0], inp[3], lds_cases[i].1
        );
    });
}

/// Hardware silicon check for RDNA 3 `nan_guard` (`OEQ` + `select` +
/// `v_maxmin_f32`) against the integer bit-twiddling path on both
/// `NanGuard::Color16` (`exp mrt0 compr`) and `NanGuard::Color32` (`exp mrt0`)
/// with dynamic runtime inputs.
#[test]
fn rdna_nan_guard_color16_and_color32_match_integer_path() {
    use super::container::SigElement;
    use super::host::{Draw, stub_vs};
    if !rdna_card() {
        eprintln!("no RDNA card; skipped");
        return;
    }
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(host) = Host::new(false) else {
        return;
    };
    let build_ps = |compr: bool, rdna_bits: u32| -> HostShader {
        let mut words = vec![
            vop1(0x001, 0, sgpr(0)),
            vop1(0x001, 1, sgpr(1)),
            vop1(0x001, 2, sgpr(2)),
            vop1(0x001, 3, sgpr(3)),
            0xF800_180F | (u32::from(compr) << 10),
            if compr { 0x0100_0100 } else { 0x0302_0100 },
            S_ENDPGM,
        ];
        let native = NativeProgram {
            stage: HwStage::Ps,
            wave64: false,
            vgprs: 4,
            layout: vec![RootParam {
                root: RootType::Constants,
                slot: 0,
                user_data: 0,
                sgprs: 4,
                table_offset_dwords: 0,
                base_register: 0,
            }],
            used: Vec::new(),
            io: StageIo::Ps {
                inputs: Vec::new(),
                input_addr: 0,
                db_shader_control: 0,
                per_sample: false,
                patches: Vec::new(),
                formats: compr.then_some(crate::native::ExportFormats {
                    col: 4,
                    z: 0,
                    slots: std::array::from_fn(|k| Some(k as u8)),
                }),
            },
            code: words.drain(..).flat_map(|w| w.to_le_bytes()).collect(),
        };
        let outputs = vec![SigElement {
            name: "SV_Target".into(),
            index: 0,
            kind: 16,
            comp: 9,
            interp: 0,
            row: Some(0),
            col: 0,
            cols: 4,
            usage: 0,
            half: false,
        }];
        let p = ir::build(&native.code, false, 4).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = io::raise(&p, &native).unwrap();
        lower::TEST_RDNA.set(Some(rdna_bits));
        let lowered = lower::lower(&lower::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &io,
            res: &res,
            inputs: Vec::new(),
            outputs,
            prims: Vec::new(),
            mesh_stride: 0,
        })
        .unwrap();
        lower::TEST_RDNA.set(None);
        HostShader {
            stage: HwStage::Ps,
            dxil: lowered.dxil,
            user_data: lowered.user_data,
            samplers: lowered.samplers,
            static_samplers: Vec::new(),
            root_cbvs: lowered.root_cbvs,
            root_srvs: lowered.root_srvs,
            root_uavs: lowered.root_uavs,
            root_indexed_views: Vec::new(),
            half_views: lowered.half_views,
        }
    };
    let draw_pixel = |ps: &HostShader, c: [u32; 4]| -> [u32; 4] {
        let vs = stub_vs(ps).unwrap();
        let (root, pso) = host.pipeline(&vs, ps).unwrap();
        let mut ud = vec![0u32; ps.user_data_dwords().max(1) as usize];
        for u in &ps.user_data {
            ud[u.index as usize] = c[u.dword as usize];
        }
        let verts: [f32; 12] = [
            -1.0, 3.0, 0.5, 1.0,
            -1.0, -1.0, 0.5, 1.0,
            3.0, -1.0, 0.5, 1.0,
        ];
        let texels = host
            .draw(
                &root,
                &pso,
                &Draw {
                    roots: vec![(0, Root::Constants(ud))],
                    textures: &[],
                    samplers: &[],
                    vertices: &verts,
                    stride: 16,
                    size: (4, 4),
                    mesh_groups: 0,
                },
            )
            .unwrap();
        texels[0].map(f32::to_bits)
    };

    // 1. Color16 (`exp mrt0 compr`) across all 16 FP16 edge encodings.
    let ps16_int = build_ps(true, 0);
    let ps16_rdna = build_ps(true, super::rdna::ALL);
    assert_ne!(ps16_int.dxil, ps16_rdna.dxil, "Color16 RDNA path must differ");
    let edges16: [u32; 16] = [
        0x0000, 0x8000, 0x0001, 0x8001, 0x03FF, 0x0400, 0x3C00, 0x3555,
        0xC000, 0x7BFF, 0xFBFF, 0x7C00, 0xFC00, 0x7E00, 0x7C01, 0xFFFF,
    ];
    for chunk in edges16.chunks_exact(4) {
        let c = [chunk[0] | (chunk[1] << 16), chunk[2] | (chunk[3] << 16), 0, 0];
        let a = draw_pixel(&ps16_int, c);
        let b = draw_pixel(&ps16_rdna, c);
        assert_eq!(a, b, "Color16 mismatch for {chunk:#06x?}: int={a:#010x?}, rdna={b:#010x?}");
    }

    // 2. Color32 (`exp mrt0`) across finite, HDR > 65024, denormal, ±Inf, and NaN.
    let ps32_int = build_ps(false, 0);
    let ps32_rdna = build_ps(false, super::rdna::ALL);
    assert_ne!(ps32_int.dxil, ps32_rdna.dxil, "Color32 RDNA path must differ");
    let edges32: [[u32; 4]; 4] = [
        [0x0000_0000, 0x8000_0000, 0x3F00_0000, 0x3F80_0000],
        [65024.0f32.to_bits(), (-65024.0f32).to_bits(), 65504.0f32.to_bits(), 100_000.0f32.to_bits()],
        [(-1e10f32).to_bits(), f32::INFINITY.to_bits(), f32::NEG_INFINITY.to_bits(), 0x7FC0_0000],
        [0x7F80_0001, 0xFFFF_FFFF, 0x0000_0001, 0x8040_0000],
    ];
    for c in edges32 {
        let a = draw_pixel(&ps32_int, c);
        let b = draw_pixel(&ps32_rdna, c);
        assert_eq!(a, b, "Color32 mismatch for {c:#010x?}: int={a:#010x?}, rdna={b:#010x?}");
    }
}

/// VOP3P encoding `op vdst, src0, src1, src2` with explicit packed modifiers.
#[allow(clippy::too_many_arguments)]
const fn vop3p(
    op: u8,
    vdst: u8,
    src0: u16,
    src1: u16,
    src2: u16,
    opsel: u8,
    opsel_hi: u8,
    neg: u8,
    neg_hi: u8,
    clamp: bool,
) -> [u32; 2] {
    [
        (0x33 << 26)
            | ((op as u32 & 0x7F) << 16)
            | ((clamp as u32) << 15)
            | (((opsel_hi as u32 >> 2) & 1) << 14)
            | ((opsel as u32 & 7) << 11)
            | ((neg_hi as u32 & 7) << 8)
            | (vdst as u32),
        ((neg as u32 & 7) << 29)
            | ((opsel_hi as u32 & 3) << 27)
            | ((src2 as u32 & 0x1FF) << 18)
            | ((src1 as u32 & 0x1FF) << 9)
            | (src0 as u32 & 0x1FF),
    ]
}

/// Builds a 1-thread VALU compute shader with `TEST_RADV` set to `radv_bits`.
fn build_valu_cs_radv(body: &[u32], radv_bits: u32) -> HostShader {
    let mut words = Vec::new();
    words.push(s_mov_b32(5, 0x80));
    words.extend_from_slice(&s_load_dwordx4(8, 4));
    for i in 0..4u8 {
        words.push(vop1(0x001, i + 1, sgpr(i)));
    }
    words.extend_from_slice(body);
    words.extend_from_slice(&buffer_store_dword(0, 8, 0));
    words.push(S_ENDPGM);
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 8,
        layout: vec![
            RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 4,
            user_data: 4,
            slot: 1,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 5 << 1,
            threads: [1, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = ir::build(&native.code, false, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
    let io = io::raise(&p, &native).expect("io::raise");
    lower::TEST_RADV.set(Some(radv_bits));
    let lowered = lower::lower(&lower::Parts {
        native: &native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    })
    .expect("lower");
    lower::TEST_RADV.set(None);
    HostShader {
        stage: HwStage::Cs,
        dxil: lowered.dxil,
        user_data: lowered.user_data,
        samplers: lowered.samplers,
        static_samplers: Vec::new(),
        root_cbvs: lowered.root_cbvs,
        root_srvs: lowered.root_srvs,
        root_uavs: lowered.root_uavs,
        root_indexed_views: res.root_indexed_views,
        half_views: lowered.half_views,
    }
}

/// True when running under Wine on an AMD RDNA GPU (our patched vkd3d-proton + RADV stack).
fn radv_card() -> bool {
    rdna_card() && std::env::var_os("WINEDLLOVERRIDES").is_some()
}

/// `v_dot2_f32_f16` (VOP3P, with opsel/neg/clamp) and `v_dot2c_f32_f16` (VOP2).
#[test]
fn v_dot2_f32_f16_and_v_dot2c_f32_f16_match_hardware() {
    // 1. v_dot2_f32_f16 v0, v1, v2, v3 (opsel=0, opsel_hi=3 -> lo*lo + hi*hi + acc)
    let plain = build_valu_cs(&vop3p(
        0x13,
        0,
        vgpr(1),
        vgpr(2),
        vgpr(3),
        0,
        0b11,
        0,
        0,
        false,
    ));
    // (1.5, -2.0) . (4.0, 3.0) + 10.0 = 6.0 - 6.0 + 10.0 = 10.0
    // (2.0, 0.5) . (3.0, -4.0) + 1.25 = 6.0 - 2.0 + 1.25 = 5.25
    let pack = |lo: u16, hi: u16| u32::from(lo) | (u32::from(hi) << 16);
    let h1_5 = 0x3E00;
    let h_m2 = 0xC000;
    let h4 = 0x4400;
    let h3 = 0x4200;
    let h2 = 0x4000;
    let h0_5 = 0x3800;
    let h_m4 = 0xC400;
    let cases = [
        [pack(h1_5, h_m2), pack(h4, h3), 10.0f32.to_bits(), 0],
        [pack(h2, h0_5), pack(h3, h_m4), 1.25f32.to_bits(), 0],
    ];
    let want = [10.0f32.to_bits(), 5.25f32.to_bits()];
    run_cases(&plain, &cases, |label, i, _, got| {
        assert_eq!(got, want[i], "{label} v_dot2_f32_f16 case {i}");
    });

    // 2. v_dot2_f32_f16 with opsel swapping src0 halves, neg_hi on src1, neg on acc, clamp
    let modded = build_valu_cs(&vop3p(
        0x13,
        0,
        vgpr(1),
        vgpr(2),
        vgpr(3),
        0b01, // lo lane reads src0.hi, src1.lo
        0b10, // hi lane reads src0.lo, src1.hi
        0b100, // negate src2 (acc)
        0b010, // negate hi lane of src1
        true,  // clamp [0, 1]
    ));
    // lo: src0.hi(-2.0) * src1.lo(0.5) = -1.0
    // hi: src0.lo(1.5) * (-src1.hi(-2.0) = +2.0) = +3.0
    // -acc(-1.5) = -1.5 -> sum = 0.5 -> clamped = 0.5
    // case 1: acc = 0.0 -> sum = 2.0 -> clamped = 1.0
    let mod_cases = [
        [pack(h1_5, h_m2), pack(h0_5, h_m2), 1.5f32.to_bits(), 0],
        [pack(h1_5, h_m2), pack(h0_5, h_m2), 0.0f32.to_bits(), 0],
    ];
    let mod_want = [0.5f32.to_bits(), 1.0f32.to_bits()];
    run_cases(&modded, &mod_cases, |label, i, _, got| {
        assert_eq!(got, mod_want[i], "{label} v_dot2_f32_f16 modded case {i}");
    });

    // 3. v_dot2c_f32_f16 v0, v1, v2 (VOP2 0x02): v0 = v3; v_dot2c_f32_f16 v0, v1, v2
    let vop2_dot2c = (0x02u32 << 25) | (0u32 << 17) | (2u32 << 9) | vgpr(1) as u32;
    let dot2c = build_valu_cs(&[vop1(0x001, 0, vgpr(3)), vop2_dot2c]);
    run_cases(&dot2c, &cases, |label, i, _, got| {
        assert_eq!(got, want[i], "{label} v_dot2c_f32_f16 case {i}");
    });
}

/// Live RADV silicon test for `RADV.alu` bridges (`F2I_SAT`, `FMA_F16`, `D16_PACK`).
#[test]
fn radv_alu_and_d16_bridges_match_standard_dxil_on_radv() {
    if !radv_card() {
        eprintln!("no Wine/RADV RDNA card; skipped");
        return;
    }
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let host = Host::new(false).expect("RADV hardware device");
    let run_one = |shader: &HostShader, c: [u32; 4]| -> u32 {
        let (root, pso) = host.compute_pipeline(shader).expect("compute pipeline");
        let mut ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
        for u in &shader.user_data {
            if u.root == RootType::Constants {
                ud[u.index as usize] = c[u.dword as usize];
            }
        }
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(0, Root::Constants(ud))],
                    views: &[View::RawUav(1)],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .expect("dispatch");
        out[0][0]
    };

    // 1. FMA_F16: v_fma_mixlo_f16 (0x21) + v_fma_mixhi_f16 (0x22), with and without clamp.
    //    Includes exact single-rounding tie case: (1 + 2^-12)^2 + 0 = 1 + 2^-11 + 2^-24:
    //    double-rounding gives 0x3c00, true hardware v_fma_mixlo_f16 gives 0x3c01!
    let mixlo = [
        vop1(0x001, 0, vgpr(4)), // seed v0 high half with v4
        vop3p(0x21, 0, vgpr(1), vgpr(2), vgpr(3), 0, 0, 0, 0, false)[0],
        vop3p(0x21, 0, vgpr(1), vgpr(2), vgpr(3), 0, 0, 0, 0, false)[1],
    ];
    let mixlo_std = build_valu_cs_radv(&mixlo, 0);
    let mixlo_radv = build_valu_cs_radv(&mixlo, super::radv_bridge::FMA_F16);
    let tie = 0x3F80_0800u32; // 1.0 + 2^-12
    assert_eq!(run_one(&mixlo_std, [tie, tie, 0, 0xABCD_0000]), 0xABCD_3C00);
    assert_eq!(
        run_one(&mixlo_radv, [tie, tie, 0, 0xABCD_0000]),
        0xABCD_3C01,
        "RADV.alu fma_f32_to_f16_amd must perform single-rounding hardware v_fma_mixlo_f16"
    );

    let mixhi_clamp = [
        vop1(0x001, 0, vgpr(4)), // seed v0 low half with v4
        vop3p(0x22, 0, vgpr(1), vgpr(2), vgpr(3), 0, 0, 0, 0, true)[0],
        vop3p(0x22, 0, vgpr(1), vgpr(2), vgpr(3), 0, 0, 0, 0, true)[1],
    ];
    let mixhi_std = build_valu_cs_radv(&mixhi_clamp, 0);
    let mixhi_radv = build_valu_cs_radv(&mixhi_clamp, super::radv_bridge::FMA_F16);
    for c in [
        [0.5f32.to_bits(), 0.5f32.to_bits(), 0.25f32.to_bits(), 0x0000_1234], // 0.5 -> 0x3800
        [2.0f32.to_bits(), 3.0f32.to_bits(), 1.0f32.to_bits(), 0x0000_1234],  // 7.0 -> clamped 1.0 (0x3C00)
        [(-2.0f32).to_bits(), 1.0f32.to_bits(), 0.5f32.to_bits(), 0x0000_1234], // -1.5 -> clamped 0.0 (0x0000)
    ] {
        let a = run_one(&mixhi_std, c);
        let b = run_one(&mixhi_radv, c);
        assert_eq!(a, b, "v_fma_mixhi_f16 clamp mismatch for {c:#010x?}");
    }

    // 3. D16_PACK: image_load d16 (1-, 2-, 3-, 4-channel) + buffer_load_format_d16_xyzw.
    let build_d16_cs = |radv_bits: u32| -> HostShader {
        let mut words = vec![
            0xBE81_0380, // s1 = 0
            0xF40C_0400, 0xFA00_0000, // 2D texture SRV to s[16:23] from s[0:1]+0
            0xF408_0600, 0xFA00_0020, // typed buffer SRV to s[24:27] from s[0:1]+32
            0xF408_0300, 0xFA00_0030, // raw output UAV to s[12:15] from s[0:1]+48
            0x7E00_0280, // v0 = 0 (x)
            0x7E02_0280, // v1 = 0 (y)
            0x7E1E_0280, // v15 = 0 (output offset / buffer index)
        ];
        // image_load v2, v[0:1], s[16:23] dmask:0x1 dim:SQ_RSRC_IMG_2D d16 (1 ch -> v2)
        words.extend([0xF000_0108, 0x8004_0200]);
        // image_load v3, v[0:1], s[16:23] dmask:0x3 dim:SQ_RSRC_IMG_2D d16 (2 ch -> v3)
        words.extend([0xF000_0308, 0x8004_0300]);
        // image_load v[4:5], v[0:1], s[16:23] dmask:0x7 dim:SQ_RSRC_IMG_2D d16 (3 ch -> v4, v5)
        words.extend([0xF000_0708, 0x8004_0400]);
        // image_load v[6:7], v[0:1], s[16:23] dmask:0xf dim:SQ_RSRC_IMG_2D d16 (4 ch -> v6, v7)
        words.extend([0xF000_0F08, 0x8004_0600]);
        // buffer_load_format_d16_xyzw v[8:9], v15, s[24:27], 0 idxen (MUBUF op 0x83 = 1<<24 | 0x03<<18, idxen bit 13)
        words.extend([0xE000_2000 | (0x83 << 18), 0x8006_080F]);
        // Store v2..v9 to output dwords 0..7
        for (i, vreg) in (2..=9u32).enumerate() {
            words.extend([0xE070_1000 | (i as u32 * 4), 0x8003_000F | (vreg << 8)]);
        }
        words.push(S_ENDPGM);
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: false,
            vgprs: 16,
            layout: vec![RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 0,
                slot: 0,
            }],
            used: vec![
                UsedResource {
                    kind: ResourceType::Srv,
                    root: RootType::Table,
                    table_offset_dwords: 0,
                    lower_bound: 0,
                    stride: 0,
                    dwords: 8,
                    user_data: 0,
                    slot: 0,
                },
                UsedResource {
                    kind: ResourceType::Srv,
                    root: RootType::Table,
                    table_offset_dwords: 8,
                    lower_bound: 0,
                    stride: 0,
                    dwords: 4,
                    user_data: 0,
                    slot: 0,
                },
                UsedResource {
                    kind: ResourceType::Uav,
                    root: RootType::Table,
                    table_offset_dwords: 12,
                    lower_bound: 0,
                    stride: 0,
                    dwords: 4,
                    user_data: 0,
                    slot: 0,
                },
            ],
            io: StageIo::Cs(ComputeIo {
                rsrc2: 1 << 1,
                threads: [1, 1, 1],
            }),
            code: words.into_iter().flat_map(u32::to_le_bytes).collect(),
        };
        let p = ir::build(&native.code, false, native.vgprs).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = io::raise(&p, &native).unwrap();
        lower::TEST_RADV.set(Some(radv_bits));
        let lowered = lower::lower(&lower::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &io,
            res: &res,
            inputs: Vec::new(),
            outputs: Vec::new(),
            prims: Vec::new(),
            mesh_stride: 0,
        })
        .unwrap();
        lower::TEST_RADV.set(None);
        HostShader {
            stage: HwStage::Cs,
            dxil: lowered.dxil,
            user_data: lowered.user_data,
            samplers: lowered.samplers,
            static_samplers: Vec::new(),
            root_cbvs: lowered.root_cbvs,
            root_srvs: lowered.root_srvs,
            root_uavs: lowered.root_uavs,
            root_indexed_views: res.root_indexed_views,
            half_views: lowered.half_views,
        }
    };
    let d16_std = build_d16_cs(0);
    let d16_radv = build_d16_cs(super::radv_bridge::D16_PACK);
    assert_ne!(d16_std.dxil, d16_radv.dxil, "D16_PACK RADV path must differ");
    let texel = [[1.5f32, -2.25, 0.125, 42.5]];
    let buf_data = [
        (-0.5f32).to_bits(),
        3.75f32.to_bits(),
        100.0f32.to_bits(),
        0.0f32.to_bits(),
    ];
    let run_d16 = |shader: &HostShader| -> Vec<u32> {
        let (root, pso) = host.compute_pipeline(shader).expect("d16 pipeline");
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(0, Root::Constants(vec![0; shader.user_data_dwords() as usize]))],
                    views: &[
                        View::Texture(1, 1, &texel),
                        View::Buffer {
                            data: &buf_data,
                            stride: super::host::Stride::Typed,
                        },
                        View::RawUav(8),
                    ],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .expect("d16 dispatch");
        out[0].clone()
    };
    let got_std = run_d16(&d16_std);
    let got_radv = run_d16(&d16_radv);
    assert_eq!(got_std, got_radv, "D16_PACK mismatch: std={got_std:#010x?}, radv={got_radv:#010x?}");
}

/// Live RADV silicon test for `RADV.tex_gather` (`image_gather4_l` and `image_gather4_l_o`)
/// on an NPOT mipmapped 2D texture (`80x45`, 4 mips) matching a Hi-Z depth pyramid.
#[test]
fn radv_tex_gather_bridge_matches_standard_dxil_on_radv() {
    use windows::Win32::Graphics::Direct3D12::*;
    if !radv_card() {
        eprintln!("no Wine/RADV RDNA card; skipped");
        return;
    }
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let host = Host::new(false).expect("RADV hardware device");
    const W: u32 = 80;
    const H: u32 = 45;
    const MIPS: u16 = 4;

    // Encode unique value `mip * 10000 + y * 100 + x` in every texel across all 4 mips.
    let mut texels = Vec::new();
    for mip in 0..u32::from(MIPS) {
        let (mw, mh) = ((W >> mip).max(1), (H >> mip).max(1));
        for y in 0..mh {
            for x in 0..mw {
                let v = (mip * 10000 + y * 100 + x) as f32;
                texels.push([v, v + 0.25, v + 0.5, v + 0.75]);
            }
        }
    }

    // (opcode, offset_word, u, v, lod)
    let off = |ox: i32, oy: i32| ((ox & 0x3F) as u32) | (((oy & 0x3F) as u32) << 8);
    let cases: &[(u32, Option<u32>, f32, f32, f32)] = &[
        (0x44, None, 10.0 / 80.0, 5.0 / 45.0, 0.0),          // image_gather4_l mip 0
        (0x44, None, 10.0 / 40.0, 5.0 / 22.0, 1.0),          // image_gather4_l mip 1 (40x22)
        (0x44, None, 5.0 / 20.0, 3.0 / 11.0, 2.0),           // image_gather4_l mip 2 (20x11)
        (0x44, None, 4.0 / 10.0, 2.0 / 5.0, 3.0),            // image_gather4_l mip 3 (10x5)
        (0x54, Some(off(2, 0)), 5.0 / 20.0, 3.0 / 11.0, 2.0), // image_gather4_l_o (+2,0) mip 2
        (0x54, Some(off(0, 2)), 5.0 / 20.0, 3.0 / 11.0, 2.0), // image_gather4_l_o (0,+2) mip 2
        (0x54, Some(off(2, 2)), 5.0 / 20.0, 3.0 / 11.0, 2.0), // image_gather4_l_o (+2,+2) mip 2
        (0x54, Some(off(-1, -1)), 5.0 / 20.0, 3.0 / 11.0, 2.0), // image_gather4_l_o (-1,-1) mip 2
    ];

    let build = |radv_bits: u32| -> HostShader {
        let mut words = vec![
            0xBE81_0380,
            0xBE83_0380,
            0xF40C_0400, 0xFA00_0000, // 2D texture SRV -> s[16:23]
            0xF408_0300, 0xFA00_0020, // raw output UAV -> s[12:15]
            0xF408_0601, 0xFA00_0000, // sampler -> s[24:27]
            0x7E1E_0280,              // v15 = 0
        ];
        for (i, &(op, oword, u, v, lod)) in cases.iter().enumerate() {
            let mut addr = Vec::new();
            if let Some(ow) = oword {
                addr.push(ow);
            }
            addr.extend([u.to_bits(), v.to_bits(), lod.to_bits()]);
            for (reg, bits) in addr.iter().enumerate() {
                words.extend([0x7E00_02FF | ((reg as u32) << 17), *bits]);
            }
            // MIMG, 2D (dim=1 -> 1<<3), dmask:R (0x1<<8), v0.. addr, s16 SRV, s24 sampler, dst v[8:11]
            words.extend([0xF000_0108 | (op << 18), 0x00C4_0800]);
            for ch in 0..4u32 {
                let byte_off = (i as u32 * 4 + ch) * 4;
                words.extend([0xE070_1000 | byte_off, 0x8003_000F | ((8 + ch) << 8)]);
            }
        }
        words.push(S_ENDPGM);
        let table = |slot, user_data| RootParam {
            root: RootType::Table,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data,
            slot,
        };
        let range = |kind, at, dwords, slot, user_data| UsedResource {
            kind,
            root: RootType::Table,
            table_offset_dwords: at,
            lower_bound: 0,
            stride: 0,
            dwords,
            user_data,
            slot,
        };
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: false,
            vgprs: 16,
            layout: vec![table(0, 0), table(1, 2)],
            used: vec![
                range(ResourceType::Srv, 0, 8, 0, 0),
                range(ResourceType::Uav, 8, 4, 0, 0),
                range(ResourceType::Sampler, 0, 4, 1, 2),
            ],
            io: StageIo::Cs(ComputeIo {
                rsrc2: 3 << 1,
                threads: [1, 1, 1],
            }),
            code: words.into_iter().flat_map(u32::to_le_bytes).collect(),
        };
        let p = ir::build(&native.code, false, native.vgprs).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = io::raise(&p, &native).unwrap();
        lower::TEST_RADV.set(Some(radv_bits));
        let lowered = lower::lower(&lower::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &io,
            res: &res,
            inputs: Vec::new(),
            outputs: Vec::new(),
            prims: Vec::new(),
            mesh_stride: 0,
        })
        .unwrap();
        lower::TEST_RADV.set(None);
        HostShader {
            stage: HwStage::Cs,
            dxil: lowered.dxil,
            user_data: lowered.user_data,
            samplers: lowered.samplers,
            static_samplers: Vec::new(),
            root_cbvs: lowered.root_cbvs,
            root_srvs: lowered.root_srvs,
            root_uavs: lowered.root_uavs,
            root_indexed_views: res.root_indexed_views,
            half_views: lowered.half_views,
        }
    };

    let sampler = D3D12_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxLOD: f32::MAX,
        MaxAnisotropy: 1,
        ..Default::default()
    };
    let std_s = build(0);
    let radv_s = build(super::radv_bridge::TEX_GATHER);
    assert_ne!(std_s.dxil, radv_s.dxil, "TEX_GATHER RADV path must differ");
    let run = |shader: &HostShader| -> Vec<f32> {
        let (root, pso) = host.compute_pipeline(shader).expect("gather pipeline");
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(0, Root::Constants(vec![0; shader.user_data_dwords() as usize]))],
                    views: &[
                        View::TextureMips(W, H, MIPS, &texels),
                        View::RawUav((cases.len() * 4) as u32),
                    ],
                    samplers: &[sampler],
                    groups: [1, 1, 1],
                },
            )
            .expect("gather dispatch");
        out[0].iter().copied().map(f32::from_bits).collect()
    };
    let got_std = run(&std_s);
    let got_radv = run(&radv_s);
    for (i, (a, b)) in got_std.chunks_exact(4).zip(got_radv.chunks_exact(4)).enumerate() {
        assert_eq!(a, b, "image_gather4_l/_o case {i} mismatch: std={a:?}, radv={b:?}");
    }
}

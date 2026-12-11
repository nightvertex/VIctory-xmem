//! Cube samples with gradients select their level by the footprint (after
//! DexNom/VIctory 921d8d3b).

use super::host::{Dispatch, Host, Root, View};
use super::intersect_tests::build_compute_shader;
use crate::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use windows::Win32::Graphics::Direct3D12::*;

/// The level is the red channel on all six faces so every sample returns
/// its selected mip directly (including the fraction with trilinear filtering).
#[test]
fn guest_cube_gradient_selects_mip_by_footprint() {
    const SIZE: usize = 64;
    const MIPS: u16 = 7;
    let mut words = vec![
        0xBE81_0380,
        0xBE83_0380, // s1, s3 = 0 (upper halves of the tables)
        0xF40C_0400,
        0xFA00_0000, // cube SRV to s[16:23] from s[0:1]
        0xF408_0300,
        0xFA00_0020, // raw output UAV to s[12:15] from s[0:1]+32
        0xF408_0601,
        0xFA00_0000, // sampler to s[24:27] from s[2:3]
        0x7E1E_0280, // v15 = 0 for output byte offsets
    ];
    let cases = [
        // image_sample_d: successive XY footprints (in texels).
        (0x22, 1.0, 0.0, 0.0),
        (0x22, 2.0, 0.0, 1.0),
        (0x22, 16.0, 0.0, 4.0),
        (0x22, 0.000001, 0.0, 0.0),
        (0x22, 0.0, 0.0, 0.0),
        // image_sample_d_cl: an instruction-specified minimum level.
        (0x23, 1.0, 3.0, 3.0),
        (0x23, 16.0, 2.0, 4.0),
        (0x23, 0.0, 2.0, 2.0),
        // image_sample_l and image_sample_lz: the level is given directly.
        (0x24, 0.0, 2.0, 2.0),
        (0x27, 0.0, 0.0, 0.0),
    ];
    for (i, &(op, footprint, lod, _)) in cases.iter().enumerate() {
        let delta = footprint / SIZE as f32;
        let mut addr = Vec::new();
        if op == 0x22 || op == 0x23 {
            addr.extend([delta, 0.0, 0.0, delta]); // derivatives along the face
        }
        addr.extend([1.5f32, 1.5, 0.0]); // positive X face, center
        if op == 0x23 || op == 0x24 {
            addr.push(lod);
        }
        for (reg, value) in addr.iter().enumerate() {
            words.extend([0x7E00_02FF | ((reg as u32) << 17), value.to_bits()]);
        }
        // MIMG, CUBE, dmask:R, v0... inputs, SRV s16, sampler s24, result v10.
        words.extend([0xF000_0118 | (op << 18), 0x00C4_0A00]);
        // buffer_store_dword v10, v15, s[12:15], 0 offen offset:i*4
        words.extend([0xE070_1000 | (i as u32 * 4), 0x8003_0A0F]);
    }
    words.push(0xBF81_0000); // s_endpgm
    let table = |slot, user_data| RootParam {
        root: RootType::Table,
        table_offset_dwords: 0,
        sgprs: 1,
        base_register: 0,
        user_data,
        slot,
    };
    let range = |kind, at, words, slot, user_data| UsedResource {
        kind,
        root: RootType::Table,
        table_offset_dwords: at,
        lower_bound: 0,
        stride: 0,
        dwords: words,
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
    let (shader, _) = build_compute_shader(&native).unwrap();
    let texels: Vec<_> = (0..6)
        .flat_map(|_| {
            (0..MIPS).flat_map(|mip| std::iter::repeat_n([f32::from(mip); 4], (SIZE >> mip).pow(2)))
        })
        .collect();
    let sampler = D3D12_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxLOD: f32::MAX,
        MaxAnisotropy: 1,
        ..Default::default()
    };
    for (name, warp) in [("WARP", true), ("hardware", false)] {
        let Ok(host) = Host::new(warp) else {
            eprintln!("no SM 6.6 {name} device; skipped");
            continue;
        };
        let (root, pso) = host.compute_pipeline(&shader).unwrap();
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(
                        0,
                        Root::Constants(vec![0; shader.user_data_dwords() as usize]),
                    )],
                    views: &[
                        View::Cube(SIZE as u32, MIPS, &texels),
                        View::RawUav(cases.len() as u32),
                    ],
                    samplers: &[sampler],
                    groups: [1, 1, 1],
                },
            )
            .unwrap();
        let levels: Vec<_> = out[0].iter().copied().map(f32::from_bits).collect();
        let expected = cases.map(|(_, _, _, mip)| mip);
        assert_eq!(levels.as_slice(), expected, "{name}");
    }
}

/// With the RADV `CUBE_RAW` bridge enabled, pre-projected `(s, t, face)` and 2D
/// face-space gradients bypass `cube_direction` + `nir_cube_amd` and execute
/// native `image_sample_d`/`_cl`/`_l`/`_lz` on cubemaps across all 6 faces and
/// mip levels, matching standard DXIL bit-for-bit.
#[test]
fn guest_cube_raw_bridge_matches_standard_dxil_across_faces_and_mips_on_radv() {
    if std::env::var_os("WINEDLLOVERRIDES").is_none() {
        eprintln!("not running under Wine/RADV; skipped");
        return;
    }
    let Ok(host) = Host::new(false) else {
        eprintln!("no SM 6.6 hardware device; skipped");
        return;
    };
    const SIZE: usize = 64;
    const MIPS: u16 = 7;
    // (opcode, ddx_s, ddy_t, s, t, face, lod, expected_mip)
    let cases: &[(u32, f32, f32, f32, f32, f32, f32, f32)] = &[
        (0x22, 1.0, 1.0, 1.25, 1.75, 0.0, 0.0, 0.0),   // +X face, mip 0
        (0x22, 2.0, 2.0, 1.75, 1.25, 1.0, 0.0, 1.0),   // -X face, mip 1
        (0x22, 16.0, 16.0, 1.3, 1.6, 2.0, 0.0, 4.0),   // +Y face, mip 4
        (0x22, 16.0, 1.0, 1.6, 1.3, 3.0, 0.0, 4.0),    // -Y face, anisotropic ratio
        (0x23, 1.0, 1.0, 1.4, 1.8, 4.0, 3.0, 3.0),     // +Z face, sample_d_cl min_lod 3
        (0x23, 16.0, 16.0, 1.8, 1.4, 5.0, 2.0, 4.0),   // -Z face, sample_d_cl footprint > min_lod
        (0x24, 0.0, 0.0, 1.2, 1.9, 4.0, 2.0, 2.0),     // +Z face, sample_l mip 2
        (0x27, 0.0, 0.0, 1.9, 1.2, 5.0, 0.0, 0.0),     // -Z face, sample_lz mip 0
    ];
    let build = |radv_bits: u32| -> super::HostShader {
        let mut words = vec![
            0xBE81_0380,
            0xBE83_0380,
            0xF40C_0400,
            0xFA00_0000,
            0xF408_0300,
            0xFA00_0020,
            0xF408_0601,
            0xFA00_0000,
            0x7E1E_0280,
        ];
        for (i, &(op, fx, fy, s, t, face, lod, _)) in cases.iter().enumerate() {
            let mut addr = Vec::new();
            if op == 0x22 || op == 0x23 {
                addr.extend([fx / SIZE as f32, 0.0, 0.0, fy / SIZE as f32]);
            }
            addr.extend([s, t, face]);
            if op == 0x23 || op == 0x24 {
                addr.push(lod);
            }
            for (reg, value) in addr.iter().enumerate() {
                words.extend([0x7E00_02FF | ((reg as u32) << 17), value.to_bits()]);
            }
            words.extend([0xF000_0118 | (op << 18), 0x00C4_0A00]);
            words.extend([0xE070_1000 | (i as u32 * 4), 0x8003_0A0F]);
        }
        words.push(0xBF81_0000);
        let table = |slot, user_data| RootParam {
            root: RootType::Table,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data,
            slot,
        };
        let range = |kind, at, words, slot, user_data| UsedResource {
            kind,
            root: RootType::Table,
            table_offset_dwords: at,
            lower_bound: 0,
            stride: 0,
            dwords: words,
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
        let p = crate::ir::build(&native.code, false, native.vgprs).unwrap();
        let st = crate::structure::structure(&p).unwrap();
        let res = crate::resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = crate::io::raise(&p, &native).unwrap();
        super::lower::TEST_RADV.set(Some(radv_bits));
        let lowered = super::lower::lower(&super::lower::Parts {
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
        super::lower::TEST_RADV.set(None);
        super::HostShader {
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
    // Encode `face * 100 + mip` in every face's mip texels so face selection and
    // mip selection are both verified simultaneously across all 6 faces.
    let texels: Vec<_> = (0..6u32)
        .flat_map(|face| {
            (0..MIPS).flat_map(move |mip| {
                let val = (face * 100 + u32::from(mip)) as f32;
                std::iter::repeat_n([val; 4], (SIZE >> mip).pow(2))
            })
        })
        .collect();
    let sampler = D3D12_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxLOD: f32::MAX,
        MaxAnisotropy: 1,
        ..Default::default()
    };
    let std_s = build(0);
    let radv_s = build(super::radv_bridge::CUBE_RAW);
    assert_ne!(std_s.dxil, radv_s.dxil, "CUBE_RAW RADV path must differ");
    let run = |shader: &super::HostShader| -> Vec<f32> {
        let (root, pso) = host.compute_pipeline(shader).expect("cube pipeline");
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(0, Root::Constants(vec![0; shader.user_data_dwords() as usize]))],
                    views: &[
                        View::Cube(SIZE as u32, MIPS, &texels),
                        View::RawUav(cases.len() as u32),
                    ],
                    samplers: &[sampler],
                    groups: [1, 1, 1],
                },
            )
            .unwrap();
        out[0].iter().copied().map(f32::from_bits).collect()
    };
    let got_std = run(&std_s);
    let got_radv = run(&radv_s);
    assert_eq!(got_std, got_radv, "RADV.cube_raw mismatch vs standard DXIL");
    for (i, &(_, _, _, _, _, face, _, mip)) in cases.iter().enumerate() {
        assert_eq!(got_radv[i], face * 100.0 + mip, "case {i}");
    }
}

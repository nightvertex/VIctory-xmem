//! The title's level-of-detail and culling settings, overridden at load
//! (`VICTORY_LOD_SCALE`, `VICTORY_SMALL_CULL`, `VICTORY_VEHICLE_LOD_BIAS`;
//! each off without it): fewer and cheaper draws for the submitting thread.
//!
//! The title reads them from its own settings (`settings.xml` in its storage,
//! `advancedGraphics`: `lodScale`, `smallCullThreshold`, `vehicleLodBias`),
//! and the same values can be set there with no code at all
//! (with the title closed). These switches do it without touching the
//! title's files, for A/B runs and launch scripts: the places in
//! `CSettingsManager::ApplySettings` (+0x22434a0, game_scarlett_master.exe
//! 1.0.2.1, the function `crate::resolution` changes the output size in)
//! that copy each value from the live settings into the global the engine
//! reads are made to store the value asked for instead. Each place is
//! compared byte for byte first and left alone, said so, if it differs.
//!
//! The places and globals are ToLIManl/VIctory-Hydra's (ecbd78be7, "Stage
//! 14"); the code here is ours. What they did there (RTX 3060, Ryzen 5 5600X,
//! 1080p at 0.667 scale; self-reported, one PC, with other changes in the
//! same step): world draws 4,069 -> 2,674 a frame at 0.35 / 2.5 / 0.5, and
//! 2,369 with the preset of 0.25 / 3.5 / 1.5 and lower shadows; the median
//! 17.4 -> 21.7 fps. trustno1-coder/VIctory-NVIDIA#446 measured the
//! settings file route (RTX 3060, `lodScale` 1.0 -> 0.6 and `grassLod` 0.8
//! -> 0.4 with three effects off): 5,945 draws / 172 ms -> 4,212 / 125 ms at
//! one spot.
//!
//! The title does not leave the scale there: something stores 1.0 into it
//! later (its LOD start-up, +0x1df5040, does; seen once, some 40 s into a
//! run), while the distance made of it stays. So [`apply_asked`] also keeps
//! the globals at what was asked for the rest of the run ([`hold`]).
//!
//! What the picture loses: `lodScale` sets the distance to which the
//! detailed models are drawn, `clamp(lodScale, 0, 1) * 950 + 50` metres
//! (our settings file holds 1.0, 1,000 m; 0.35 is 382 m), so lower-detail
//! models and their pop come nearer. `smallCullThreshold` (1.0 as the title
//! ships) culls small objects sooner the higher it is. `vehicleLodBias`
//! (0.0) picks lower vehicle models the higher it is.

#[cfg(windows)]
use crate::frame_rate::Patched;
use crate::resolution::Site;

/// The global the engine reads the world LOD scale from; written by
/// [`LOD_SCALE`], then turned into a distance (`clamp(s, 0, 1) * 950 + 50`
/// into +0x6b520b0) by the call that follows it (+0x5edebc0), from `xmm0`.
pub(crate) const LOD_SCALE_GLOBAL: usize = 0xa15e200;
/// The distance detailed models reach, in metres, made of it ([`LOD_SCALE`]).
pub(crate) const LOD_METRES_GLOBAL: usize = 0x6b520b0;
/// The small-object cull threshold's global ([`SMALL_CULL`]).
pub(crate) const SMALL_CULL_GLOBAL: usize = 0x684984c;
/// The vehicle LOD bias's global, stored by its setter +0x5eef340 (`vmovss
/// [+0x8fe0850], xmm0; ret`), which [`VEHICLE_LOD_BIAS`] calls.
pub(crate) const VEHICLE_LOD_BIAS_GLOBAL: usize = 0x8fe0850;
#[cfg(test)]
pub(crate) const VEHICLE_LOD_BIAS_SETTER: usize = 0x5eef340;

/// Globals written by `TREE_QUAL_1_CALL` (`+0x5eb7870`) from `.rdata` tables
/// for tiers 0..=3 (`low`, `med`, `high`, `ultra`).
/// - `TREE_DIST_SCALE_GLOBAL` (`+0x68bd138`): scales `[+0x7676738]`, which drives
///   the octahedral impostor near-cull (`+0x5564410`) and CPU LOD last-level
///   override (`+0xde1d20` -> `+0x5070530`). Because the GPU 3D-tree cull
///   constant buffer (`+0x35a3b80`) populates its LOD distances via
///   `GetDrawableLodDistances` (`+0x5579ce0`) and `GetEntityLodDistances`
///   (`+0x4e65350`) without applying `+0x68bd138` (while all 7 CPU intermediate
///   LOD pickers at `+0x6dfe0` / `+0xb0760` compare `LOD0..LOD_{n-1}` at `1.0x`),
///   [`TREE_DRAWABLE_LOD_ENTRY`] and [`TREE_ENTITY_LOD_ENTRY`] extend ONLY the
///   farthest 3D LOD (`lodDists[last]`) and entity far distance (`out[0..1]`)
///   for tree archetypes with active octahedral impostors, leaving `LOD0..LOD_{n-1}`
///   unchanged at `1.0x`.
/// - `TREE_PASS_LOD_SCALE_GLOBAL` (`+0x68bd13c`): tree/foliage pass LOD scale
///   (`+0x1a79e5`); overwritten back to `0.15` by the imposter config loader
///   `+0x57817f0` after `ApplySettings`, so it must be held.
/// - `TREE_IMPOSTER_MIN_GLOBAL` (`+0x7676558`): minimum size threshold (`3.0` on
///   Low, `0.0` on Med/High/Ultra).
pub(crate) const TREE_DIST_SCALE_GLOBAL: usize = 0x68bd138;
/// Runtime effective tree distance multiplier written each frame at `+0xdc577d`
/// (`base_runtime_scale * [+0x68bd138]`) and read by impostor near-cull
/// (`+0x556436d` -> `+0x4e67250`) and CPU LOD (`+0xde1de7` -> `+0x5070530`).
pub(crate) const TREE_RUNTIME_DIST_SCALE_GLOBAL: usize = 0x7676738;
/// Double-buffered pass `0x23` world LOD scale slots (`+0xa15e100` and `+0x80`
/// = `+0xa15e180`) read by `+0x1a7930` -> `+0x5070530` and impostor pass CB
/// `+0xc4be53`.
pub(crate) const TREE_LOD_SCALE_0_GLOBAL: usize = 0xa15e100;
/// Tree instance-scale multiplier (`1.0f` in `.data`) read by `+0x1a7930` ->
/// `+0x5070530` (`max(1.0, [this+0x328] * [+0x68bd190])`).
pub(crate) const TREE_SIZE_SCALE_GLOBAL: usize = 0x68bd190;
/// `.rdata` `1.0f` and `20.0f` constants used by RAGE 9's LOD math (`+0x4e6545c`).
pub(crate) const RDATA_ONE_F32: usize = 0x5fc6ed8;
pub(crate) const RDATA_TWENTY_F32: usize = 0x6159ce0;
pub(crate) const TREE_PASS_LOD_SCALE_GLOBAL: usize = 0x68bd13c;
pub(crate) const TREE_IMPOSTER_MIN_GLOBAL: usize = 0x7676558;
/// Global written by `TREE_QUAL_2_CALL` (`+0x5ebb990`) into the tree GPU
/// constant buffer (`+0xffa00e`).
pub(crate) const TREE_CB_QUALITY_GLOBAL: usize = 0x6ba7c08;
/// Globals written by `FOLIAGE_LOD_TIER` (`+0x5eb78d0`) that bias the
/// octahedral impostor quality/mip score (`+0xc7034a`, `+0xea1c30`, `+0xea1c38`).
/// Lower bias picks higher-resolution impostors (`imposter.trees.qualityThresholds`
/// at `+0x68bd180`: `[1.0, 1.5, 2.0, 1.0]`).
pub(crate) const FOLIAGE_IMPOSTER_BIAS0_GLOBAL: usize = 0x7676648;
pub(crate) const FOLIAGE_IMPOSTER_BIAS1_GLOBAL: usize = 0x68bd134;

/// RAGE 9's own `.rdata` tier tables (`0=low, 1=med, 2=high, 3=ultra`).
pub(crate) const TREE_DIST_SCALE_TABLE: [f32; 4] = [1.0, 1.0, 1.5, 2.0];
pub(crate) const TREE_PASS_LOD_SCALE_TABLE: [f32; 4] = [0.075, 0.075, 0.225, 0.3];
pub(crate) const TREE_IMPOSTER_MIN_TABLE: [f32; 4] = [3.0, 0.0, 0.0, 0.0];
pub(crate) const TREE_CB_QUALITY_TABLE: [f32; 4] = [0.1, 0.4, 1.0, 1.0];
pub(crate) const FOLIAGE_IMPOSTER_BIAS0_TABLE: [f32; 4] = [0.0, 0.0, -1.0, -1.0];
pub(crate) const FOLIAGE_IMPOSTER_BIAS1_TABLE: [f32; 4] = [1.0, 1.0, 1.0, 0.0];

/// +0x224360a: `vmovss xmm0, [rsi+0xd4]` (the settings' `lodScale`) ;
/// `vmovss [+0xa15e200], xmm0`.
pub(crate) const LOD_SCALE: Site = Site {
    at: 0x224360a,
    what: "world LOD scale",
    bytes: &[
        0xc5, 0xfa, 0x10, 0x86, 0xd4, 0x00, 0x00, 0x00, // vmovss xmm0, [rsi+0xd4]
        0xc5, 0xfa, 0x11, 0x05, 0xe6, 0xab, 0xf1, 0x07, // vmovss [rip+0x7f1abe6], xmm0
    ],
};

/// +0x2243651: `vmovss xmm0, [rsi+0x10c]` (`smallCullThreshold`) ;
/// `vmovss [+0x684984c], xmm0`.
pub(crate) const SMALL_CULL: Site = Site {
    at: 0x2243651,
    what: "small-object cull threshold",
    bytes: &[
        0xc5, 0xfa, 0x10, 0x86, 0x0c, 0x01, 0x00, 0x00, // vmovss xmm0, [rsi+0x10c]
        0xc5, 0xfa, 0x11, 0x05, 0xeb, 0x61, 0x60, 0x04, // vmovss [rip+0x46061eb], xmm0
    ],
};

/// +0x2243720: `vmovss xmm0, [rsi+0x184]` (`vehicleLodBias`) ; `call
/// +0x5eef340`.
pub(crate) const VEHICLE_LOD_BIAS: Site = Site {
    at: 0x2243720,
    what: "vehicle LOD bias",
    bytes: &[
        0xc5, 0xfa, 0x10, 0x86, 0x84, 0x01, 0x00, 0x00, // vmovss xmm0, [rsi+0x184]
        0xe8, 0x13, 0xbc, 0xca, 0x03, // call +0x5eef340
    ],
};

/// +0x1ce8bb0: `GetShadowMapResolution` tier-table lookup (`[1536, 1280, 2048, 4096]`).
pub(crate) const SHADOW_RES: Site = Site {
    at: 0x1ce8bb0,
    what: "shadow map resolution",
    bytes: &[
        0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0xbe, 0x00, 0x04, 0x00, 0x00, 0x83, 0xfa, 0x03,
        0x77, 0x0d, 0x89, 0xd0, 0x4c, 0x8d, 0x15, 0x2e, 0x64, 0x6f, 0x04, 0x41, 0x8b, 0x34, 0x82,
        0x48, 0x8b, 0x7c, 0x24, 0x60,
    ],
};

/// +0x5705b63: active shadow cascade count (`dword_1484DCE38 = 4`).
pub(crate) const SHADOW_CASCADE_COUNT: Site = Site {
    at: 0x5705b63,
    what: "shadow cascade count",
    bytes: &[0xc7, 0x05, 0xcb, 0x72, 0xdd, 0x02, 0x04, 0x00, 0x00, 0x00],
};

/// +0x5ad09fd: extended shadow distance (`[rsi+0x1c4]`).
pub(crate) const SHADOW_DIST_EXT: Site = Site {
    at: 0x5ad09fd,
    what: "extended shadow distance",
    bytes: &[0xc5, 0xfa, 0x10, 0x86, 0xc4, 0x01, 0x00, 0x00],
};

/// +0x5ad0a66: 4-cascade shadow distance scale (`[rsi+0xbc]`).
pub(crate) const SHADOW_DIST_CASCADES: Site = Site {
    at: 0x5ad0a66,
    what: "4-cascade shadow distance",
    bytes: &[0xc5, 0xfa, 0x10, 0x86, 0xbc, 0x00, 0x00, 0x00],
};

/// +0x22436f4: `shadowGrassShadows` (`[rsi+0x154]`) -> `+0x58cb810`.
pub(crate) const SHADOW_GRASS_CALL: Site = Site {
    at: 0x22436f4,
    what: "grass shadows quality",
    bytes: &[
        0x8b, 0x8e, 0x54, 0x01, 0x00, 0x00, 0xe8, 0x11, 0x81, 0x68, 0x03,
    ],
};

/// +0x5ad0a73: `shadowAlphaTintedShadows` & `shadowParticleShadows`.
pub(crate) const SHADOW_ALPHA_PARTICLE: Site = Site {
    at: 0x5ad0a73,
    what: "alpha-tinted & particle shadows",
    bytes: &[
        0x8a, 0x8e, 0x50, 0x01, 0x00, 0x00, 0xe8, 0xf2, 0x4e, 0x53, 0xfa, 0x88, 0x05, 0xa1, 0xc3,
        0xa0, 0x02, 0x45, 0x31, 0xc9, 0x8a, 0x86, 0x59, 0x01, 0x00, 0x00, 0x88, 0x05, 0xa1, 0xc3,
        0xa0, 0x02,
    ],
};

/// +0x1c9bea0: volumetric/reflection map resolution setter (128px / 7 mips when `setg al` NOP'd).
pub(crate) const VOLUMETRIC_RES: Site = Site {
    at: 0x1c9bea0,
    what: "volumetric/reflection map resolution",
    bytes: &[
        0x31, 0xc0, 0x85, 0xc9, 0xb9, 0x80, 0x00, 0x00, 0x00, 0xc6, 0x05, 0xc4, 0x8b, 0x8b, 0x06,
        0x01, 0x0f, 0x9f, 0xc0, 0xc4, 0xe2, 0x79, 0xf7, 0xc9, 0x89, 0x05, 0x82, 0x57, 0x8b, 0x06,
        0x83, 0xc0, 0x07, 0x89, 0x0d, 0x61, 0x57, 0x8b, 0x06, 0x89, 0x05, 0x5f, 0x57, 0x8b, 0x06,
        0xc3,
    ],
};

/// +0x22436c7: `volumetricsRaymarchQuality` (`[rsi+0x194]`).
pub(crate) const VOL_RAYMARCH_CALL: Site = Site {
    at: 0x22436c7,
    what: "volumetrics raymarch quality",
    bytes: &[
        0x8b, 0x8e, 0x94, 0x01, 0x00, 0x00, 0xc5, 0xf8, 0x77, 0xe8, 0xcb, 0x44, 0xc9, 0x03,
    ],
};

/// +0x22436d5: `volumetricsLightingQuality` (`[rsi+0x190]`).
pub(crate) const VOL_LIGHT_CALL: Site = Site {
    at: 0x22436d5,
    what: "volumetrics lighting quality",
    bytes: &[
        0x8b, 0x8e, 0x90, 0x01, 0x00, 0x00, 0xe8, 0xd0, 0x44, 0xc9, 0x03,
    ],
};

/// +0x22436e9: `treeTessellationEnabled` (`[rsi+0x17c]`).
pub(crate) const TREE_TESS_CALL: Site = Site {
    at: 0x22436e9,
    what: "tree tessellation",
    bytes: &[
        0x8a, 0x8e, 0x7c, 0x01, 0x00, 0x00, 0xe8, 0x8c, 0x82, 0xc7, 0x03,
    ],
};

/// +0x22436ff: `treeQuality` primary (`[rsi+0x178]`).
pub(crate) const TREE_QUAL_1_CALL: Site = Site {
    at: 0x22436ff,
    what: "tree quality (primary)",
    bytes: &[
        0x8b, 0x8e, 0x78, 0x01, 0x00, 0x00, 0xe8, 0x66, 0x41, 0xc7, 0x03,
    ],
};

/// +0x2243715: `treeQuality` secondary (`[rsi+0x178]`).
pub(crate) const TREE_QUAL_2_CALL: Site = Site {
    at: 0x2243715,
    what: "tree quality (secondary)",
    bytes: &[
        0x8b, 0x8e, 0x78, 0x01, 0x00, 0x00, 0xe8, 0x70, 0x82, 0xc7, 0x03,
    ],
};

/// +0x224370a: foliage distance tier (`[rsi+0x180]`).
pub(crate) const FOLIAGE_LOD_TIER: Site = Site {
    at: 0x224370a,
    what: "foliage distance tier",
    bytes: &[
        0x8b, 0x8e, 0x80, 0x01, 0x00, 0x00, 0xe8, 0xbb, 0x41, 0xc7, 0x03,
    ],
};

/// +0x5579ce0: `GetDrawableLodDistances(this, out_lodDists, out_fadeWidths)`
/// 7-byte prologue (`push rsi; push rdi; push rbx; sub rsp, 0x20`).
///
/// Extends ONLY `out_lodDists[last_lod]` (the 3D→impostor transition cutoff)
/// for tree batches/models with active octahedral impostors, leaving
/// `out_lodDists[0..last_lod-1]` at `1.0x` so `+0xde1d20` (`[+0x2d2]`) stays in
/// exact lockstep with the 7 unscaled CPU LOD pickers (`+0x6dfe0`, `+0xb0760`).
pub(crate) const TREE_DRAWABLE_LOD_ENTRY: Site = Site {
    at: 0x5579ce0,
    what: "tree 3D last-LOD distance sync",
    bytes: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20],
};

/// +0x4e65350: `GetEntityLodDistances(this, out_vec4)` 6-byte prologue
/// (`push r14; push rsi; push rdi; push rbp; push rbx`).
///
/// Extends `out[0]` (`entityLodDist`) and `out[1]` (`out[0] + 20.0f`) in
/// lockstep with [`TREE_DRAWABLE_LOD_ENTRY`] and impostor near-cull so GPU
/// entity culling (`+0x35a4132` -> `CB[+0x58..+0x5c]`) and CPU batch culling
/// keep 3D trees alive past the scaled impostor near-cull distance.
pub(crate) const TREE_ENTITY_LOD_ENTRY: Site = Site {
    at: 0x4e65350,
    what: "tree 3D entity-LOD distance sync",
    bytes: &[0x41, 0x56, 0x56, 0x57, 0x55, 0x53],
};

/// +0xde1e1f: `fn_de1d20` (`CEntityBatch` occupancy-grid LOD mask update) store
/// `vmovss dword ptr [rsp+rax*4+0x60], xmm0` (6 bytes) that overwrites
/// `lodDists[last_lod]` returned by `GetDrawableLodDistances` (`+0x5579ce0`)
/// with `fn_5070530(...) + [r15+0x334]` (`+5.0f`), discarding our `+20.0f`
/// overlap margin before passing `lodDists` to `fn_5173f60` (`[batch+0x2d2]`).
pub(crate) const TREE_GRID_LOD_OVERWRITE: Site = Site {
    at: 0xde1e1f,
    what: "tree occupancy-grid last-LOD overlap",
    bytes: &[0xc5, 0xfa, 0x11, 0x44, 0x84, 0x60],
};

/// +0x4f43844: `type 0x06` `CEntityBatch` ctor zero-init of `[rsi+0x2d1]`.
pub(crate) const TREE_BATCH_06_CTOR_MASK1: Site = Site {
    at: 0x4f43844,
    what: "tree batch type 0x06 ctor mask[0]",
    bytes: &[0xc6, 0x86, 0xd1, 0x02, 0x00, 0x00, 0x00],
};

/// +0x4f43870: `type 0x06` `CEntityBatch` ctor zero-init of `[rsi+0x2d2]`.
/// Starting at `0x00` caused newly-streamed-in HD tree batches to fail
/// `fn_006dfe0`'s `[batch+0x2d2]` check for 1 frame until `fn_de1d20` ran,
/// allocating zero 3D GPU buffers on the exact frame impostors turned off.
/// Initializing to `0x0f` matches RAGE 9's own all-LODs sentinel (`0x0f0f` at
/// `+0x79a79` and `+0xde1f0b`); `fn_de1d20` refines it to the exact frustum
/// mask on the next tick.
pub(crate) const TREE_BATCH_06_CTOR_MASK2: Site = Site {
    at: 0x4f43870,
    what: "tree batch type 0x06 ctor mask[1]",
    bytes: &[0xc6, 0x86, 0xd2, 0x02, 0x00, 0x00, 0x00],
};

/// +0x118edc2: `type 0x1b` `CEntityBatch` ctor zero-init of `[rsi+0x2d1]`.
pub(crate) const TREE_BATCH_1B_CTOR_MASK1: Site = Site {
    at: 0x118edc2,
    what: "tree batch type 0x1b ctor mask[0]",
    bytes: &[0xc6, 0x86, 0xd1, 0x02, 0x00, 0x00, 0x00],
};

/// +0x118edfc: `type 0x1b` `CEntityBatch` ctor zero-init of `[rsi+0x2d2]`.
pub(crate) const TREE_BATCH_1B_CTOR_MASK2: Site = Site {
    at: 0x118edfc,
    what: "tree batch type 0x1b ctor mask[1]",
    bytes: &[0xc6, 0x86, 0xd2, 0x02, 0x00, 0x00, 0x00],
};

/// +0x2243738: `tessellation` & `deepsurfaceQuality` (`[rsi+0x80]`, `[rsi+0xb8]`).
pub(crate) const TESS_DEEPSURF_CALL: Site = Site {
    at: 0x2243738,
    what: "tessellation & deepsurface quality",
    bytes: &[
        0x8b, 0x8e, 0x80, 0x00, 0x00, 0x00, 0x8b, 0x96, 0xb8, 0x00, 0x00, 0x00, 0xe8, 0xb7, 0x42,
        0x3c, 0x00,
    ],
};

/// +0x2243767: subsystem iteration-count tier (`[rsi+0x60]`, `[rsi+0xd0]`) -> `+0x59d8fc0`.
pub(crate) const SUBSYSTEM_ITER_TIER: Site = Site {
    at: 0x2243767,
    what: "subsystem iteration-count tier",
    bytes: &[
        0x8b, 0x4e, 0x60, 0x8b, 0x96, 0xd0, 0x00, 0x00, 0x00, 0xe8, 0x4b, 0x58, 0x79, 0x03,
    ],
};

const WORLD_LOD_TABLE_RVA: usize = 0x7453e24;

/// +0x4fd06cb: squared world LOD0/LOD1/LOD2 distance multiplier.
pub(crate) const WORLD_LOD_DIST_SCALE: Site = Site {
    at: 0x4fd06cb,
    what: "world LOD distance scale",
    bytes: &[
        0xc5, 0xfa, 0x10, 0x0d, 0x51, 0x37, 0x48, 0x02, 0x48, 0x8b, 0x07, 0xc5, 0xf2, 0x59, 0xc9,
        0xc5, 0xf2, 0x59, 0xc8, 0xc5, 0xfa, 0x11, 0x08, 0xc5, 0xfa, 0x10, 0x0d, 0x3e, 0x37, 0x48,
        0x02, 0xc5, 0xf2, 0x59, 0xc9, 0xc5, 0xf2, 0x59, 0xc8, 0xc5, 0xfa, 0x11, 0x48, 0x04, 0xc5,
        0xfa, 0x10, 0x0d, 0x2d, 0x37, 0x48, 0x02, 0xc5, 0xf2, 0x59, 0xc9, 0xc5, 0xf2, 0x59, 0xc0,
        0xc5, 0xfa, 0x11, 0x40, 0x08,
    ],
};

/// `rel32` from the end of an instruction at image offset `next` to `to`.
fn rel(to: usize, next: usize) -> [u8; 4] {
    ((to as i64 - next as i64) as i32).to_le_bytes()
}

/// What goes at [`LOD_SCALE`] (16 bytes): `mov eax, scale ; mov
/// [+0xa15e200], eax ; vmovd xmm0, eax ; nop`, so the call after it is
/// handed the same value in `xmm0`.
pub(crate) fn lod_scale_code(scale: f32) -> Vec<u8> {
    let mut c = vec![0xb8];
    c.extend(scale.to_bits().to_le_bytes());
    c.extend([0x89, 0x05]);
    c.extend(rel(LOD_SCALE_GLOBAL, LOD_SCALE.at + c.len() + 4));
    c.extend([0xc5, 0xf9, 0x6e, 0xc0, 0x90]);
    c
}

/// `mov dword [rip+d], value` storing to `global` from an instruction at
/// `at`, padded with `nop` to `len` bytes.
fn store_code(at: usize, global: usize, value: f32, len: usize) -> Vec<u8> {
    let mut c = vec![0xc7, 0x05];
    // (The displacement counts from the end of the instruction, past its
    // four bytes of value.)
    c.extend(rel(global, at + c.len() + 8));
    c.extend(value.to_bits().to_le_bytes());
    c.resize(len, 0x90);
    c
}

/// What goes at [`SMALL_CULL`] (16 bytes): the threshold stored to its
/// global.
pub(crate) fn small_cull_code(threshold: f32) -> Vec<u8> {
    store_code(
        SMALL_CULL.at,
        SMALL_CULL_GLOBAL,
        threshold,
        SMALL_CULL.bytes.len(),
    )
}

/// What goes at [`VEHICLE_LOD_BIAS`] (13 bytes): the bias stored to the
/// global its setter writes, the setter not called.
pub(crate) fn vehicle_lod_bias_code(bias: f32) -> Vec<u8> {
    store_code(
        VEHICLE_LOD_BIAS.at,
        VEHICLE_LOD_BIAS_GLOBAL,
        bias,
        VEHICLE_LOD_BIAS.bytes.len(),
    )
}

/// Shared fast-path guard + fall-through `.orig` trampoline for tree LOD hooks.
///
/// Non-trees (`rcx == 0`, `[rcx+0x138]` not `0x06`/`0x1b`, `[rcx+0x320] == 0`,
/// or `[[rcx+0x320]+0x24] == 0`) fall straight into `.orig`, running `prologue`
/// and jumping to `resume_addr` with `rcx`, `rdx`, `r8`, `rsp`, and all
/// callee-saved registers untouched. Matching trees branch past `.orig` into
/// the caller-appended tree path. Returns `(code, orig_offset)`.
fn emit_tree_guard_and_orig(prologue: &[u8], resume_addr: usize) -> (Vec<u8>, usize) {
    let mut c = Vec::with_capacity(200);
    // test rcx, rcx ; jz .orig
    c.extend([0x48, 0x85, 0xc9]);
    let jz_null = c.len();
    c.extend([0x74, 0x00]);
    // movzx eax, byte ptr [rcx + 0x138]
    c.extend([0x0f, 0xb6, 0x81, 0x38, 0x01, 0x00, 0x00]);
    // cmp al, 0x06 ; je .check_arch
    c.extend([0x3c, 0x06]);
    let je_type = c.len();
    c.extend([0x74, 0x00]);
    // cmp al, 0x1b ; jne .orig
    c.extend([0x3c, 0x1b]);
    let jne_type = c.len();
    c.extend([0x75, 0x00]);
    let check_arch = c.len();
    c[je_type + 1] = (check_arch - (je_type + 2)) as u8;
    // mov rax, qword ptr [rcx + 0x320] ; test rax, rax ; jz .orig
    c.extend([0x48, 0x8b, 0x81, 0x20, 0x03, 0x00, 0x00]);
    c.extend([0x48, 0x85, 0xc0]);
    let jz_arch = c.len();
    c.extend([0x74, 0x00]);
    // cmp byte ptr [rax + 0x24], 0 ; jne .tree_path
    c.extend([0x80, 0x78, 0x24, 0x00]);
    let jne_tree = c.len();
    c.extend([0x75, 0x00]);
    // .orig: displaced prologue + jmp qword ptr [rip + 0] ; dq resume_addr
    let orig = c.len();
    for j in [jz_null, jne_type, jz_arch] {
        let disp = i8::try_from((orig as isize) - ((j + 2) as isize))
            .expect("tree guard branch fits in rel8");
        c[j + 1] = disp as u8;
    }
    c.extend(prologue);
    c.extend([0xff, 0x25, 0x00, 0x00, 0x00, 0x00]);
    c.extend((resume_addr as u64).to_le_bytes());
    let tree_path = c.len();
    let tree_disp = i8::try_from((tree_path as isize) - ((jne_tree + 2) as isize))
        .expect("tree path branch fits in rel8");
    c[jne_tree + 1] = tree_disp as u8;
    (c, orig)
}

/// Runtime addresses consumed by [`emit_impostor_floor`] and the tree LOD thunks.
#[derive(Clone, Copy)]
pub(crate) struct TreeLodAddrs {
    pub(crate) scale: usize,
    pub(crate) runtime_scale: usize,
    pub(crate) lod_scale0: usize,
    pub(crate) size_scale: usize,
    pub(crate) one: usize,
    pub(crate) twenty: usize,
}

fn patch_rel32(code: &mut [u8], disp_pos: usize, target: usize) {
    let disp = i32::try_from((target as isize) - ((disp_pos + 4) as isize))
        .expect("branch target fits in rel32");
    code[disp_pos..disp_pos + 4].copy_from_slice(&disp.to_le_bytes());
}

/// Appends the impostor-sync floor matching RAGE 9's `+0x5070530` + `+0x1a7930`:
/// when `scale > 1.0`, lifts `xmm0` to at least
/// `arch->nearDist * [runtime_scale] * max([lod_scale0], [lod_scale0+0x80])
///   * max(1.0, [rcx+0x328] * [size_scale]) + [rcx+0x334] + 20.0f`
/// so scaled tree batches (`[rcx+0x328] > 1.0`), zoomed LOD scales, and
/// driving-speed velocity hysteresis (`[+0x8d7a9c0]`) never leave a 1-frame
/// empty-sky gap between GPU impostor near-cull and GPU 3D draw activation.
fn emit_impostor_floor(c: &mut Vec<u8>, a: TreeLodAddrs) {
    // movabs r9, one ; vucomiss xmm1, dword ptr [r9] ; jbe rel32 .store
    c.extend([0x49, 0xb9]);
    c.extend((a.one as u64).to_le_bytes());
    c.extend([0xc4, 0xc1, 0x78, 0x2e, 0x09]);
    c.extend([0x0f, 0x86]);
    let jbe_store = c.len();
    c.extend([0, 0, 0, 0]);
    // mov r9, qword ptr [rcx + 0x320] ; vmovss xmm2, dword ptr [r9 + 0x58]
    c.extend([0x4c, 0x8b, 0x89, 0x20, 0x03, 0x00, 0x00]);
    c.extend([0xc4, 0xc1, 0x7a, 0x10, 0x51, 0x58]);
    // movabs r9, runtime_scale ; vmulss xmm2, xmm2, dword ptr [r9]
    c.extend([0x49, 0xb9]);
    c.extend((a.runtime_scale as u64).to_le_bytes());
    c.extend([0xc4, 0xc1, 0x6a, 0x59, 0x11]);
    // movabs r9, lod_scale0 ; vmovss xmm3, [r9] ; vmaxss xmm3, xmm3, [r9+0x80] ; vmulss xmm2, xmm2, xmm3
    c.extend([0x49, 0xb9]);
    c.extend((a.lod_scale0 as u64).to_le_bytes());
    c.extend([0xc4, 0xc1, 0x7a, 0x10, 0x19]);
    c.extend([0xc4, 0xc1, 0x62, 0x5f, 0x99, 0x80, 0x00, 0x00, 0x00]);
    c.extend([0xc5, 0xea, 0x59, 0xd3]);
    // vmovss xmm3, [rcx+0x328] ; movabs r9, size_scale ; vmulss xmm3, xmm3, [r9]
    c.extend([0xc5, 0xfa, 0x10, 0x99, 0x28, 0x03, 0x00, 0x00]);
    c.extend([0x49, 0xb9]);
    c.extend((a.size_scale as u64).to_le_bytes());
    c.extend([0xc4, 0xc1, 0x62, 0x59, 0x19]);
    // movabs r9, one ; vmaxss xmm3, xmm3, [r9] ; vmulss xmm2, xmm2, xmm3
    c.extend([0x49, 0xb9]);
    c.extend((a.one as u64).to_le_bytes());
    c.extend([0xc4, 0xc1, 0x62, 0x5f, 0x19]);
    c.extend([0xc5, 0xea, 0x59, 0xd3]);
    // vaddss xmm2, xmm2, [rcx+0x334] ; movabs r9, twenty ; vaddss xmm2, xmm2, [r9] ; vmaxss xmm0, xmm0, xmm2
    c.extend([0xc5, 0xea, 0x58, 0x91, 0x34, 0x03, 0x00, 0x00]);
    c.extend([0x49, 0xb9]);
    c.extend((a.twenty as u64).to_le_bytes());
    c.extend([0xc4, 0xc1, 0x6a, 0x58, 0x11]);
    c.extend([0xc5, 0xfa, 0x5f, 0xc2]);
    let store = c.len();
    patch_rel32(c, jbe_store, store);
}

/// Position-independent thunk jumped to from [`TREE_DRAWABLE_LOD_ENTRY`].
///
/// Leaves `out_lodDists[0..last_lod-1]` untouched at `1.0x`, and scales only
/// `out_lodDists[last_lod]` by `*(f32*)addrs.scale`, floored via
/// [`emit_impostor_floor`] when `scale > 1.0`.
pub(crate) fn tree_drawable_lod_thunk(addrs: TreeLodAddrs, resume_addr: usize) -> Vec<u8> {
    let (mut c, orig) = emit_tree_guard_and_orig(TREE_DRAWABLE_LOD_ENTRY.bytes, resume_addr);
    // sub rsp, 0x38 ; mov [rsp+0x20], rcx ; mov [rsp+0x28], rdx
    c.extend([0x48, 0x83, 0xec, 0x38]);
    c.extend([0x48, 0x89, 0x4c, 0x24, 0x20]);
    c.extend([0x48, 0x89, 0x54, 0x24, 0x28]);
    // call .orig
    let call_disp = ((orig as isize) - ((c.len() + 5) as isize)) as i32;
    c.push(0xe8);
    c.extend(call_disp.to_le_bytes());
    // cmp eax, 3 ; ja rel32 .done
    c.extend([0x83, 0xf8, 0x03, 0x0f, 0x87]);
    let ja_done = c.len();
    c.extend([0, 0, 0, 0]);
    // mov rcx, [rsp+0x20] ; mov rdx, [rsp+0x28]
    c.extend([0x48, 0x8b, 0x4c, 0x24, 0x20]);
    c.extend([0x48, 0x8b, 0x54, 0x24, 0x28]);
    // vmovss xmm0, [rdx+rax*4] ; skip unloaded/zero LOD slots (<= 0.0f or NaN)
    c.extend([0xc5, 0xfa, 0x10, 0x04, 0x82]);
    c.extend([0xc5, 0xe8, 0x57, 0xd2]); // vxorps xmm2, xmm2, xmm2
    c.extend([0xc5, 0xf8, 0x2e, 0xc2]); // vucomiss xmm0, xmm2
    c.extend([0x0f, 0x86]);
    let jbe_zero = c.len();
    c.extend([0, 0, 0, 0]);
    // movabs r8, scale ; vmovss xmm1, [r8] ; vmulss xmm0, xmm0, xmm1
    c.extend([0x49, 0xb8]);
    c.extend((addrs.scale as u64).to_le_bytes());
    c.extend([0xc4, 0xc1, 0x7a, 0x10, 0x08]);
    c.extend([0xc5, 0xfa, 0x59, 0xc1]);
    emit_impostor_floor(&mut c, addrs);
    // vmovss [rdx+rax*4], xmm0
    c.extend([0xc5, 0xfa, 0x11, 0x04, 0x82]);
    let done = c.len();
    patch_rel32(&mut c, ja_done, done);
    patch_rel32(&mut c, jbe_zero, done);
    // add rsp, 0x38 ; ret
    c.extend([0x48, 0x83, 0xc4, 0x38, 0xc3]);
    c
}

/// Position-independent thunk jumped to from [`TREE_ENTITY_LOD_ENTRY`].
///
/// Scales `out[0]` (`entityLodDist`) by `*(f32*)addrs.scale`, floored via
/// [`emit_impostor_floor`] when `scale > 1.0`, and updates
/// `out[1] = out[0] + *(f32*)addrs.twenty`.
pub(crate) fn tree_entity_lod_thunk(addrs: TreeLodAddrs, resume_addr: usize) -> Vec<u8> {
    let (mut c, orig) = emit_tree_guard_and_orig(TREE_ENTITY_LOD_ENTRY.bytes, resume_addr);
    // sub rsp, 0x38 ; mov [rsp+0x20], rcx
    c.extend([0x48, 0x83, 0xec, 0x38]);
    c.extend([0x48, 0x89, 0x4c, 0x24, 0x20]);
    // call .orig (returns rax = out_vec4)
    let call_disp = ((orig as isize) - ((c.len() + 5) as isize)) as i32;
    c.push(0xe8);
    c.extend(call_disp.to_le_bytes());
    // mov rcx, [rsp+0x20]
    c.extend([0x48, 0x8b, 0x4c, 0x24, 0x20]);
    // vmovss xmm0, [rax] ; skip zero/disabled entity LOD distances (<= 0.0f or NaN)
    c.extend([0xc5, 0xfa, 0x10, 0x00]);
    c.extend([0xc5, 0xe8, 0x57, 0xd2]); // vxorps xmm2, xmm2, xmm2
    c.extend([0xc5, 0xf8, 0x2e, 0xc2]); // vucomiss xmm0, xmm2
    c.extend([0x0f, 0x86]);
    let jbe_zero = c.len();
    c.extend([0, 0, 0, 0]);
    // movabs r8, scale ; vmovss xmm1, [r8] ; vmulss xmm0, xmm0, xmm1
    c.extend([0x49, 0xb8]);
    c.extend((addrs.scale as u64).to_le_bytes());
    c.extend([0xc4, 0xc1, 0x7a, 0x10, 0x08]);
    c.extend([0xc5, 0xfa, 0x59, 0xc1]);
    emit_impostor_floor(&mut c, addrs);
    // vmovss [rax], xmm0
    c.extend([0xc5, 0xfa, 0x11, 0x00]);
    // movabs r9, twenty ; vaddss xmm0, xmm0, [r9] ; vmovss [rax+4], xmm0
    c.extend([0x49, 0xb9]);
    c.extend((addrs.twenty as u64).to_le_bytes());
    c.extend([0xc4, 0xc1, 0x7a, 0x58, 0x01]);
    c.extend([0xc5, 0xfa, 0x11, 0x40, 0x04]);
    let done = c.len();
    patch_rel32(&mut c, jbe_zero, done);
    // vmovups xmm0, [rax] ; add rsp, 0x38 ; ret
    c.extend([0xc5, 0xf8, 0x10, 0x00]);
    c.extend([0x48, 0x83, 0xc4, 0x38, 0xc3]);
    c
}

/// Position-independent inline trampoline jumped to from
/// [`TREE_GRID_LOD_OVERWRITE`] (`+0xde1e1f`, 6 bytes).
///
/// `fn_de1d20` calls `fn_5070530` + `[r15+0x334]` (`+5.0f`) into `xmm0` and
/// stores it straight into `[rsp+rax*4+0x60]` (`lodDists[last_lod]`), wiping
/// out our `+20.0f` handoff overlap before passing `lodDists` to `fn_5173f60`
/// (which computes `[batch+0x2d2]`). This thunk adds `+20.0f` to `xmm0`, takes
/// `max(xmm0, [rsp+rax*4+0x60])`, stores back to `[rsp+rax*4+0x60]`, and jumps
/// to `resume_addr` (`+0xde1e25`) without touching any GPR, flag, or `xmm1`.
pub(crate) fn tree_grid_lod_thunk(resume_addr: usize) -> Vec<u8> {
    let mut c = Vec::with_capacity(38);
    // vaddss xmm0, xmm0, dword ptr [rip + 26]  (8 bytes; ends at offset 8, float at 34)
    c.extend([0xc5, 0xfa, 0x58, 0x05]);
    c.extend(26i32.to_le_bytes());
    // vmaxss xmm0, xmm0, dword ptr [rsp+rax*4+0x60]  (6 bytes; offset 8..14)
    c.extend([0xc5, 0xfa, 0x5f, 0x44, 0x84, 0x60]);
    // vmovss dword ptr [rsp+rax*4+0x60], xmm0        (6 bytes; offset 14..20)
    c.extend(TREE_GRID_LOD_OVERWRITE.bytes);
    // jmp qword ptr [rip + 0] ; dq resume_addr       (14 bytes; offset 20..34)
    c.extend([0xff, 0x25, 0x00, 0x00, 0x00, 0x00]);
    c.extend((resume_addr as u64).to_le_bytes());
    // k_twenty: dd 20.0f                             (4 bytes; offset 34..38)
    c.extend(20.0f32.to_le_bytes());
    c
}

/// Installs an entry jump at `site` to a fresh executable page holding `thunk`.
///
/// # Safety
/// `base..base+size` is mapped and no thread runs title code yet.
#[cfg(windows)]
unsafe fn install_entry_thunk(base: usize, size: usize, site: &Site, thunk: &[u8]) -> Patched {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READ, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let entry = base + site.at;
    let page = match crate::tls::near(entry, 0) {
        Ok(p) => p,
        Err(_) => return Patched::Failed("no executable page within rel32 reach"),
    };
    let Ok(disp) = i32::try_from(page as isize - (entry as isize + 5)) else {
        return Patched::Failed("thunk page out of rel32 reach");
    };
    // SAFETY: `page` is a fresh writable 4096-byte allocation of ours.
    unsafe {
        std::ptr::copy_nonoverlapping(thunk.as_ptr(), page, thunk.len());
        let mut old = 0;
        if VirtualProtect(page as *const _, 4096, PAGE_EXECUTE_READ, &mut old) == 0 {
            return Patched::Failed("VirtualProtect(tree lod thunk) failed");
        }
        FlushInstructionCache(GetCurrentProcess(), page as *const _, thunk.len());
    }
    let mut jump = vec![0xe9];
    jump.extend(disp.to_le_bytes());
    jump.resize(site.bytes.len(), 0x90);
    // SAFETY: the caller's promise.
    unsafe { crate::resolution::write(base, size, site, &jump) }
}

/// Installs [`TREE_DRAWABLE_LOD_ENTRY`], [`TREE_ENTITY_LOD_ENTRY`],
/// [`TREE_GRID_LOD_OVERWRITE`], and the `0x0f0f` cold-start masks on
/// `type 0x06`/`0x1b` batch ctors together after checking all bytes and
/// `.rdata` float constants match build 1.0.2.1.
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and no thread runs its
/// code yet.
#[cfg(windows)]
unsafe fn install_tree_lod_sync(base: usize, size: usize) -> Patched {
    // Check all sites and `.rdata` constants up front so we never apply half a set.
    let ctor_sites = [
        &TREE_BATCH_06_CTOR_MASK1,
        &TREE_BATCH_06_CTOR_MASK2,
        &TREE_BATCH_1B_CTOR_MASK1,
        &TREE_BATCH_1B_CTOR_MASK2,
    ];
    for site in [
        &TREE_DRAWABLE_LOD_ENTRY,
        &TREE_ENTITY_LOD_ENTRY,
        &TREE_GRID_LOD_OVERWRITE,
    ]
    .into_iter()
    .chain(ctor_sites)
    {
        // SAFETY: the caller's promise.
        let found = unsafe { crate::resolution::matches(base, size, site) };
        if found != Patched::Done {
            return found;
        }
    }
    for (rva, expected) in [
        (TREE_SIZE_SCALE_GLOBAL, 1.0f32),
        (RDATA_ONE_F32, 1.0f32),
        (RDATA_TWENTY_F32, 20.0f32),
    ] {
        if rva.checked_add(4).is_none_or(|end| end > size) {
            return Patched::Failed("tree LOD constant outside image");
        }
        // SAFETY: checked inside mapped image.
        let bits = unsafe { ((base + rva) as *const u32).read_unaligned() };
        if bits != expected.to_bits() {
            return Patched::Differs;
        }
    }
    if TREE_LOD_SCALE_0_GLOBAL
        .checked_add(0x84)
        .is_none_or(|end| end > size)
    {
        return Patched::Failed("tree LOD scale slot outside image");
    }
    let addrs = TreeLodAddrs {
        scale: base + TREE_DIST_SCALE_GLOBAL,
        runtime_scale: base + TREE_RUNTIME_DIST_SCALE_GLOBAL,
        lod_scale0: base + TREE_LOD_SCALE_0_GLOBAL,
        size_scale: base + TREE_SIZE_SCALE_GLOBAL,
        one: base + RDATA_ONE_F32,
        twenty: base + RDATA_TWENTY_F32,
    };

    let drawable_thunk = tree_drawable_lod_thunk(
        addrs,
        base + TREE_DRAWABLE_LOD_ENTRY.at + TREE_DRAWABLE_LOD_ENTRY.bytes.len(),
    );
    // SAFETY: the caller's promise.
    let done = unsafe {
        install_entry_thunk(base, size, &TREE_DRAWABLE_LOD_ENTRY, &drawable_thunk)
    };
    if done != Patched::Done {
        return done;
    }

    let entity_thunk = tree_entity_lod_thunk(
        addrs,
        base + TREE_ENTITY_LOD_ENTRY.at + TREE_ENTITY_LOD_ENTRY.bytes.len(),
    );
    // SAFETY: the caller's promise.
    let done = unsafe { install_entry_thunk(base, size, &TREE_ENTITY_LOD_ENTRY, &entity_thunk) };
    if done != Patched::Done {
        return done;
    }

    let grid_thunk = tree_grid_lod_thunk(
        base + TREE_GRID_LOD_OVERWRITE.at + TREE_GRID_LOD_OVERWRITE.bytes.len(),
    );
    // SAFETY: the caller's promise.
    let done = unsafe { install_entry_thunk(base, size, &TREE_GRID_LOD_OVERWRITE, &grid_thunk) };
    if done != Patched::Done {
        return done;
    }

    for site in ctor_sites {
        let mut init_all = site.bytes.to_vec();
        *init_all.last_mut().expect("ctor mask imm8") = 0x0f;
        // SAFETY: the caller's promise.
        let done = unsafe { crate::resolution::write(base, size, site, &init_all) };
        if done != Patched::Done {
            return done;
        }
    }
    Patched::Done
}

/// A number in `range`; unset, empty, `0` or `off` is `None` (the title's
/// own value), as is anything else (said why).
fn asked(var: &str, range: std::ops::RangeInclusive<f32>) -> Option<f32> {
    let spec = std::env::var(var).ok()?;
    let value = parse(&spec, range.clone());
    if value.is_none() && !is_off(&spec) {
        eprintln!(
            "VIctory: {var}={spec}: expected {} to {}, or 0/off for the title's own",
            range.start(),
            range.end()
        );
    }
    value
}

fn is_off(spec: &str) -> bool {
    let s = spec.trim();
    s.is_empty() || s == "0" || s.eq_ignore_ascii_case("off")
}

pub(crate) fn parse(spec: &str, range: std::ops::RangeInclusive<f32>) -> Option<f32> {
    if is_off(spec) {
        return None;
    }
    spec.trim()
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && *v != 0.0 && range.contains(v))
}

/// `VICTORY_LOD_SCALE=<s>`, 0.05 to 1.0 (Hydra's preset: 0.35, then 0.25).
pub(crate) fn asked_lod_scale() -> Option<f32> {
    asked("VICTORY_LOD_SCALE", 0.05..=1.0)
}

/// `VICTORY_SMALL_CULL=<t>`, 0.25 to 128 (the title's own 1.0; Hydra's
/// preset: 2.5, then 3.5).
pub(crate) fn asked_small_cull() -> Option<f32> {
    asked("VICTORY_SMALL_CULL", 0.25..=128.0)
}

/// `VICTORY_VEHICLE_LOD_BIAS=<b>`, -2 to 4 (the title's own 0.0; Hydra's
/// preset: 0.5, then 1.5).
pub(crate) fn asked_vehicle_lod_bias() -> Option<f32> {
    asked("VICTORY_VEHICLE_LOD_BIAS", -2.0..=4.0)
}

/// `VICTORY_TREE_DIST_SCALE=<s>`, 0.25 to 4.0: direct multiplier for the tree
/// 3D↔octahedral-impostor switch distance (`+0x68bd138`; stock Series X med is
/// `1.0`, high `1.5`, ultra `2.0`). Scales both the 3D tree far cutoff and
/// impostor near cutoff in lockstep.
pub(crate) fn asked_tree_dist_scale() -> Option<f32> {
    asked("VICTORY_TREE_DIST_SCALE", 0.25..=4.0)
}

pub(crate) fn parse_tier(spec: &str, off_is_low: bool) -> Option<u32> {
    match spec.trim().to_ascii_lowercase().as_str() {
        "0" | "low" => Some(0),
        "off" if off_is_low => Some(0),
        "1" | "med" | "medium" => Some(1),
        "2" | "high" => Some(2),
        "3" | "ultra" => Some(3),
        _ => None,
    }
}

/// Resolves a tree/foliage tier override: explicit `0..=3`/`low|med|high|ultra`
/// wins, `"title"` leaves the title's own setting untouched, and unset/empty
/// defaults to Ultra (`3`) on Xbox Series X (keeping stock on Series S).
pub(crate) fn resolve_tree_foliage_tier(
    spec: Option<&str>,
    off_is_low: bool,
    series_s: bool,
) -> Option<u32> {
    match spec.map(str::trim) {
        Some(s) if s.eq_ignore_ascii_case("title") => None,
        Some(s) if !s.is_empty() => parse_tier(s, off_is_low),
        _ if series_s => None,
        _ => Some(3),
    }
}

pub(crate) fn parse_tree_tess(spec: &str) -> Option<bool> {
    match spec.trim().to_ascii_lowercase().as_str() {
        "0" | "off" | "false" => Some(false),
        "1" | "on" | "true" => Some(true),
        _ => None,
    }
}

/// Keeps `held` (globals by their offsets, and their values) at those values:
/// looked at twice a second, put back if the title stored another, and said
/// the first times.
#[cfg(windows)]
fn hold(base: usize, held: Vec<(usize, f32)>) {
    let spawned = std::thread::Builder::new()
        .name("victory-lod".into())
        .spawn(move || {
            let mut said = 0;
            loop {
                std::thread::sleep(std::time::Duration::from_millis(500));
                for &(offset, value) in &held {
                    let at = (base + offset) as *mut u32;
                    // SAFETY: an aligned global in the data of the title's
                    // image, which stays mapped; the title reads and writes
                    // it with plain 32-bit loads and stores as well.
                    let was = f32::from_bits(unsafe { at.read_volatile() });
                    if was == value {
                        continue;
                    }
                    // SAFETY: as above.
                    unsafe { at.write_volatile(value.to_bits()) };
                    if said < 16 {
                        said += 1;
                        tracing::info!(
                            global = format_args!("{offset:#x}"),
                            was,
                            now = value,
                            "detail: put back to what was asked"
                        );
                    }
                }
            }
        });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "detail: no thread to keep the values asked for");
    }
}

/// What a switch asks: the place, its code, its value for the log, and the
/// globals kept at their values.
#[cfg(windows)]
type Asked = (&'static Site, Vec<u8>, String, Vec<(usize, f32)>);

/// Applies what the switches ask for, and keeps it so ([`hold`]); a line
/// each in the log and on standard output.
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and no thread runs its
/// code yet.
#[cfg(windows)]
pub unsafe fn apply_asked(base: usize, size: usize, series_s: bool) {
    let mut asked: Vec<Asked> = Vec::new();
    let mut held_extra: Vec<(usize, f32)> = Vec::new();
    if let Some(s) = asked_lod_scale() {
        let metres = s.clamp(0.0, 1.0) * 950.0 + 50.0;
        asked.push((
            &LOD_SCALE,
            lod_scale_code(s),
            format!("{s} ({metres:.0} m)"),
            vec![(LOD_SCALE_GLOBAL, s), (LOD_METRES_GLOBAL, metres)],
        ));
    }
    if let Some(t) = asked_small_cull() {
        asked.push((
            &SMALL_CULL,
            small_cull_code(t),
            format!("{t}"),
            vec![(SMALL_CULL_GLOBAL, t)],
        ));
    }
    if let Some(b) = asked_vehicle_lod_bias() {
        asked.push((
            &VEHICLE_LOD_BIAS,
            vehicle_lod_bias_code(b),
            format!("{b}"),
            vec![(VEHICLE_LOD_BIAS_GLOBAL, b)],
        ));
    }
    if let Ok(spec) = std::env::var("VICTORY_LOW_SHADOWS") {
        let s = spec.trim().to_ascii_lowercase();
        let mut code = SHADOW_RES.bytes.to_vec();
        let label = match s.as_str() {
            "512" | "micro" => {
                code[7..12].copy_from_slice(&[0xbe, 0x00, 0x02, 0x00, 0x00]);
                code[12..19].copy_from_slice(&[0xba, 0x01, 0x00, 0x00, 0x00, 0xeb, 0x0b]);
                Some("512px")
            }
            "768" => {
                code[7..12].copy_from_slice(&[0xbe, 0x00, 0x03, 0x00, 0x00]);
                code[12..19].copy_from_slice(&[0xba, 0x01, 0x00, 0x00, 0x00, 0xeb, 0x0b]);
                Some("768px")
            }
            "2" | "1024" | "ultra" => {
                code[12..19].copy_from_slice(&[0xba, 0x01, 0x00, 0x00, 0x00, 0xeb, 0x0b]);
                Some("1024px")
            }
            "1" | "1280" | "low" => {
                code[12..19].copy_from_slice(&[0xba, 0x01, 0x00, 0x00, 0x00, 0x89, 0xd0]);
                Some("1280px")
            }
            "1536" | "med" => {
                code[12..19].copy_from_slice(&[0xba, 0x00, 0x00, 0x00, 0x00, 0x89, 0xd0]);
                Some("1536px")
            }
            "2048" | "high" => {
                code[12..19].copy_from_slice(&[0xba, 0x02, 0x00, 0x00, 0x00, 0x89, 0xd0]);
                Some("2048px")
            }
            _ => None,
        };
        if let Some(label) = label {
            asked.push((&SHADOW_RES, code, label.to_owned(), Vec::new()));
        }
    }
    if let Some(cascades) = std::env::var("VICTORY_SHADOW_CASCADES")
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&c| (1..=3).contains(&c))
    {
        let mut code = SHADOW_CASCADE_COUNT.bytes.to_vec();
        code[6..10].copy_from_slice(&cascades.to_le_bytes());
        asked.push((
            &SHADOW_CASCADE_COUNT,
            code,
            format!("{cascades}"),
            Vec::new(),
        ));
    }
    if std::env::var("VICTORY_SHADOW_DIST").ok().is_some_and(|s| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "0" | "low" | "min" | "off"
        )
    }) {
        let zero_xmm0 = vec![0xc5, 0xf8, 0x57, 0xc0, 0x90, 0x90, 0x90, 0x90];
        asked.push((
            &SHADOW_DIST_EXT,
            zero_xmm0.clone(),
            "min".into(),
            Vec::new(),
        ));
        asked.push((&SHADOW_DIST_CASCADES, zero_xmm0, "min".into(), Vec::new()));
    }
    let ecx_imm = |site: &Site, tier: u32| -> Vec<u8> {
        let mut c = site.bytes.to_vec();
        c[0] = 0xb9;
        c[1..5].copy_from_slice(&tier.to_le_bytes());
        c[5] = 0x90;
        c
    };
    if std::env::var("VICTORY_GRASS_SHADOWS")
        .ok()
        .is_some_and(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "0" | "off" | "low" | "false"
            )
        })
    {
        asked.push((
            &SHADOW_GRASS_CALL,
            ecx_imm(&SHADOW_GRASS_CALL, 0),
            "off".into(),
            Vec::new(),
        ));
    }
    if std::env::var("VICTORY_SHADOW_EXTRAS")
        .ok()
        .is_some_and(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "0" | "off" | "false"
            )
        })
    {
        let mut code = SHADOW_ALPHA_PARTICLE.bytes.to_vec();
        code[0..6].copy_from_slice(&[0xb1, 0x00, 0x90, 0x90, 0x90, 0x90]);
        code[20..26].copy_from_slice(&[0xb0, 0x00, 0x90, 0x90, 0x90, 0x90]);
        asked.push((&SHADOW_ALPHA_PARTICLE, code, "off".into(), Vec::new()));
    }
    if std::env::var("VICTORY_LOW_VOLUMETRIC")
        .ok()
        .is_some_and(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "1" | "on" | "low" | "128"
            )
        })
    {
        let mut code = VOLUMETRIC_RES.bytes.to_vec();
        code[16..19].copy_from_slice(&[0x90, 0x90, 0x90]);
        asked.push((&VOLUMETRIC_RES, code, "128px/7mips".into(), Vec::new()));
    }
    if let Some(tier) = std::env::var("VICTORY_VOLUMETRIC_QUALITY")
        .ok()
        .and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
            "0" | "low" => Some(0u32),
            "1" | "med" => Some(1),
            "2" | "high" => Some(2),
            "3" | "ultra" => Some(3),
            _ => None,
        })
    {
        asked.push((
            &VOL_RAYMARCH_CALL,
            ecx_imm(&VOL_RAYMARCH_CALL, tier),
            format!("{tier}"),
            Vec::new(),
        ));
        asked.push((
            &VOL_LIGHT_CALL,
            ecx_imm(&VOL_LIGHT_CALL, tier),
            format!("{tier}"),
            Vec::new(),
        ));
    }
    if let Some(enabled) = std::env::var("VICTORY_TREE_TESS")
        .ok()
        .and_then(|s| parse_tree_tess(&s))
    {
        let mut code = TREE_TESS_CALL.bytes.to_vec();
        code[0..6].copy_from_slice(&[0xb1, u8::from(enabled), 0x90, 0x90, 0x90, 0x90]);
        asked.push((
            &TREE_TESS_CALL,
            code,
            if enabled { "on" } else { "off" }.into(),
            Vec::new(),
        ));
    }
    let tree_dist_override = asked_tree_dist_scale();
    let tree_quality_env = std::env::var("VICTORY_TREE_QUALITY").ok();
    if let Some(tier) = resolve_tree_foliage_tier(tree_quality_env.as_deref(), false, series_s) {
        let t = tier as usize;
        let dist_scale = tree_dist_override.unwrap_or(TREE_DIST_SCALE_TABLE[t]);
        asked.push((
            &TREE_QUAL_1_CALL,
            ecx_imm(&TREE_QUAL_1_CALL, tier),
            format!("{tier}"),
            vec![
                (TREE_DIST_SCALE_GLOBAL, dist_scale),
                (TREE_PASS_LOD_SCALE_GLOBAL, TREE_PASS_LOD_SCALE_TABLE[t]),
                (TREE_IMPOSTER_MIN_GLOBAL, TREE_IMPOSTER_MIN_TABLE[t]),
            ],
        ));
        asked.push((
            &TREE_QUAL_2_CALL,
            ecx_imm(&TREE_QUAL_2_CALL, tier),
            format!("{tier}"),
            vec![(TREE_CB_QUALITY_GLOBAL, TREE_CB_QUALITY_TABLE[t])],
        ));
    } else if let Some(scale) = tree_dist_override {
        // Verify build 1.0.2.1 layout before holding the tree distance scale global.
        let end = TREE_QUAL_1_CALL.at + TREE_QUAL_1_CALL.bytes.len();
        let matches_build = end <= size && {
            // SAFETY: `base..base+size` is the mapped title image.
            let there = unsafe {
                std::slice::from_raw_parts(
                    (base + TREE_QUAL_1_CALL.at) as *const u8,
                    TREE_QUAL_1_CALL.bytes.len(),
                )
            };
            there == TREE_QUAL_1_CALL.bytes
        };
        if matches_build {
            tracing::info!(
                global = format_args!("{TREE_DIST_SCALE_GLOBAL:#x}"),
                value = scale,
                "detail: holding tree 3D/impostor distance scale"
            );
            println!("detail: tree distance scale ({scale}) at title+{TREE_DIST_SCALE_GLOBAL:#x}: Held");
            held_extra.push((TREE_DIST_SCALE_GLOBAL, scale));
        } else {
            tracing::warn!(
                site = format_args!("{:#x}", TREE_QUAL_1_CALL.at),
                "detail: tree distance scale not applied, build bytes differ"
            );
        }
    }
    let foliage_tier_env = std::env::var("VICTORY_FOLIAGE_TIER").ok();
    if let Some(tier) = resolve_tree_foliage_tier(foliage_tier_env.as_deref(), true, series_s) {
        let t = tier as usize;
        asked.push((
            &FOLIAGE_LOD_TIER,
            ecx_imm(&FOLIAGE_LOD_TIER, tier),
            format!("{tier}"),
            vec![
                (FOLIAGE_IMPOSTER_BIAS0_GLOBAL, FOLIAGE_IMPOSTER_BIAS0_TABLE[t]),
                (FOLIAGE_IMPOSTER_BIAS1_GLOBAL, FOLIAGE_IMPOSTER_BIAS1_TABLE[t]),
            ],
        ));
    }
    if std::env::var("VICTORY_TESS_LOW").ok().is_some_and(|s| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "on" | "low" | "true"
        )
    }) {
        let mut code = TESS_DEEPSURF_CALL.bytes.to_vec();
        code[0..6].copy_from_slice(&[0xb9, 0x00, 0x00, 0x00, 0x00, 0x90]);
        code[6..12].copy_from_slice(&[0xba, 0x00, 0x00, 0x00, 0x00, 0x90]);
        asked.push((&TESS_DEEPSURF_CALL, code, "low".into(), Vec::new()));
    }
    if std::env::var("VICTORY_ITER_TIER")
        .ok()
        .is_some_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "0" | "low" | "off"))
    {
        let mut code = SUBSYSTEM_ITER_TIER.bytes.to_vec();
        code[0..9].copy_from_slice(&[0x31, 0xc9, 0x31, 0xd2, 0x90, 0x90, 0x90, 0x90, 0x90]);
        asked.push((&SUBSYSTEM_ITER_TIER, code, "0".into(), Vec::new()));
    }
    if let Some(scale) = std::env::var("VICTORY_WORLD_DIST_SCALE")
        .ok()
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|s| s.is_finite() && (0.05..=1.0).contains(s))
    {
        let table_disp =
            (WORLD_LOD_TABLE_RVA as i64 - (WORLD_LOD_DIST_SCALE.at + 26) as i64) as i32;
        let scale_sq = scale * scale;
        let mut code = Vec::with_capacity(WORLD_LOD_DIST_SCALE.bytes.len());
        code.push(0xb8);
        code.extend_from_slice(&scale_sq.to_bits().to_le_bytes());
        code.extend_from_slice(&[0xc5, 0xf9, 0x6e, 0xc8]);
        code.extend_from_slice(&[0xc5, 0xfa, 0x59, 0xc1]);
        code.extend_from_slice(&[0xc5, 0xf8, 0xc6, 0xc0, 0x00]);
        code.extend_from_slice(&[0xc5, 0xf8, 0x10, 0x0d]);
        code.extend_from_slice(&table_disp.to_le_bytes());
        code.extend_from_slice(&[0xc5, 0xf0, 0x59, 0xc9]);
        code.extend_from_slice(&[0xc5, 0xf0, 0x59, 0xc8]);
        code.extend_from_slice(&[0x48, 0x8b, 0x07]);
        code.extend_from_slice(&[0xc5, 0xf8, 0x13, 0x08]);
        code.extend_from_slice(&[0xc4, 0xe3, 0x79, 0x17, 0x48, 0x08, 0x02]);
        code.resize(WORLD_LOD_DIST_SCALE.bytes.len(), 0x90);
        asked.push((
            &WORLD_LOD_DIST_SCALE,
            code,
            format!("{scale:.2}"),
            Vec::new(),
        ));
    }
    let mut held = held_extra;
    for (site, code, value, globals) in asked {
        // SAFETY: the caller's promise.
        let done = unsafe { crate::resolution::write(base, size, site, &code) };
        let offset = format!("{:#x}", site.at);
        match done {
            Patched::Done => {
                tracing::info!(site = %offset, what = site.what, value, "detail: patched")
            }
            Patched::Differs => {
                tracing::warn!(site = %offset, what = site.what, "detail: not patched, the title's bytes there are not the ones expected (another build?)")
            }
            Patched::Failed(why) => {
                tracing::warn!(site = %offset, what = site.what, why, "detail: not patched")
            }
        }
        println!(
            "detail: {} ({value}) at title+{offset}: {done:?}",
            site.what
        );
        // (Only in the build whose code writes these globals.)
        if done == Patched::Done {
            held.extend(globals);
        }
    }
    if let Some((_, scale)) = held
        .iter()
        .find(|&&(g, v)| g == TREE_DIST_SCALE_GLOBAL && (v - 1.0).abs() > 1e-4)
        .copied()
    {
        // SAFETY: the caller's promise.
        let done = unsafe { install_tree_lod_sync(base, size) };
        let sites = format!(
            "{:#x}+{:#x}+{:#x}",
            TREE_DRAWABLE_LOD_ENTRY.at, TREE_ENTITY_LOD_ENTRY.at, TREE_GRID_LOD_OVERWRITE.at
        );
        match done {
            Patched::Done => {
                tracing::info!(
                    sites = %sites,
                    scale,
                    "detail: patched tree 3D far-LOD, entity-LOD, occupancy-grid & ctor sync"
                );
            }
            Patched::Differs => {
                tracing::warn!(
                    sites = %sites,
                    "detail: tree 3D LOD sync not patched, bytes differ; keeping tree distance scale at 1.0 to avoid impostor gap"
                );
                for (g, v) in &mut held {
                    if *g == TREE_DIST_SCALE_GLOBAL {
                        *v = 1.0;
                    }
                }
            }
            Patched::Failed(why) => {
                tracing::warn!(
                    sites = %sites,
                    why,
                    "detail: tree 3D LOD sync not patched; keeping tree distance scale at 1.0 to avoid impostor gap"
                );
                for (g, v) in &mut held {
                    if *g == TREE_DIST_SCALE_GLOBAL {
                        *v = 1.0;
                    }
                }
            }
        }
        println!("detail: tree 3D far-LOD sync ({scale}x) at title+{sites}: {done:?}");
    }
    if !held.is_empty() {
        hold(base, held);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where the `rel32` ending at `end` of `code` placed at `at` points.
    fn target(at: usize, code: &[u8], end: usize) -> usize {
        (at as i64
            + end as i64
            + i64::from(i32::from_le_bytes(code[end - 4..end].try_into().unwrap())))
            as usize
    }

    #[test]
    fn the_places_are_the_titles_reads_of_its_settings() {
        // Each stores (or calls) where the module says.
        assert_eq!(target(LOD_SCALE.at, LOD_SCALE.bytes, 16), LOD_SCALE_GLOBAL);
        assert_eq!(
            target(SMALL_CULL.at, SMALL_CULL.bytes, 16),
            SMALL_CULL_GLOBAL
        );
        assert_eq!(
            target(VEHICLE_LOD_BIAS.at, VEHICLE_LOD_BIAS.bytes, 13),
            VEHICLE_LOD_BIAS_SETTER
        );
        // Inside ApplySettings, after the output size block `crate::resolution` changes.
        let output_end = crate::resolution::OUTPUT.at + crate::resolution::OUTPUT.bytes.len();
        assert!(
            [LOD_SCALE.at, SMALL_CULL.at, VEHICLE_LOD_BIAS.at]
                .iter()
                .all(|&at| at >= output_end)
        );
    }

    #[test]
    fn the_codes_store_the_value_where_the_title_did() {
        let lod = lod_scale_code(0.35);
        assert_eq!(lod.len(), LOD_SCALE.bytes.len());
        assert_eq!(lod[0], 0xb8);
        assert_eq!(
            f32::from_bits(u32::from_le_bytes(lod[1..5].try_into().unwrap())),
            0.35
        );
        assert_eq!(lod[5..7], [0x89, 0x05]);
        assert_eq!(target(LOD_SCALE.at, &lod, 11), LOD_SCALE_GLOBAL);
        assert_eq!(
            lod[11..],
            [0xc5, 0xf9, 0x6e, 0xc0, 0x90],
            "vmovd xmm0, eax ; nop"
        );

        for (site, global, code) in [
            (&SMALL_CULL, SMALL_CULL_GLOBAL, small_cull_code(2.5)),
            (
                &VEHICLE_LOD_BIAS,
                VEHICLE_LOD_BIAS_GLOBAL,
                vehicle_lod_bias_code(-0.5),
            ),
        ] {
            assert_eq!(code.len(), site.bytes.len());
            assert_eq!(code[..2], [0xc7, 0x05], "mov dword [rip+d], imm32");
            // The displacement counts from the end of the 10-byte instruction.
            let disp = i32::from_le_bytes(code[2..6].try_into().unwrap());
            assert_eq!((site.at as i64 + 10 + i64::from(disp)) as usize, global);
            assert!(code[10..].iter().all(|&b| b == 0x90));
        }
        assert_eq!(
            f32::from_bits(u32::from_le_bytes(
                small_cull_code(2.5)[6..10].try_into().unwrap()
            )),
            2.5
        );
        assert_eq!(
            f32::from_bits(u32::from_le_bytes(
                vehicle_lod_bias_code(-0.5)[6..10].try_into().unwrap()
            )),
            -0.5
        );
    }

    #[test]
    fn switches_parse() {
        assert_eq!(parse("0.35", 0.05..=1.0), Some(0.35));
        assert_eq!(parse(" 1 ", 0.05..=1.0), Some(1.0));
        assert_eq!(parse("0", 0.05..=1.0), None);
        assert_eq!(parse("off", 0.05..=1.0), None);
        assert_eq!(parse("", 0.05..=1.0), None);
        assert_eq!(parse("1.5", 0.05..=1.0), None);
        assert_eq!(parse("0.01", 0.05..=1.0), None);
        assert_eq!(parse("nan", 0.05..=1.0), None);
        assert_eq!(parse("-0.5", -2.0..=4.0), Some(-0.5));
        assert_eq!(parse("3.5", 0.25..=16.0), Some(3.5));
        assert_eq!(parse("2.5", 0.25..=4.0), Some(2.5));
        assert_eq!(parse("4.5", 0.25..=4.0), None);
    }

    #[test]
    fn tree_and_foliage_tiers_parse() {
        assert_eq!(parse_tier("0", false), Some(0));
        assert_eq!(parse_tier("low", false), Some(0));
        assert_eq!(parse_tier("off", false), None);
        assert_eq!(parse_tier("off", true), Some(0));
        assert_eq!(parse_tier("1", false), Some(1));
        assert_eq!(parse_tier("med", false), Some(1));
        assert_eq!(parse_tier("medium", true), Some(1));
        assert_eq!(parse_tier("2", true), Some(2));
        assert_eq!(parse_tier("high", true), Some(2));
        assert_eq!(parse_tier("3", true), Some(3));
        assert_eq!(parse_tier("ULTRA", true), Some(3));
        assert_eq!(parse_tier("4", true), None);

        assert_eq!(parse_tree_tess("0"), Some(false));
        assert_eq!(parse_tree_tess("off"), Some(false));
        assert_eq!(parse_tree_tess("1"), Some(true));
        assert_eq!(parse_tree_tess("ON"), Some(true));
        assert_eq!(parse_tree_tess("maybe"), None);

        // Series X defaults to Ultra (3); Series S and explicit `title` keep stock.
        assert_eq!(resolve_tree_foliage_tier(None, false, false), Some(3));
        assert_eq!(resolve_tree_foliage_tier(Some(""), true, false), Some(3));
        assert_eq!(resolve_tree_foliage_tier(None, false, true), None);
        assert_eq!(resolve_tree_foliage_tier(Some("title"), false, false), None);
        assert_eq!(resolve_tree_foliage_tier(Some("1"), false, false), Some(1));
        assert_eq!(resolve_tree_foliage_tier(Some("2"), false, true), Some(2));
        assert_eq!(resolve_tree_foliage_tier(Some("off"), true, false), Some(0));
    }

    #[test]
    fn tree_and_foliage_call_targets_match_rage9_setters() {
        assert_eq!(target(TREE_TESS_CALL.at, TREE_TESS_CALL.bytes, 11), 0x5ebb980);
        assert_eq!(target(TREE_QUAL_1_CALL.at, TREE_QUAL_1_CALL.bytes, 11), 0x5eb7870);
        assert_eq!(target(FOLIAGE_LOD_TIER.at, FOLIAGE_LOD_TIER.bytes, 11), 0x5eb78d0);
        assert_eq!(target(TREE_QUAL_2_CALL.at, TREE_QUAL_2_CALL.bytes, 11), 0x5ebb990);
        assert_eq!(TREE_DIST_SCALE_TABLE, [1.0, 1.0, 1.5, 2.0]);
        assert_eq!(FOLIAGE_IMPOSTER_BIAS0_TABLE, [0.0, 0.0, -1.0, -1.0]);
        assert_eq!(FOLIAGE_IMPOSTER_BIAS1_TABLE, [1.0, 1.0, 1.0, 0.0]);
    }

    #[test]
    fn tree_lod_sync_thunks_encode_expected_targets() {
        let addrs = TreeLodAddrs {
            scale: 0x1_468b_d138usize,
            runtime_scale: 0x1_4767_6738usize,
            lod_scale0: 0x1_4a15_e100usize,
            size_scale: 0x1_468b_d190usize,
            one: 0x1_45fc_6ed8usize,
            twenty: 0x1_4615_9ce0usize,
        };

        let d_resume = 0x1_4557_9ce7usize;
        let d_thunk = tree_drawable_lod_thunk(addrs, d_resume);
        assert_eq!(d_thunk.len(), 291);
        assert_eq!(&d_thunk[0x26..0x2d], TREE_DRAWABLE_LOD_ENTRY.bytes);
        assert_eq!(
            &d_thunk[0x2d..0x33],
            &[0xff, 0x25, 0x00, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            u64::from_le_bytes(d_thunk[0x33..0x3b].try_into().unwrap()),
            d_resume as u64
        );

        let e_resume = 0x1_44e6_5356usize;
        let e_thunk = tree_entity_lod_thunk(addrs, e_resume);
        assert_eq!(e_thunk.len(), 293);
        assert_eq!(&e_thunk[0x26..0x2c], TREE_ENTITY_LOD_ENTRY.bytes);
        assert_eq!(
            &e_thunk[0x2c..0x32],
            &[0xff, 0x25, 0x00, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            u64::from_le_bytes(e_thunk[0x32..0x3a].try_into().unwrap()),
            e_resume as u64
        );

        let g_resume = 0x1_40de_1e25usize;
        let g_thunk = tree_grid_lod_thunk(g_resume);
        assert_eq!(g_thunk.len(), 38);
        assert_eq!(&g_thunk[14..20], TREE_GRID_LOD_OVERWRITE.bytes);
        assert_eq!(&g_thunk[20..26], &[0xff, 0x25, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(
            u64::from_le_bytes(g_thunk[26..34].try_into().unwrap()),
            g_resume as u64
        );
        assert_eq!(
            f32::from_le_bytes(g_thunk[34..38].try_into().unwrap()),
            20.0f32
        );
    }

    #[cfg(windows)]
    #[test]
    fn tree_grid_lod_thunk_preserves_overlap_without_clobbering_live_regs() {
        use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
        use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READ, VirtualProtect};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        let anchor = 0u32;
        let page = crate::tls::near(&anchor as *const _ as usize, 0).unwrap();
        let base_addr = page as usize;
        let harness_off = 0x000usize;
        let thunk_off = 0x100usize;

        // Harness `extern "C" fn(xmm0=impostor_plus_5, xmm1=guard_f32, r8=existing_slot_bits, r9=slot_idx) -> f32`:
        let mut harness = Vec::new();
        // sub rsp, 0x88
        harness.extend([0x48, 0x81, 0xec, 0x88, 0x00, 0x00, 0x00]);
        // mov eax, r9d ; mov [rsp+rax*4+0x60], r8d
        harness.extend([0x44, 0x89, 0xc8]);
        harness.extend([0x44, 0x89, 0x44, 0x84, 0x60]);
        // jmp rel32 thunk_off
        let jmp_pos = harness.len();
        harness.push(0xe9);
        let disp = (thunk_off as isize - (jmp_pos + 5) as isize) as i32;
        harness.extend(disp.to_le_bytes());
        let resume_addr = base_addr + harness_off + harness.len();
        // Resume: vmovss xmm0, [rsp+r9*4+0x60] ; vaddss xmm0, xmm0, xmm1 ; add rsp, 0x88 ; ret
        harness.extend([0xc4, 0xa1, 0x7a, 0x10, 0x44, 0x8c, 0x60]);
        harness.extend([0xc5, 0xfa, 0x58, 0xc1]);
        harness.extend([0x48, 0x81, 0xc4, 0x88, 0x00, 0x00, 0x00]);
        harness.push(0xc3);

        let thunk = tree_grid_lod_thunk(resume_addr);
        // SAFETY: fresh 4096-byte allocation.
        unsafe {
            std::ptr::copy_nonoverlapping(harness.as_ptr(), page.add(harness_off), harness.len());
            std::ptr::copy_nonoverlapping(thunk.as_ptr(), page.add(thunk_off), thunk.len());
            let mut old = 0;
            assert_ne!(
                VirtualProtect(page as *const _, 4096, PAGE_EXECUTE_READ, &mut old),
                0
            );
            FlushInstructionCache(GetCurrentProcess(), page as *const _, 0x200);
        }

        // SAFETY: executable Win64 harness above.
        let run: extern "C" fn(f32, f32, u32, u32) -> f32 =
            unsafe { std::mem::transmute(base_addr + harness_off) };

        // Case 1: existing lodDists[2] (110.0) > impostor_plus_5 + 20 (75.0 + 20.0 = 95.0)
        assert_eq!(run(75.0, 0.25, 110.0f32.to_bits(), 2), 110.25);
        // Case 2: existing lodDists[2] (48.0) < impostor_plus_5 + 20 (75.0 + 20.0 = 95.0)
        assert_eq!(run(75.0, 0.25, 48.0f32.to_bits(), 2), 95.25);
    }

    #[cfg(windows)]
    #[test]
    fn tree_lod_sync_thunks_scale_only_far_lod_for_impostor_trees() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
        use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READ, VirtualProtect};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        let scale = AtomicU32::new(2.0f32.to_bits());
        let runtime_scale = AtomicU32::new(2.0f32.to_bits());
        let mut lod_scale_buf = Box::new([0u8; 0x84]);
        let size_scale = 1.0f32;
        let one = 1.0f32;
        let twenty = 20.0f32;
        // SAFETY: initialize both double-buffered g_lodScale slots to 1.0f.
        unsafe {
            std::ptr::write_volatile(lod_scale_buf.as_mut_ptr() as *mut f32, 1.0);
            std::ptr::write_volatile(lod_scale_buf.as_mut_ptr().add(0x80) as *mut f32, 1.0);
        }

        // Mock `GetDrawableLodDistances(rcx, rdx=out_lods, r8=out_fades) -> eax = 2`:
        // writes [12.0, 32.0, 48.0, 0.0] into [rdx], checks 16-byte stack alignment
        // via `vmovaps [rsp], xmm6`, and returns last_lod_idx = 2.
        let mut mock_drawable = TREE_DRAWABLE_LOD_ENTRY.bytes.to_vec();
        mock_drawable.extend([
            0xc5, 0xf8, 0x29, 0x34, 0x24, // vmovaps [rsp], xmm6
            0xc7, 0x02, 0x00, 0x00, 0x40, 0x41, // mov dword [rdx+0], 12.0f
            0xc7, 0x42, 0x04, 0x00, 0x00, 0x00, 0x42, // mov dword [rdx+4], 32.0f
            0xc7, 0x42, 0x08, 0x00, 0x00, 0x40, 0x42, // mov dword [rdx+8], 48.0f
            0xc7, 0x42, 0x0c, 0x00, 0x00, 0x00, 0x00, // mov dword [rdx+12], 0.0f
            0xb8, 0x02, 0x00, 0x00, 0x00, // mov eax, 2
            0x48, 0x83, 0xc4, 0x20, // add rsp, 0x20
            0x5b, 0x5f, 0x5e, 0xc3, // pop rbx; pop rdi; pop rsi; ret
        ]);

        // Mock `GetEntityLodDistances(rcx, rdx=out_vec4) -> rax = rdx`:
        // writes [48.0, 68.0, 1.0, 1.0] into [rdx], checks 16-byte stack alignment
        // via `sub rsp, 0x50; vmovaps [rsp+0x20], xmm6`, and returns rdx in rax.
        let mut mock_entity = TREE_ENTITY_LOD_ENTRY.bytes.to_vec();
        mock_entity.extend([
            0x48, 0x83, 0xec, 0x50, // sub rsp, 0x50
            0xc5, 0xf8, 0x29, 0x74, 0x24, 0x20, // vmovaps [rsp+0x20], xmm6
            0xc7, 0x02, 0x00, 0x00, 0x40, 0x42, // mov dword [rdx+0], 48.0f
            0xc7, 0x42, 0x04, 0x00, 0x00, 0x88, 0x42, // mov dword [rdx+4], 68.0f
            0xc7, 0x42, 0x08, 0x00, 0x00, 0x80, 0x3f, // mov dword [rdx+8], 1.0f
            0xc7, 0x42, 0x0c, 0x00, 0x00, 0x80, 0x3f, // mov dword [rdx+12], 1.0f
            0x48, 0x89, 0xd0, // mov rax, rdx
            0x48, 0x83, 0xc4, 0x50, // add rsp, 0x50
            0x5b, 0x5d, 0x5f, 0x5e, 0x41, 0x5e, 0xc3, // pop rbx..r14; ret
        ]);

        let addrs = TreeLodAddrs {
            scale: &scale as *const AtomicU32 as usize,
            runtime_scale: &runtime_scale as *const AtomicU32 as usize,
            lod_scale0: lod_scale_buf.as_ptr() as usize,
            size_scale: &size_scale as *const f32 as usize,
            one: &one as *const f32 as usize,
            twenty: &twenty as *const f32 as usize,
        };

        let page = crate::tls::near(addrs.scale, 0).unwrap();
        let base_addr = page as usize;
        let d_mock_off = 0x000usize;
        let e_mock_off = 0x100usize;
        let d_thunk_off = 0x200usize;
        let e_thunk_off = 0x400usize;

        let d_thunk = tree_drawable_lod_thunk(
            addrs,
            base_addr + d_mock_off + TREE_DRAWABLE_LOD_ENTRY.bytes.len(),
        );
        let e_thunk = tree_entity_lod_thunk(
            addrs,
            base_addr + e_mock_off + TREE_ENTITY_LOD_ENTRY.bytes.len(),
        );

        // SAFETY: `page` is a fresh 4096-byte writable allocation of ours.
        unsafe {
            std::ptr::copy_nonoverlapping(mock_drawable.as_ptr(), page.add(d_mock_off), mock_drawable.len());
            std::ptr::copy_nonoverlapping(mock_entity.as_ptr(), page.add(e_mock_off), mock_entity.len());
            std::ptr::copy_nonoverlapping(d_thunk.as_ptr(), page.add(d_thunk_off), d_thunk.len());
            std::ptr::copy_nonoverlapping(e_thunk.as_ptr(), page.add(e_thunk_off), e_thunk.len());
            let mut old = 0;
            assert_ne!(
                VirtualProtect(page as *const _, 4096, PAGE_EXECUTE_READ, &mut old),
                0
            );
            FlushInstructionCache(GetCurrentProcess(), page as *const _, 0x600);
        }

        // SAFETY: executable Win64 thunks emitted above.
        let hooked_drawable: extern "C" fn(*const u8, *mut [f32; 4], *mut [f32; 4]) -> u32 =
            unsafe { std::mem::transmute(base_addr + d_thunk_off) };
        let hooked_entity: extern "C" fn(*const u8, *mut [f32; 4]) -> *mut [f32; 4] =
            unsafe { std::mem::transmute(base_addr + e_thunk_off) };

        let mut model = Box::new([0u8; 0x340]);
        let mut arch = Box::new([0u8; 0x60]);
        let mut lods = [0.0f32; 4];
        let mut fades = [0.0f32; 4];
        let mut ent = [0.0f32; 4];

        // Non-tree (type 0x01) -> untouched [12, 32, 48, 0] and [48, 68, 1, 1].
        // SAFETY: volatile writes prevent dead-store elimination across FFI thunk.
        unsafe {
            std::ptr::write_volatile(&mut arch[0x24], 1);
            std::ptr::write_volatile(arch.as_mut_ptr().add(0x58) as *mut f32, 35.0);
            std::ptr::write_volatile(&mut model[0x138], 0x01);
            std::ptr::write_volatile(
                model.as_mut_ptr().add(0x320) as *mut u64,
                arch.as_ptr() as usize as u64,
            );
            std::ptr::write_volatile(model.as_mut_ptr().add(0x328) as *mut f32, 1.0);
            std::ptr::write_volatile(model.as_mut_ptr().add(0x334) as *mut f32, 10.0);
        }
        assert_eq!(hooked_drawable(model.as_ptr(), &mut lods, &mut fades), 2);
        assert_eq!(lods, [12.0, 32.0, 48.0, 0.0]);
        assert_eq!(hooked_entity(model.as_ptr(), &mut ent), &mut ent as *mut _);
        assert_eq!(ent, [48.0, 68.0, 1.0, 1.0]);

        // Tree type 0x06 with active octahedral impostor at 2.0x (maxScale = 1.0):
        // LOD0 (12) & LOD1 (32) stay 1.0x; floor 35*2*1*1 + 10 + 20 = 100 > 48*2 = 96.
        unsafe { std::ptr::write_volatile(&mut model[0x138], 0x06) };
        assert_eq!(hooked_drawable(model.as_ptr(), &mut lods, &mut fades), 2);
        assert_eq!(lods, [12.0, 32.0, 100.0, 0.0]);
        assert_eq!(hooked_entity(model.as_ptr(), &mut ent), &mut ent as *mut _);
        assert_eq!(ent, [100.0, 120.0, 1.0, 1.0]);

        // Tree type 0x1b with scaled instances ([+0x328] = 1.5) and zoomed g_lodScale
        // in buffer 1 ([+0xa15e180] = 1.25): floor = 35*2*1.25*1.5 + 10 + 20 = 161.25.
        unsafe {
            std::ptr::write_volatile(&mut model[0x138], 0x1b);
            std::ptr::write_volatile(model.as_mut_ptr().add(0x328) as *mut f32, 1.5);
            std::ptr::write_volatile(lod_scale_buf.as_mut_ptr().add(0x80) as *mut f32, 1.25);
        }
        assert_eq!(hooked_drawable(model.as_ptr(), &mut lods, &mut fades), 2);
        assert_eq!(lods, [12.0, 32.0, 161.25, 0.0]);
        assert_eq!(hooked_entity(model.as_ptr(), &mut ent), &mut ent as *mut _);
        assert_eq!(ent, [161.25, 181.25, 1.0, 1.0]);

        // Tree with scale < 1.0 (0.5x): no floor applied, scales down to 24 (and 44).
        scale.store(0.5f32.to_bits(), Ordering::Relaxed);
        assert_eq!(hooked_drawable(model.as_ptr(), &mut lods, &mut fades), 2);
        assert_eq!(lods, [12.0, 32.0, 24.0, 0.0]);
        assert_eq!(hooked_entity(model.as_ptr(), &mut ent), &mut ent as *mut _);
        assert_eq!(ent, [24.0, 44.0, 1.0, 1.0]);

        // Tree with arch[+0x24] == 0 -> completely untouched.
        scale.store(2.0f32.to_bits(), Ordering::Relaxed);
        unsafe { std::ptr::write_volatile(&mut arch[0x24], 0) };
        assert_eq!(hooked_drawable(model.as_ptr(), &mut lods, &mut fades), 2);
        assert_eq!(lods, [12.0, 32.0, 48.0, 0.0]);
        assert_eq!(hooked_entity(model.as_ptr(), &mut ent), &mut ent as *mut _);
        assert_eq!(ent, [48.0, 68.0, 1.0, 1.0]);
    }
}

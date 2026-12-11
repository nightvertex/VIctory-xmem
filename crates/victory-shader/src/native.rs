//! Native GFX10 programs that the console compiler stores in a `DXIL` part.
//!
//! An `XDAT` index after the program header lists blobs stored around the
//! bitcode; one or more of them hold native programs, zlib-packed (a vertex
//! shader can carry two: compiled for use with and without a geometry
//! shader). Layout as observed in shipped titles (index offsets are relative
//! to the part data):
//!
//! ```text
//! +0x18 "XDAT"  u32 entry count, u32 (0x24 seen), then per entry:
//!               u32 kind, u32 offset, u32 size
//! kind 0x0d     "XBCH" u32 version (3), u64 packed size, u64 unpacked size,
//!               zlib stream
//! unpacked      "FSSM" u32 version (0x101), u64 payload size, payload
//! payload +0x00 u64 graphics slot count (6)
//!         +0x08 u64 record offsets: LS HS ES GS VS PS (0x08..0x30),
//!               mesh 0x48, compute 0x60; unused ones are 0xDEADBEEF_DEADBEEF
//! record  +0x00 u64 code offset, +0x08 u64 code size (payload-relative),
//!         +0x14 u32 flags: bit 5 wave32 (else wave64)
//!         +0x28 u64 root layout table, +0x30 u64 used-resource table
//!               (payload-relative), +0x38 u32 and +0x3c u32 their counts
//!         +0x50 u32 bits 0-9 VGPRs used, bits 20-27 SGPRs used
//! layout  20 B: u32 root type, u32 table offset (dwords), u32 user SGPRs,
//!               u32 base register, u8 first user-data dword, u8 root slot,
//!               u16 0
//! used    20 B: u8 resource type, u8 root type, u16 0, u32 table offset
//!               (dwords), u32 lower bound, u32 stride, u8 descriptor
//!               dwords, u8 first user-data dword, u8 root slot, u8 0
//! ```
//!
//! Stage data follows the record; offsets from its end (E = record + 0x54):
//!
//! ```text
//! PS  E+0x24  32 inputs of 8 B: u8 usage, u8 signature row, u8 channel
//!             mask, u8 attribute (v_interp `attr`), u8 default, u8 second
//!             row (of a packed pair), u8 parameter slot, u8 flags (bit 0
//!             flat, 1 linear, 3 fp16, 4 fp16 packed); E+0x124 u32 count
//!     E+0x134 u32 SPI_PS_INPUT_ADDR, E+0x138 u32 DB_SHADER_CONTROL
//!     E+0x148 u32 export patch size (dwords), E+0x14c 8 patches, one per
//!             MRT: u32 code offset (dwords, -1 none), then the export code
//!             for each color format in 10 slots of 10 dwords (ZERO, 32_R,
//!             32_GR, 32_AR, FP16, UNORM16, SNORM16, UINT16, SINT16, 32_ABGR)
//! VS  E+0x24  32 inputs of 5 B: u8 usage, u8 row, u8 channel mask, u8 VGPR
//!             of channel 0 (channel k in VGPR + k), u8 highest channel;
//!             E+0xc4 u32 count
//!     E+0xc8  32 outputs of 6 B: u8 usage, u8 row, u8 parameter (`exp
//!             param<n>`), u8 row again, u8 slot, u8 flags (bit 0 fp16,
//!             bit 1 two fp16 values per dword); E+0x188 u32 count
//! CS  E+0x24  u32 COMPUTE_PGM_RSRC2, E+0x28 u32 x3 thread-group size
//! MS  E+0xc8  outputs as VS, E+0x188 count; the param byte's bit 7 marks a
//!             per-primitive output (`PSG1` row); the 3 bytes more are the
//!             second row of a packed pair, a slot, flags (bit 0 fp16, bit 1
//!             two fp16 elements packed)
//!     E+0x18c u32 SPI_VS_OUT_CONFIG, SPI_SHADER_POS_FORMAT,
//!             PA_CL_VS_OUT_CNTL, VGT_STRMOUT_CONFIG, SPI_SHADER_PGM_RSRC2_GS,
//!             VGT_GS_OUT_PRIM_TYPE, VGT_GS_INSTANCE_CNT, SPI_SHADER_IDX_FORMAT
//!     E+0x448 u16 thread-group size in lanes, u16 maximum vertices,
//!             u16 maximum primitives, u8 user SGPRs, u8 output topology
//!             (2 triangles); code follows at E+0x45c
//! record +0x4c u32 LDS bytes (`lds_byte_size`; mesh programs read it here)
//! ```
//!
//! Rows are registers of the container's signature parts (`ISG1`, `OSG1`).
//! Merged stages keep their stage data in another layout (not read).
//!
//! Kind 0x0c holds the same `FSSM` blob unpacked.
//! Other kinds seen: 0x07 program header + bitcode (or a stub when stripped),
//! 0x0a `xbop` (compiler options), 0x0e a table not decoded yet, 0x10 and
//! 0x12 16-byte blobs (0x10 is the shader hash).
//! Unknown versions are rejected so a format change shows up as an error.

use crate::ShaderError::{self, Malformed};
use crate::dxbc::{u32_at, u64_at};

const XDAT_OFFSET: usize = 0x18;
const MAX_XDAT_ENTRIES: usize = 64;
const KIND_NATIVE: u32 = 0x0d;
/// The same `FSSM` blob stored as is, without the `XBCH` wrapper (the
/// executable's own debug-text shaders carry it so).
const KIND_NATIVE_RAW: u32 = 0x0c;
const XBCH_VERSION: u32 = 3;
const XBCH_HEADER: usize = 0x18;
const FSSM_VERSION: u32 = 0x101;
const FSSM_HEADER: usize = 0x10;
const GRAPHICS_SLOT_COUNT: u64 = 6;
/// Where each stage's record offset sits in the FSSM payload.
const SLOTS: [(HwStage, usize); 8] = [
    (HwStage::Ls, 0x08),
    (HwStage::Hs, 0x10),
    (HwStage::Es, 0x18),
    (HwStage::Gs, 0x20),
    (HwStage::Vs, 0x28),
    (HwStage::Ps, 0x30),
    (HwStage::Ms, 0x48),
    (HwStage::Cs, 0x60),
];
const ABSENT: u64 = 0xDEAD_BEEF_DEAD_BEEF;
const RECORD_SIZE: u64 = 0x54;
const RECORD_FLAGS: usize = 0x14;
const FLAG_WAVE32: u32 = 1 << 5;
const RECORD_REGS: usize = 0x50;
const RECORD_LAYOUT: usize = 0x28;
const RECORD_USED: usize = 0x30;
const RECORD_COUNTS: usize = 0x38;
const ENTRY_SIZE: u64 = 20;
const MAX_SEMANTICS: u32 = 32;
const PS_INPUTS: usize = 0x24;
const PS_INPUT_COUNT: usize = 0x124;
const PS_INPUT_ADDR: usize = 0x134;
const PS_DB_SHADER_CONTROL: usize = 0x138;
const PS_PATCH_SIZE: usize = 0x148;
const PS_PATCHES: usize = 0x14c;
const PATCH_SLOT_DWORDS: usize = 10;
/// The variant that exports every channel as a raw 32-bit value.
const PATCH_FULL: usize = 9;
const PATCH_BYTES: usize = 4 + 10 * PATCH_SLOT_DWORDS * 4;
const MRTS: usize = 8;
const VS_INPUTS: usize = 0x24;
const VS_INPUT_COUNT: usize = 0xc4;
const VS_OUTPUTS: usize = 0xc8;
const VS_OUTPUT_COUNT: usize = 0x188;
const CS_RSRC2: usize = 0x24;
const CS_THREADS: usize = 0x28;
const RECORD_LDS: usize = 0x4c;
const MS_CLIP_CNTL: usize = 0x194;
const MS_INFO: usize = 0x448;
const FSPX_VERSION: u32 = 1;
const FSPX_HEADER: usize = 0x10;
const FSPX_PACKET: u32 = 0;
const FSPX_CODE: u32 = 6;
const FSPX_METADATA: u32 = 7;
const PACKET_THREADS: usize = 0x0c;
const PACKET_FLAGS: usize = 0x12;
const PACKET_WAVE32: u16 = 1 << 4;
const PACKET_RSRC1: usize = 0x14;
const PACKET_RSRC2: usize = 0x18;
const FSPX_RECORDS: usize = 0x18;
const FSPX_RECORD: usize = 32;
/// Unpacked blobs are a few KiB; refuse to allocate for absurd sizes.
const MAX_UNPACKED: u64 = 16 << 20;

/// Hardware shader stage a native program runs as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HwStage {
    Ls,
    Hs,
    Es,
    Gs,
    Vs,
    Ps,
    /// Mesh shader.
    Ms,
    Cs,
}

impl HwStage {
    /// The SGPR holding user-data dword `index`: merged stages (and mesh
    /// shaders, which run as one) have 8 system SGPRs first.
    pub(crate) fn user_sgpr(self, index: u8) -> u8 {
        match self {
            HwStage::Ls | HwStage::Hs | HwStage::Es | HwStage::Gs | HwStage::Ms => index + 8,
            HwStage::Vs | HwStage::Ps | HwStage::Cs => index,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeProgram {
    pub stage: HwStage,
    /// Runs as 64 lanes per wave (else 32); sizes lane masks.
    pub wave64: bool,
    /// VGPRs the program uses (v0 up to this), the bound of indexed access.
    pub vgprs: u16,
    /// Where the root signature's parameters arrive (user SGPRs).
    pub layout: Vec<RootParam>,
    /// The descriptors the program reads, by root parameter.
    pub used: Vec<UsedResource>,
    pub io: StageIo,
    /// GFX10 machine code, as stored.
    pub code: Vec<u8>,
}

impl NativeProgram {
    /// The code with each render target's export patched for its full
    /// 32-bit format, so exports carry the shader's values unconverted (as
    /// the console does at pipeline creation for that format).
    pub(crate) fn patched_code(&self) -> Vec<u8> {
        let mut code = self.code.clone();
        crate::emit::by_hash::replace_code(&mut code);
        if let StageIo::Ps { patches, .. } = &self.io {
            for p in patches {
                let at = p.offset as usize * 4;
                for (i, word) in p.code.iter().enumerate() {
                    code[at + 4 * i..at + 4 * i + 4].copy_from_slice(&word.to_le_bytes());
                }
            }
        }
        code
    }
}

/// What a semantic is, as the stage data names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Usage {
    Generic,
    ClipDistance,
    Other(u8),
}

impl Usage {
    fn from_raw(raw: u8) -> Self {
        match raw {
            6 => Usage::Generic,
            7 => Usage::ClipDistance,
            n => Usage::Other(n),
        }
    }
}

/// A pixel shader input: what `v_interp` of attribute `attr` reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PsInput {
    pub usage: Usage,
    /// Register in the input signature.
    pub row: u8,
    pub mask: u8,
    pub attr: u8,
    pub flat: bool,
    pub fp16: bool,
    /// Two 16-bit values per dword ([`VsOutput::pack2`]); `row2` is the
    /// second element's register.
    pub pack2: bool,
    pub row2: u8,
}

/// A vertex attribute the fetch shader loads: channel k into VGPR `vgpr + k`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VsInput {
    pub usage: Usage,
    pub row: u8,
    pub mask: u8,
    pub vgpr: u8,
}

/// What `exp param<param>` of a vertex shader writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VsOutput {
    pub usage: Usage,
    /// Register in the output signature.
    pub row: u8,
    pub param: u8,
    /// 16-bit values, one per dword (low half) unless `pack2`: then two per
    /// dword, channel c of this row in dword c / 2 (odd channels in the
    /// high half), then a second 16-bit row from the next whole dword (the
    /// next 16-bit row of the signature no entry names).
    pub fp16: bool,
    pub pack2: bool,
}

/// The export code of one render target for its full 32-bit format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportPatch {
    pub mrt: u8,
    /// Where it goes in the code, in dwords.
    pub offset: u32,
    pub code: Vec<u32>,
}

/// Inputs and outputs, for the stages whose stage data is read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum StageIo {
    #[default]
    None,
    Vs {
        inputs: Vec<VsInput>,
        outputs: Vec<VsOutput>,
    },
    Ps {
        inputs: Vec<PsInput>,
        /// `SPI_PS_INPUT_ADDR`: which system values arrive in VGPRs.
        input_addr: u32,
        /// `DB_SHADER_CONTROL`: depth export, kill.
        db_shader_control: u32,
        /// `PA_SC_MODE_CNTL_1.PS_ITER_SAMPLE`: pipeline forces per-sample shading.
        per_sample: bool,
        patches: Vec<ExportPatch>,
        /// The export formats, where the stage data carries them (0x1c8 descriptions); `None`
        /// for FSSM stage data, which does not.
        formats: Option<ExportFormats>,
    },
    Cs(ComputeIo),
    Ms(MeshIo),
}

/// A pixel shader's export formats, as its registers give them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportFormats {
    /// `SPI_SHADER_COL_FORMAT`: 4 bits a colour target (0 none; 1 to 3 and 9 32-bit, exported
    /// plain; 4 FP16, 5 UNORM16, 6 SNORM16, 7 UINT16, 8 SINT16, exported compressed).
    pub col: u32,
    /// `SPI_SHADER_Z_FORMAT`: the depth export's format (0 none).
    pub z: u32,
    /// The target slot each colour export writes, by its `exp mrt<k>` (`None`: no export k):
    /// the j-th export (the j-th non-zero nibble of `col`) to the j-th slot `CB_SHADER_MASK` sets.
    /// Export k at slot k except in a pipeline that compacts its exports (221 of the second
    /// dump; still refused at rebuild until the lowering writes export k to its slot).
    pub slots: [Option<u8>; 8],
}

/// [`ExportFormats::slots`] from `SPI_SHADER_COL_FORMAT` and `CB_SHADER_MASK`.
pub fn export_slots(col: u32, mask: u32) -> [Option<u8>; 8] {
    let mut slots = [None; 8];
    let mut free = (0..8u8).filter(|k| mask >> (4 * k) & 0xf != 0);
    for k in 0..8 {
        if col >> (4 * k) & 0xf != 0 {
            slots[k] = free.next();
        }
    }
    slots
}

/// A mesh program's outputs and limits. It runs as one hardware NGG stage:
/// lane n of the group (`threads` lanes) exports vertex n (`exp pos`,
/// `exp param`) and primitive n (`exp prim`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshIo {
    /// `exp param<n>` targets; `param` bit 7 set: a per-primitive output,
    /// `row` then a row of the primitive signature (`PSG1`).
    pub outputs: Vec<VsOutput>,
    /// `PA_CL_VS_OUT_CNTL`: which clip and cull distances `pos1+` carry.
    pub clip_cntl: u32,
    /// Thread-group size in lanes (the HLSL group rounded up to waves).
    pub threads: u32,
    pub max_vertices: u32,
    pub max_primitives: u32,
    /// 1 lines, 2 triangles.
    pub topology: u8,
    pub lds_bytes: u32,
}

/// A compute program's dispatch settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComputeIo {
    /// `COMPUTE_PGM_RSRC2`: user SGPRs, which system SGPRs and VGPRs
    /// follow them, LDS size.
    pub rsrc2: u32,
    /// Thread-group size (`numthreads`).
    pub threads: [u32; 3],
}

impl ComputeIo {
    /// User SGPRs before the system ones.
    pub(crate) fn user_sgprs(&self) -> u8 {
        (self.rsrc2 >> 1 & 0x1F) as u8
    }

    /// The SGPR of each enabled thread-group id component, in order after
    /// the user SGPRs, then the thread-group info SGPR if enabled.
    pub(crate) fn system_sgprs(&self) -> ([Option<u8>; 3], Option<u8>) {
        let mut next = self.user_sgprs();
        let mut take = |bit: u32| {
            (self.rsrc2 >> bit & 1 != 0).then(|| {
                next += 1;
                next - 1
            })
        };
        let ids = [take(7), take(8), take(9)];
        (ids, take(10))
    }

    /// SGPRs the hardware initializes: the user SGPRs, the enabled system
    /// ones, then the scratch wave offset when scratch is enabled (bit 0).
    /// The ones above hold whatever the previous wave left.
    pub(crate) fn initialized_sgprs(&self) -> u8 {
        let (ids, info) = self.system_sgprs();
        let end = ids.into_iter().chain([info]).flatten().map(|s| s + 1).max();
        end.unwrap_or(0).max(self.user_sgprs()) + (self.rsrc2 & 1) as u8
    }

    /// Thread id components in v0, v1, v2 (1 to 3).
    pub(crate) fn thread_id_vgprs(&self) -> u8 {
        (self.rsrc2 >> 11 & 3) as u8 + 1
    }

    /// LDS bytes per thread group (512-byte granules).
    pub(crate) fn lds_bytes(&self) -> u32 {
        (self.rsrc2 >> 15 & 0x1FF) * 512
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RootType {
    Constants,
    /// A 64-bit buffer address.
    Descriptor,
    /// The 32-bit heap address of a descriptor table range.
    Table,
    /// A sampler the root signature fixes.
    ImmediateSampler,
    /// The 32-bit address of the CBV/SRV/UAV heap (SM 6.6 dynamic resources).
    ResourceHeap,
    /// The 32-bit address of the sampler heap.
    SamplerHeap,
    /// Ours (P.4, device method 0x1c8): the table of the vertex buffers bound at draw time. A
    /// 0x1c8 vertex shader takes it as a 64-bit pointer in s[0:1] ([`RootParam::user_data`] 0,
    /// two SGPRs), masks its high half to 8 bits (`s_bfe_u32 sH, s1, 0x80000`) and reads it with
    /// scalar loads at constant byte offsets: entry k, at 16 k, is vertex buffer slot k's
    /// 4-dword buffer descriptor (base, stride, record count, format), which the code then uses
    /// as the resource of `buffer_load` / `tbuffer_load_format ... idxen` at the vertex's index.
    /// Slots may be sparse (one VS reads 0, 2, 3 and 8). On the host (agreed on #24): slot k is a
    /// raw buffer view `t<k>` in [`VERTEX_TABLE_SPACE`], the title's vertex buffer k's whole bound
    /// range, and [`VERTEX_TABLE_CONSTANTS`] dwords at `b0` of that space hold per slot its stride
    /// (dword 2k) and its `SizeInBytes` (dword 2k + 1), 0 where nothing is bound. A load is in range
    /// exactly when index * stride + offset + size <= `SizeInBytes`, every component 0 otherwise
    /// (D3D's out-of-bounds vertex fetch, D3D 11.3 spec 8.19.2, and what Mesa's RADV and radeonsi
    /// program under the structured check; what the console runtime writes in its own descriptors
    /// is not established). Every such VS (785 of the second dump) also adds s2 to v0 before
    /// fetching: [`RootType::VertexOffset`]. Census: docs/royale/p4-1c8-format.md, "The vertex
    /// buffer table".
    VertexBufferTable,
    /// Ours (P.4, device method 0x1c8): the vertex offset, s2 of every 0x1c8 VS
    /// ([`RootParam::user_data`] 2, one SGPR), which the code adds to v0 before fetching from the
    /// vertex buffer table (`v_add_nc_u32 vI, s2, v0`, all 785 of the second dump). The host's
    /// `SV_VertexID` leaves out the draw's base vertex (helper 6's GPU test), so the layer writes
    /// it here at each draw: `BaseVertexLocation` for an indexed draw, `StartVertexLocation`
    /// otherwise. Read as a user-data dword, as root constants are.
    VertexOffset,
    Other(u32),
}

/// [`RootParam::slot`] of the vertex buffer table ([`RootType::VertexBufferTable`]), beside the
/// heaps' 0xFE and 0xFF.
pub const VERTEX_TABLE_SLOT: u8 = 0xFD;
/// Entries of the vertex buffer table: D3D12's vertex buffer slots.
pub const VERTEX_TABLE_ENTRIES: u32 = 32;
/// The register space of the vertex buffer table on the host: its views `t0..t31` and its
/// constants at `b0` (spaces 0 and 1 are the user data and samplers, and the root views).
pub const VERTEX_TABLE_SPACE: u32 = 2;
/// The vertex buffer table's constants: per slot k its stride (dword 2k) and its `SizeInBytes`
/// (dword 2k + 1), 0 where nothing is bound.
pub const VERTEX_TABLE_CONSTANTS: u32 = 2 * VERTEX_TABLE_ENTRIES;
/// [`RootParam::slot`] of the vertex offset ([`RootType::VertexOffset`]).
pub const VERTEX_OFFSET_SLOT: u8 = 0xFC;

impl RootType {
    fn from_raw(raw: u32) -> Self {
        match raw {
            0 => RootType::Constants,
            1 => RootType::Descriptor,
            3 => RootType::Table,
            4 => RootType::ImmediateSampler,
            5 => RootType::ResourceHeap,
            6 => RootType::SamplerHeap,
            n => RootType::Other(n),
        }
    }
}

/// One root parameter (or table range) and the user SGPRs holding it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootParam {
    pub root: RootType,
    /// Of the range within its table.
    pub table_offset_dwords: u32,
    /// User SGPRs from `user_data` on.
    pub sgprs: u32,
    /// Shader register of the first descriptor (`b`/`t`/`u`/`s` number).
    pub base_register: u32,
    /// First user-data dword ([`HwStage::user_sgpr`]).
    pub user_data: u8,
    /// Index of the parameter in the root signature.
    pub slot: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResourceType {
    Srv,
    Sampler,
    Cbv,
    Uav,
    Other(u8),
}

/// A descriptor range the program reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsedResource {
    pub kind: ResourceType,
    pub root: RootType,
    pub table_offset_dwords: u32,
    /// Shader register of the first descriptor read.
    pub lower_bound: u32,
    pub stride: u32,
    /// Size of the descriptor (4 or 8).
    pub dwords: u8,
    pub user_data: u8,
    pub slot: u8,
}

/// The native programs in a `DXIL` part's data, or in an `ACCC` part's
/// ([`fspx_program`]); empty for the PC layout.
pub fn native_programs(part: &[u8]) -> Result<Vec<NativeProgram>, ShaderError> {
    if part.starts_with(b"FSPX") {
        return Ok(vec![fspx_program(part)?]);
    }
    if part.get(XDAT_OFFSET..XDAT_OFFSET + 4) != Some(b"XDAT") {
        return Ok(Vec::new());
    }
    let count = u32_at(part, XDAT_OFFSET + 4)? as usize;
    if count > MAX_XDAT_ENTRIES {
        return Err(Malformed("implausible XDAT entry count"));
    }
    let mut out = Vec::new();
    for i in 0..count {
        let at = XDAT_OFFSET + 12 + 12 * i;
        let kind = u32_at(part, at)?;
        if kind != KIND_NATIVE && kind != KIND_NATIVE_RAW {
            continue;
        }
        let offset = u32_at(part, at + 4)?.into();
        let size = u32_at(part, at + 8)?.into();
        let blob = bytes(part, offset, size).ok_or(Malformed("XDAT entry out of bounds"))?;
        if kind == KIND_NATIVE_RAW {
            out.extend(programs(blob)?);
        } else {
            out.extend(programs(&unpack(blob)?)?);
        }
    }
    Ok(out)
}

thread_local! {
    static HEAP_PREV: std::cell::RefCell<Option<(usize, String, (bool, bool))>> = const { std::cell::RefCell::new(None) };
}

/// Dwords a scalar memory load of this name writes (`s_load_dwordx4`: 4).
fn smem_dwords(name: &str) -> usize {
    match name.rsplit_once("dword") {
        Some((_, "")) => 1,
        Some((_, n)) => n.trim_start_matches('x').parse().unwrap_or(16),
        None => 16,
    }
}

/// The user SGPR a program uses as its view heap's 32-bit base, if its
/// first straight-line instructions show it: a scalar load of 4 or 8 dwords
/// from the pair (that SGPR, 0) at an offset shifted left by 5.
fn view_heap_sgpr(code: &[u8], user_sgprs: u8, taken: &[u8]) -> Option<u8> {
    #[derive(Clone, Copy, PartialEq)]
    enum S {
        User(u8),
        /// A user SGPR plus an offset (`s_add_u32 d, sX, sY`).
        Plus(u8),
        Zero,
        Times32,
        Other,
    }
    // Descriptors of four dwords loaded from a user SGPR's heap, by their
    // first SGPR: a buffer instruction that takes one as its resource
    // shows that heap is the view heap (samplers are not buffers' resources).
    let mut pending: Vec<(usize, u8)> = Vec::new();
    let insts = match crate::gfx10::decode(code) {
        Ok(i) => i,
        Err(e) => {
            if crate::envs::var_os("VICTORY_WHY_HEAP").is_some() {
                eprintln!("WHY-HEAP the code does not decode: {e}");
            }
            return None;
        }
    };
    if crate::envs::var_os("VICTORY_WHY_HEAP").is_some() {
        eprintln!(
            "WHY-HEAP {} instructions, last at {:#x}",
            insts.len(),
            insts.last().map_or(0, |i| i.offset)
        );
    }
    let mut st = [S::Other; 106];
    for (i, s) in st.iter_mut().enumerate().take(usize::from(user_sgprs)) {
        *s = S::User(i as u8);
    }
    // In code order over the whole program (the base can be used first
    // deep inside branches, e.g. `218_0000000f005f3e00` at 0x8a0); only the
    // last two user SGPRs count, the only places the census found.
    for inst in insts.iter() {
        if crate::envs::var_os("VICTORY_WHY_HEAP").is_some() {
            HEAP_PREV.with(|p| {
                let mut p = p.borrow_mut();
                if let Some((o, n, b)) = p.take()
                    && b != (st[6] == S::User(6), st[7] == S::Zero)
                {
                    eprintln!("WHY-HEAP s6/s7 changed by {n} at {o:#x}");
                }
                *p = Some((
                    inst.offset,
                    inst.name().unwrap_or("?").to_string(),
                    (st[6] == S::User(6), st[7] == S::Zero),
                ));
            });
        }
        let w = inst.words[0];
        let sdst = ((w >> 16) & 0x7f) as usize;
        match inst.name() {
            Some("s_mov_b32") => {
                let src = (w & 0xff) as usize;
                let v = match src {
                    0..=105 => st[src],
                    128 => S::Zero,
                    _ => S::Other,
                };
                if sdst < st.len() {
                    st[sdst] = v;
                }
            }
            Some("s_lshl_b32") if (w >> 8) & 0xff == 133 => {
                if sdst < st.len() {
                    st[sdst] = S::Times32;
                }
            }
            Some("s_add_u32") => {
                let (a, b) = ((w & 0xff) as usize, ((w >> 8) & 0xff) as usize);
                let v = match (a, b) {
                    // `0 + carry`: a heap address's high half.
                    (128, 253) | (253, 128) => S::Zero,
                    (0..=105, _) if matches!(st[a], S::User(_)) && b != 253 => match st[a] {
                        S::User(x) => S::Plus(x),
                        _ => S::Other,
                    },
                    (_, 0..=105) if matches!(st[b], S::User(_)) && a != 253 => match st[b] {
                        S::User(x) => S::Plus(x),
                        _ => S::Other,
                    },
                    _ => S::Other,
                };
                if sdst < st.len() {
                    st[sdst] = v;
                }
            }
            // A scalar buffer load takes it as its base (SMEM `sbase`, in
            // units of two).
            Some(name) if name.starts_with("s_buffer_") => {
                let base = ((w & 0x3f) * 2) as usize;
                if let Some(&(_, x)) = pending.iter().find(|p| p.0 == base) {
                    if !taken.contains(&x) {
                        return Some(x);
                    }
                }
                let sdata = ((w >> 6) & 0x7f) as usize;
                for s in st.iter_mut().skip(sdata).take(smem_dwords(name)) {
                    *s = S::Other;
                }
            }
            Some(name)
                if (name.starts_with("buffer_") || name.starts_with("tbuffer_"))
                    && inst.words.len() >= 2 =>
            {
                // MUBUF/MTBUF: the resource's first SGPR in bits 16-20 of the
                // second dword, in units of four.
                let rsrc = (((inst.words[1] >> 16) & 0x1f) * 4) as usize;
                if let Some(&(_, x)) = pending.iter().find(|p| p.0 == rsrc) {
                    if !taken.contains(&x) {
                        return Some(x);
                    }
                }
            }
            Some("s_load_dwordx4" | "s_load_dwordx8") if inst.words.len() >= 2 => {
                let base = ((w & 0x3f) * 2) as usize;
                let soffset = (inst.words[1] >> 25) as usize;
                if crate::envs::var_os("VICTORY_WHY_HEAP").is_some() && base + 1 < st.len() {
                    let d = |x: S| match x {
                        S::User(u) => format!("user{u}"),
                        S::Plus(u) => format!("plus{u}"),
                        S::Zero => "zero".into(),
                        S::Times32 => "x32".into(),
                        S::Other => "other".into(),
                    };
                    eprintln!(
                        "WHY-HEAP load at {:#x} base s{base} = {} / {}",
                        inst.offset,
                        d(st[base]),
                        d(st[base + 1])
                    );
                }
                // Eight dwords from (sX, 0) at any offset: an image descriptor,
                // which only the view heap holds (a sampler is four dwords).
                if inst.name() == Some("s_load_dwordx8")
                    && base + 1 < st.len()
                    && let (S::User(x), S::Zero) = (st[base], st[base + 1])
                    && x + 2 >= user_sgprs
                {
                    if !taken.contains(&x) {
                        return Some(x);
                    }
                }
                // A heap address computed by an add (a waterfall loop's: the
                // first lane's byte offset added to the heap's base).
                if base + 1 < st.len()
                    && let (S::Plus(x), S::Zero) = (st[base], st[base + 1])
                    && x + 2 >= user_sgprs
                {
                    let sdata = ((w >> 6) & 0x7f) as usize;
                    if inst.name() == Some("s_load_dwordx8") {
                        if !taken.contains(&x) {
                            return Some(x);
                        }
                    }
                    pending.retain(|p| p.0 != sdata);
                    pending.push((sdata, x));
                }
                if base + 1 < st.len()
                    && let (S::User(x), S::Zero) = (st[base], st[base + 1])
                    && soffset < st.len()
                    && st[soffset] == S::Times32
                    && x + 2 >= user_sgprs
                {
                    if !taken.contains(&x) {
                        return Some(x);
                    }
                }
                let sdata = ((w >> 6) & 0x7f) as usize;
                let n = if inst.name() == Some("s_load_dwordx8") {
                    8
                } else {
                    4
                };
                for s in st.iter_mut().skip(sdata).take(n) {
                    *s = S::Other;
                }
            }
            // SOPP (branches, waits, `s_nop`) and SOPC (compares) have no
            // destination: their bits 16-22 are the opcode, not an SGPR
            // (taking them so lost s10 at every `s_cbranch` of opcode 10).
            Some(name)
                if name.starts_with("s_")
                    && matches!(
                        inst.encoding,
                        crate::gfx10::Encoding::Sop1
                            | crate::gfx10::Encoding::Sop2
                            | crate::gfx10::Encoding::Sopk
                            | crate::gfx10::Encoding::Smem
                    ) =>
            {
                // Another scalar instruction: whatever it writes is no
                // longer what was tracked (SOP1/SOP2/SOPK keep sdst there).
                if sdst < st.len()
                    && !name.starts_with("s_cmp")
                    && !name.starts_with("s_buffer")
                    && !name.starts_with("s_load")
                {
                    st[sdst] = S::Other;
                }
                if name.starts_with("s_load") || name.starts_with("s_buffer_load") {
                    let sdata = ((w >> 6) & 0x7f) as usize;
                    for s in st.iter_mut().skip(sdata).take(smem_dwords(name)) {
                        *s = S::Other;
                    }
                }
            }
            Some(name)
                if name.starts_with("v_readlane")
                    || name.starts_with("v_readfirstlane")
                    || (name.starts_with("v_cmp") && inst.words.len() >= 2) =>
            {
                // VOP3 writes its SGPR result in bits 0-7; the VOP1 form of
                // `v_readfirstlane_b32` in bits 17-24 (bits 0-8 are its
                // source: a v6 there "overwrote" s6 and s7).
                let d = if inst.encoding == crate::gfx10::Encoding::Vop1 {
                    ((w >> 17) & 0xff) as usize
                } else {
                    (w & 0xff) as usize
                };
                if d + 1 < st.len() {
                    st[d] = S::Other;
                    st[d + 1] = S::Other;
                }
            }
            _ => {}
        }
    }
    None
}

/// An `FSPX` piece of ours (not the console's): the title's root signature
/// flags (`D3D12_ROOT_SIGNATURE_FLAGS`, u32), added where the pieces are put
/// back together (the layer's `device::native_compute`, the P.4 harness).
pub const FSPX_ROOT_FLAGS: u32 = 0x7F;

/// The compute program of an `ACCC` part, which a container carries in place
/// of `DXIL` when another compiler made the native code (the AMD
/// FidelityFX upscaler's shaders). Layout as observed (offsets from "FSPX"):
///
/// ```text
/// +0x00 "FSPX" u32 version (1), u32 entry count, u32 size; entries of 16 B
///       from +0x10: u32 kind, u32 offset, u32 size, u32 0
/// kind 0  pipeline registers, 0x1c B: +0x0c u16 x3 thread-group size,
///         +0x12 u16 flags (bit 4 wave32), +0x14 COMPUTE_PGM_RSRC1,
///         +0x18 COMPUTE_PGM_RSRC2
/// kind 1  pipeline metadata (a hash); kind 6 the GFX10 code
/// kind 7  program metadata: u32 0x403, u32 size - 0x14, u32 code dwords,
///         u64 0, u8 0x40, u8 first user-data dword, u8 count of 0x41
///         records, u8 0; then 32-byte records from +0x18, each a u32 tag:
///   0x41  a resource the code reads: u8 resource type (as FSSM's used
///         entries), u8 root type, u16 0, u32 table offset (dwords), u32
///         register, u32 view dimension (1 buffer, 4 2D, 0 root view),
///         u8 descriptor dwords, u8 user-data dword, u8 root slot, u8 0,
///         u32 -1, u32 0
///   0x42  a view declaration: u32 0, u8 1, u8 class (0 SRV, 1 UAV),
///         u8 resource kind (DXIL's), u8 0, u32 register
///   0x43  the shader hash (16 B); the last record
/// ```
pub fn fspx_program(part: &[u8]) -> Result<NativeProgram, ShaderError> {
    if u32_at(part, 4)? == FSPX_GRAPHICS_VERSION {
        return fspx_graphics(part);
    }
    if u32_at(part, 4)? != FSPX_VERSION {
        return Err(Malformed("unknown FSPX version"));
    }
    let count = u32_at(part, 8)? as usize;
    if count > MAX_XDAT_ENTRIES {
        return Err(Malformed("implausible FSPX entry count"));
    }
    let entry = |kind: u32| -> Result<&[u8], ShaderError> {
        for i in 0..count {
            let at = FSPX_HEADER + 16 * i;
            if u32_at(part, at)? == kind {
                let (offset, size) = (u32_at(part, at + 4)?, u32_at(part, at + 8)?);
                return bytes(part, offset.into(), size.into())
                    .ok_or(Malformed("FSPX entry out of bounds"));
            }
        }
        Err(Malformed("FSPX entry missing"))
    };
    let packet = entry(FSPX_PACKET)?;
    let code = entry(FSPX_CODE)?;
    let meta = entry(FSPX_METADATA)?;
    if u32_at(meta, 8)? as usize * 4 != code.len() {
        return Err(Malformed("FSPX code size disagrees"));
    }
    let wave64 = u16_at(packet, PACKET_FLAGS)? & PACKET_WAVE32 == 0;
    // VGPRs in granules of 4 (wave64) or 8 (wave32).
    let granules = (u32_at(packet, PACKET_RSRC1)? & 0x3F) + 1;
    let vgprs = (granules * if wave64 { 4 } else { 8 }).min(256) as u16;
    let threads = |i: usize| u16_at(packet, PACKET_THREADS + 2 * i).map(u32::from);
    let (mut layout, used) = fspx_records(meta, FSPX_RECORDS)?;
    // The title's own programs (device method 0x218, P.4) also get the
    // resource and sampler heaps' 32-bit bases in the last two user SGPRs,
    // which the metadata does not list: they fetch descriptors from the heap
    // by index (`s_add_u32 addr, s[n-2], index * 32`). Taken as such where
    // no listed parameter covers them.
    let user_sgprs = ((u32_at(packet, PACKET_RSRC2)? >> 1) & 0x1F) as u8;
    let covered = |layout: &[RootParam], r: u8| {
        layout
            .iter()
            .any(|p| (p.user_data..p.user_data.saturating_add(p.sgprs as u8)).contains(&r))
    };
    // Where the code shows it, the view heap's place: the user SGPR it uses
    // as a 32-bit base with an index times 32 (`s_mov sA, sX; s_mov sA+1, 0;
    // s_lshl sI, sJ, 5; s_load_dwordx4/x8 …, s[A:A+1], sI`). It is s[n-1] in
    // 187 of the 2,680 programs and s[n-2] in 59: the fixed rule below got
    // the first kind wrong, and a root-constants record sized by its
    // descriptor dwords (`e[20]`) could cover it (family 0x33cb3490: half of
    // Jason's house culled, `docs/royale/p4-house-bug.md`).
    // User SGPRs a listed table or root descriptor already holds: not the
    // heap (the scan goes on past them: s5 found first hid s6 in
    // `218_0000000f0e77c000`).
    let taken: Vec<u8> = layout
        .iter()
        .filter(|p| matches!(p.root, RootType::Table | RootType::Descriptor))
        .map(|p| p.user_data)
        .collect();
    // The title's root signature flags, where the pieces carry them
    // ([`FSPX_ROOT_FLAGS`]): real data, checked against the code over all
    // 2,680 programs (docs/royale/p4-shortcuts.md, "Heaps from the title's
    // root signatures"). The heaps take the last user SGPRs: both indexed
    // (0x400 | 0x800), views in s[n-2] and samplers in s[n-1]; one alone,
    // it in s[n-1].
    if let Ok(f) = entry(FSPX_ROOT_FLAGS).and_then(|b| u32_at(b, 0)) {
        heaps_from_flags(&mut layout, user_sgprs, f)?;
        if crate::envs::var_os("VICTORY_WHY_HEAP").is_some() {
            eprintln!(
                "WHY-HEAP from the root signature flags {f:#x}: layout {:?}",
                layout
                    .iter()
                    .map(|p| (p.root, p.user_data, p.sgprs))
                    .collect::<Vec<_>>()
            );
        }
        return Ok(NativeProgram {
            stage: HwStage::Cs,
            wave64,
            vgprs,
            layout,
            used,
            io: StageIo::Cs(ComputeIo {
                rsrc2: u32_at(packet, PACKET_RSRC2)?,
                threads: [threads(0)?, threads(1)?, threads(2)?],
            }),
            code: code.to_vec(),
        });
    }
    let view_heap = view_heap_sgpr(code, user_sgprs, &taken);
    if crate::envs::var_os("VICTORY_WHY_HEAP").is_some() {
        eprintln!(
            "WHY-HEAP user SGPRs {user_sgprs}, view heap from the code {view_heap:?}, layout {:?}",
            layout
                .iter()
                .map(|p| (p.root, p.user_data, p.sgprs))
                .collect::<Vec<_>>()
        );
    }
    if let Some(x) = view_heap
        && !layout
            .iter()
            .any(|p| matches!(p.root, RootType::Table | RootType::Descriptor) && p.user_data == x)
    {
        for p in layout.iter_mut() {
            if p.root == RootType::Constants
                && p.user_data < x
                && u32::from(p.user_data) + p.sgprs > u32::from(x)
            {
                p.sgprs = u32::from(x - p.user_data);
            }
        }
        layout.push(RootParam {
            root: RootType::ResourceHeap,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data: x,
            slot: 0xFE,
        });
    }
    for (root, at, slot) in [
        (RootType::ResourceHeap, 2, 0xFE),
        (RootType::SamplerHeap, 1, 0xFF),
    ] {
        if root == RootType::ResourceHeap && view_heap.is_some() {
            continue;
        }
        if let Some(r) = user_sgprs.checked_sub(at)
            && Some(r) != view_heap
            && !covered(&layout, r)
            && layout.iter().any(|p| p.user_data < r)
        {
            layout.push(RootParam {
                root,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: r,
                slot,
            });
        }
    }
    Ok(NativeProgram {
        stage: HwStage::Cs,
        wave64,
        vgprs,
        layout,
        used,
        io: StageIo::Cs(ComputeIo {
            rsrc2: u32_at(packet, PACKET_RSRC2)?,
            threads: [threads(0)?, threads(1)?, threads(2)?],
        }),
        code: code.to_vec(),
    })
}

/// The root parameters and resources a program's metadata records list (0x41 a resource, 0x42 a
/// view declaration, 0x43 the hash, last), from byte `from` of the metadata: 0x18 in 0x218's
/// (FSPX kind 7), 0x10 in a 0x1c8 stage's ([`fspx_graphics`]), the records being the same.
/// The descriptor heaps from the title's root signature flags `f` (0x400 views, 0x800 samplers
/// indexed directly): they take the last user SGPRs of `user_sgprs`, both indexed views in
/// s[n-2] and samplers in s[n-1], one alone in s[n-1] (0x218's, docs/p4-native-compute.md; the
/// 0x1c8 stages', docs/royale/p4-1c8-format.md). A listed table or root descriptor there
/// contradicts the flags: refused rather than guessed. Root constants reaching into a heap's SGPR
/// (records size them by descriptor dwords) end before it.
fn heaps_from_flags(
    layout: &mut Vec<RootParam>,
    user_sgprs: u8,
    f: u32,
) -> Result<(), ShaderError> {
    let taken: Vec<u8> = layout
        .iter()
        .filter(|p| matches!(p.root, RootType::Table | RootType::Descriptor))
        .map(|p| p.user_data)
        .collect();
    let views = f & 0x400 != 0;
    let samplers = f & 0x800 != 0;
    let mut heaps = Vec::new();
    if views {
        heaps.push((RootType::ResourceHeap, if samplers { 2 } else { 1 }, 0xFE));
    }
    if samplers {
        heaps.push((RootType::SamplerHeap, 1, 0xFF));
    }
    for (root, at, slot) in heaps {
        let Some(x) = user_sgprs.checked_sub(at) else {
            continue;
        };
        if taken.contains(&x) {
            // A listed table there contradicts the flags: refused
            // rather than guessed.
            return Err(Malformed("a heap where the root signature puts a table"));
        }
        for p in layout.iter_mut() {
            if p.root == RootType::Constants
                && p.user_data < x
                && u32::from(p.user_data) + p.sgprs > u32::from(x)
            {
                p.sgprs = u32::from(x - p.user_data);
            }
        }
        layout.push(RootParam {
            root,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data: x,
            slot,
        });
    }
    Ok(())
}

fn fspx_records(
    meta: &[u8],
    from: usize,
) -> Result<(Vec<RootParam>, Vec<UsedResource>), ShaderError> {
    let mut layout: Vec<RootParam> = Vec::new();
    let mut used = Vec::new();
    for e in meta.get(from..).unwrap_or(&[]).as_chunks::<FSPX_RECORD>().0 {
        match e[0] {
            0x41 => {}
            0x42 => continue,
            0x43 => break,
            _ => return Err(Malformed("unknown FSPX metadata record")),
        }
        let root = RootType::from_raw(e[5].into());
        let u = UsedResource {
            kind: match e[4] {
                0 => ResourceType::Srv,
                1 => ResourceType::Sampler,
                2 => ResourceType::Cbv,
                3 => ResourceType::Uav,
                n => ResourceType::Other(n),
            },
            root,
            table_offset_dwords: le32(e, 8),
            lower_bound: le32(e, 12),
            // For a buffer (a 4-dword descriptor read as SRV or UAV) the word
            // after the register is its element size: a multiple of 4, or 1
            // for a raw buffer (always so over 0x218's 2,680 programs, P.4);
            // for a texture it is its view dimension.
            stride: if e[20] == 4 && matches!(e[4], 0 | 3) {
                let stride = le32(e, 16);
                if stride == 1 || (stride >= 4 && stride.is_multiple_of(4)) {
                    stride
                } else {
                    0
                }
            } else {
                0
            },
            dwords: e[20],
            user_data: e[21],
            slot: e[22],
        };
        let sgprs = match root {
            RootType::Table => 1,
            RootType::Descriptor => 2,
            // Root constants (a constant buffer the root signature holds in
            // place; device method 0x218's programs, P.4): as many user
            // SGPRs as the record's descriptor dwords say.
            RootType::Constants => u32::from(e[20]),
            // The code holds its words; no user data.
            RootType::ImmediateSampler => 0,
            _ => return Err(Malformed("an FSPX resource of an unknown root type")),
        };
        if sgprs > 0 && !layout.iter().any(|p| p.slot == u.slot) {
            layout.push(RootParam {
                root,
                table_offset_dwords: 0,
                sgprs,
                base_register: u.lower_bound,
                user_data: u.user_data,
                slot: u.slot,
            });
        }
        used.push(u);
    }
    Ok((layout, used))
}

// ---------------------------------------------------------------------------------------------
// Device method 0x1c8: the title's graphics programs (P.4, `docs/royale/p4-1c8-format.md`).
//
// A 0x1c8 description names a pipeline header of register values and, per stage, its code and
// metadata. [`graphics_stages`] takes them apart into one FSPX program a stage, of a version of
// ours (2), which [`fspx_program`] reads back: the code, the stage's metadata (0x218's records
// behind a shorter header) and the stage's registers, copied from the header where they were
// located by data. Only what was checked over the dump is read; the rest is refused.
// ---------------------------------------------------------------------------------------------

/// FSPX version 2 (ours): one stage of a 0x1c8 pipeline, entries kinds 6 (code), 7 (metadata of
/// the 0x1c8 form, [`GRAPHICS_META_RECORDS`]) and [`FSPX_GRAPHICS_REGS`].
pub const FSPX_GRAPHICS_VERSION: u32 = 2;
/// The stage's registers, as [`graphics_stages`] writes them (u32 each):
/// +0x00 stage (0 VS, 1 PS), +0x04 wave (32 or 64), +0x08 `SPI_SHADER_PGM_RSRC1`; then for a VS
/// +0x0c `SPI_VS_OUT_CONFIG`, +0x10 `SPI_SHADER_POS_FORMAT`, +0x14 `SPI_SHADER_PGM_RSRC2`,
/// +0x18 `PA_CL_VS_OUT_CNTL`; for a PS +0x0c `SPI_PS_INPUT_ADDR`, +0x10 `DB_SHADER_CONTROL`,
/// +0x14 `SPI_SHADER_COL_FORMAT`, +0x18 `SPI_SHADER_Z_FORMAT`, +0x1c `SPI_PS_IN_CONTROL`,
/// +0x20 `SPI_SHADER_PGM_RSRC2`, +0x24 `CB_SHADER_MASK`, +0x28 `SPI_PS_INPUT_CNTL_0` and one dword
/// an input after it.
/// [`FSPX_ROOT_FLAGS`] beside it where the title's root signature flags are known.
pub const FSPX_GRAPHICS_REGS: u32 = 0x10;
/// Where a 0x1c8 stage's metadata records begin: its header is u32 2, u32 size - 0xc, u32 code
/// dwords, u8 0x40, u8 first user-data dword, u8 count of 0x41 records, u8 (checked over all
/// 20,387 stage pieces of the dump).
const GRAPHICS_META_RECORDS: usize = 0x10;
const GRAPHICS_META_VERSION: u32 = 2;

/// Where the pipeline header (description words 1, 2) holds each register, as located over the
/// dump's 3,051 vertex + pixel shader pipelines against their code (`examples/p4_gfx.rs --fields`).
pub mod header {
    pub const VS_RSRC1: usize = 0x038;
    pub const PS_RSRC1: usize = 0x04c;
    pub const PS_INPUT_ADDR: usize = 0x058;
    pub const PS_IN_CONTROL: usize = 0x05c;
    pub const Z_FORMAT: usize = 0x060;
    pub const DB_SHADER_CONTROL: usize = 0x068;
    pub const COL_FORMAT: usize = 0x070;
    pub const VS_OUT_CONFIG: usize = 0x084;
    pub const POS_FORMAT: usize = 0x090;
    /// `PA_CL_VS_OUT_CNTL`: CLIP_DIST_ENA_0-7 (bits 0-7) and CULL_DIST_ENA_0-7 (8-15) are the
    /// channels the VS exports to `pos1` and `pos2`, in all 3,051 (`p4_gfx --fields`).
    pub const CLIP_CNTL: usize = 0x098;
    /// The stages' `SPI_SHADER_PGM_RSRC2`, the dword after each `RSRC1`: USER_SGPR (bits 1-5)
    /// is one past the last heap SGPR the code loads from, in every stage that does
    /// (`p4_gfx --heaps`).
    pub const VS_RSRC2: usize = 0x03c;
    pub const PS_RSRC2: usize = 0x050;
    /// `SPI_PS_INPUT_CNTL_0`, one dword an input after it (`SPI_PS_IN_CONTROL.NUM_INTERP` of them).
    pub const PS_INPUT_CNTL: usize = 0x170;
    /// `CB_SHADER_MASK`: the channels each target slot gets, 4 bits a slot. Each export (a
    /// non-zero `COL_FORMAT` nibble, in order) goes to the next slot it sets: at its own slot in
    /// all but 221 pipelines of the second dump, which compact their exports (export 1 at slot 3,
    /// say); 0xf where the PS exports no colour (`p4_gfx --state`).
    pub const SHADER_MASK: usize = 0x078;
    /// `SPI_PS_IN_CONTROL.PS_W32_EN`.
    pub const PS_W32: u32 = 1 << 15;
    /// The render state the host pipeline needs (phase A of the layer path,
    /// docs/royale/p4-1c8-format.md, "The render state"). Proven by a driver's derivation over
    /// every target: `CB_BLEND0..7_CONTROL` (+0x0d0, 4 a target), against `SX_MRT0..7_BLEND_OPT`
    /// (+0x100). Decoded by AMD's public field layouts and consistent with D3D12's state, not
    /// otherwise proven: the rest.
    pub const CB_BLEND_CONTROL: usize = 0x0d0;
    pub const SX_BLEND_OPT: usize = 0x100;
    pub const CB_COLOR_CONTROL: usize = 0x07c;
    pub const PA_CL_CLIP_CNTL: usize = 0x09c;
    pub const PA_SU_SC_MODE_CNTL: usize = 0x0a0;
    pub const POLY_OFFSET_CLAMP: usize = 0x0ac;
    pub const POLY_OFFSET_SCALE: usize = 0x0b0;
    pub const POLY_OFFSET_OFFSET: usize = 0x0b4;
    pub const DB_DEPTH_CONTROL: usize = 0x0b8;
    pub const DB_STENCIL_CONTROL: usize = 0x0bc;
    pub const DB_STENCILREFMASK: usize = 0x0c0;
    pub const DB_STENCILREFMASK_BF: usize = 0x0c4;
    pub const CB_TARGET_MASK: usize = 0x0cc;
    /// `PA_SC_MODE_CNTL_1`: bit 16 (`PS_ITER_SAMPLE`) forces per-sample pixel shading.
    pub const PA_SC_MODE_CNTL_1: usize = 0x074;
    pub const PS_ITER_SAMPLE: u32 = 1 << 16;
    /// `PA_SC_CONSERVATIVE_RASTERIZATION_CNTL`: bit 0 (`OVER_RAST_ENABLE`) enables
    /// overestimating conservative rasterization.
    pub const PA_SC_CONSERVATIVE_RASTERIZATION_CNTL: usize = 0x120;
    pub const OVER_RAST_ENABLE: u32 = 1;
}

/// The same for a primitive shader (NGG) + pixel shader pipeline, located over the dump's 7,132
/// (`p4_gfx.rs --fields --primitive`): the pixel shader's registers lie 0x54 bytes later than in
/// [`header`] (but its `RSRC1`, at the same place), the primitive shader's in place of the VS's.
/// Not read by [`graphics_stages`] yet, which refuses a primitive shader.
pub mod primitive_header {
    /// The primitive shader's `SPI_SHADER_PGM_RSRC1` (VGPRS against its code: never fewer).
    pub const RSRC1: usize = 0x060;
    pub const PS_RSRC1: usize = 0x04c;
    /// `SPI_PS_INPUT_ADDR`: barycentrics set where the PS interpolates in all but 98, which
    /// interpolate nothing (the hardware needs one enabled), as in [`header`].
    pub const PS_INPUT_ADDR: usize = 0x0ac;
    pub const PS_IN_CONTROL: usize = 0x0b0;
    pub const Z_FORMAT: usize = 0x0b4;
    pub const DB_SHADER_CONTROL: usize = 0x0bc;
    /// `SPI_SHADER_COL_FORMAT`: the 16-bit formats exactly where the PS exports compressed, in
    /// all; targets set where it exports colour in all but 505, which export none (null or depth
    /// only) and have target 0's format.
    pub const COL_FORMAT: usize = 0x0c4;
    pub const VS_OUT_CONFIG: usize = 0x0d8;
    pub const POS_FORMAT: usize = 0x0e4;
    pub const CLIP_CNTL: usize = 0x0ec;
    pub const PS_RSRC2: usize = 0x050;
    pub const PS_INPUT_CNTL: usize = 0x1c4;
    /// The render state: [`header`]'s offsets + 0x54, as the PS block (all checked with
    /// `p4_gfx --state`, which reads both layouts so).
    pub const STATE_SHIFT: usize = 0x54;
}

/// The pieces of one stage of a 0x1c8 pipeline, as a description names them: the code piece (may
/// be longer than the program) and the stage's metadata.
#[derive(Debug, Clone, Copy)]
pub struct GraphicsPieces<'a> {
    pub code: &'a [u8],
    pub meta: &'a [u8],
}

/// One stage of a 0x1c8 pipeline, as an FSPX program of version 2 ([`FSPX_GRAPHICS_VERSION`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphicsStage {
    pub stage: HwStage,
    pub fspx: Vec<u8>,
}

fn refused(what: &'static str) -> ShaderError {
    ShaderError::Unsupported { offset: 0, what }
}

/// The stages of a 0x1c8 description: its pipeline header (words 1, 2) and the pieces of its pixel
/// (words 5-8), vertex (9-12) and primitive (13-16) shaders. A vertex shader pipeline gives its VS
/// and, if it has one, its PS.
///
/// `root_flags`: the flags of the title's root signature (description word 0), where the caller
/// has them; with them the stages' heaps are placed as 0x218's ([`fspx_program`]), without them
/// a stage that reads a heap is refused by the translator.
///
/// Refused: a primitive shader (NGG, the merged ES/GS stage: the translator takes no merged stage
/// yet); a VS whose code does not show its wave size (the header's bit for it is not located: every
/// VS that shows it is wave64, so none can be told apart); a VS exporting `pos3`, or distances
/// other than clip distances 0 to c - 1 then cull distances c to m - 1 (`PA_CL_VS_OUT_CNTL`), or the
/// misc vector (point size, layer, viewport: none of the dump's).
pub fn graphics_stages(
    header: &[u8],
    root_flags: Option<u32>,
    ps: Option<GraphicsPieces>,
    vs: Option<GraphicsPieces>,
    primitive: Option<GraphicsPieces>,
) -> Result<(GraphicsStage, Option<GraphicsStage>), ShaderError> {
    if primitive.is_some() {
        return Err(refused("a 0x1c8 primitive shader (NGG: a merged stage)"));
    }
    let vs = vs.ok_or(refused("a 0x1c8 pipeline without a vertex shader"))?;
    let h = |at: usize| u32_at(header, at);
    // VS: its code, cut to the length its metadata gives, and its wave as its code shows it.
    let (vs_code, vs_meta) = graphics_code(vs)?;
    let wave = match code_wave(vs_code) {
        Some(w) => w,
        None => {
            let insts = crate::gfx10::decode(vs_code)
                .map_err(|_| Malformed("0x1c8 vertex shader code that does not decode"))?;
            return Err(refused(match wave_dependence(&insts) {
                Some(Dependence::Across) => {
                    "a 0x1c8 vertex shader of unknown wave size with a cross-lane instruction"
                }
                Some(Dependence::Extended) => {
                    "a 0x1c8 vertex shader of unknown wave size with a DPP or SDWA form"
                }
                Some(Dependence::Lds) => "a 0x1c8 vertex shader of unknown wave size that uses LDS",
                Some(Dependence::MaskAsData) => {
                    "a 0x1c8 vertex shader of unknown wave size that reads EXEC or VCC as a value"
                }
                Some(Dependence::Operands) => {
                    "a 0x1c8 vertex shader of unknown wave size with lane-mask operands"
                }
                None => "a 0x1c8 vertex shader whose code shows both wave sizes",
            }));
        }
    };
    if wave == 32 {
        // None of the dump's: wave32 here would be a VS whose header bit is not known.
        return Err(refused("a 0x1c8 wave32 vertex shader"));
    }
    let pos_format = h(header::POS_FORMAT)?;
    let clip = h(header::CLIP_CNTL)?;
    clip_distances(pos_format, clip)?;
    let regs = [
        0,
        wave,
        h(header::VS_RSRC1)?,
        h(header::VS_OUT_CONFIG)?,
        pos_format,
        h(header::VS_RSRC2)?,
        clip,
    ];
    let vertex = GraphicsStage {
        stage: HwStage::Vs,
        fspx: graphics_fspx(vs_code, vs_meta, &regs, root_flags),
    };
    let pixel = match ps {
        None => None,
        Some(ps) => {
            let (ps_code, ps_meta) = graphics_code(ps)?;
            // 16-bit interpolation (VOP3 `v_interp_*_f16`): the input's 16-bit mode
            // (`SPI_PS_INPUT_CNTL`) is not located, and every input is declared 32-bit here.
            let half = crate::gfx10::decode(ps_code)
                .map_err(|_| Malformed("0x1c8 pixel shader code that does not decode"))?
                .iter()
                .any(|i| {
                    i.name()
                        .is_some_and(|n| n.starts_with("v_interp_") && n.ends_with("_f16"))
                });
            if half {
                return Err(refused("a 0x1c8 pixel shader with 16-bit interpolation"));
            }
            let control = h(header::PS_IN_CONTROL)?;
            let inputs = (control & 0x3f) as usize;
            let wave = if control & header::PS_W32 != 0 {
                32
            } else {
                64
            };
            let mut regs = vec![
                1,
                wave,
                h(header::PS_RSRC1)?,
                h(header::PS_INPUT_ADDR)?,
                h(header::DB_SHADER_CONTROL)?,
                h(header::COL_FORMAT)?,
                h(header::Z_FORMAT)?,
                control,
                h(header::PS_RSRC2)?,
                h(header::SHADER_MASK)?,
            ];
            // Exports compacted (export k at a later target slot): the translator takes export k
            // as `SV_Target<k>`, so it would write the wrong target.
            // In place: the j-th export (`exp mrt<k>`, the j-th non-zero nibble) goes to the j-th
            // slot the mask sets, and that slot is k. (No colour export: the mask is 0xf.)
            let (col, mask) = (h(header::COL_FORMAT)?, h(header::SHADER_MASK)?);
            let set = |v: u32| {
                (0..8u32)
                    .filter(move |k| v >> (4 * k) & 0xf != 0)
                    .collect::<Vec<_>>()
            };
            let no_colour = col == 0 || (col == 1 && mask == 0xf);
            if !no_colour && set(col) != set(mask) {
                return Err(refused(
                    "a 0x1c8 pixel shader whose exports are compacted (not at their own target slots)",
                ));
            }
            for i in 0..inputs {
                regs.push(h(header::PS_INPUT_CNTL + 4 * i)?);
            }
            regs.push(h(header::PA_SC_MODE_CNTL_1)?);
            Some(GraphicsStage {
                stage: HwStage::Ps,
                fspx: graphics_fspx(ps_code, ps_meta, &regs, root_flags),
            })
        }
    };
    Ok((vertex, pixel))
}

/// The render state of a 0x1c8 pipeline, as its header holds it ([`header`]; 0x54 later in a
/// primitive-shader pipeline, [`primitive_header::STATE_SHIFT`]): the registers a host pipeline
/// needs besides the shaders and the formats, which come with the targets bound at draw time.
/// `docs/royale/p4-1c8-format.md`, "The render state": the blend proven by a driver's derivation,
/// the others decoded by AMD's public field layouts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderState {
    /// `CB_BLEND0..7_CONTROL`.
    pub blend: [u32; 8],
    pub color_control: u32,
    pub target_mask: u32,
    pub clip_cntl: u32,
    pub mode_cntl: u32,
    /// `PA_SU_POLY_OFFSET_CLAMP`, `_SCALE`, `_OFFSET` (floats' bits).
    pub poly_offset: [u32; 3],
    pub depth_control: u32,
    pub stencil_control: u32,
    pub stencil_ref_mask: u32,
    pub stencil_ref_mask_bf: u32,
    /// `PA_SC_CONSERVATIVE_RASTERIZATION_CNTL`.
    pub conservative_cntl: u32,
}

impl RenderState {
    /// Whether `PA_SC_CONSERVATIVE_RASTERIZATION_CNTL.OVER_RAST_ENABLE` is set.
    pub fn overestimates(&self) -> bool {
        self.conservative_cntl & header::OVER_RAST_ENABLE != 0
    }
}

/// [`RenderState`] from a 0x1c8 pipeline header; `primitive`: a primitive-shader pipeline's.
pub fn render_state(header: &[u8], primitive: bool) -> Result<RenderState, ShaderError> {
    let at = if primitive {
        primitive_header::STATE_SHIFT
    } else {
        0
    };
    let h = |o: usize| u32_at(header, o + at);
    let mut blend = [0; 8];
    for (t, b) in blend.iter_mut().enumerate() {
        *b = h(header::CB_BLEND_CONTROL + 4 * t)?;
    }
    Ok(RenderState {
        blend,
        color_control: h(header::CB_COLOR_CONTROL)?,
        target_mask: h(header::CB_TARGET_MASK)?,
        clip_cntl: h(header::PA_CL_CLIP_CNTL)?,
        mode_cntl: h(header::PA_SU_SC_MODE_CNTL)?,
        poly_offset: [
            h(header::POLY_OFFSET_CLAMP)?,
            h(header::POLY_OFFSET_SCALE)?,
            h(header::POLY_OFFSET_OFFSET)?,
        ],
        depth_control: h(header::DB_DEPTH_CONTROL)?,
        stencil_control: h(header::DB_STENCIL_CONTROL)?,
        stencil_ref_mask: h(header::DB_STENCILREFMASK)?,
        stencil_ref_mask_bf: h(header::DB_STENCILREFMASK_BF)?,
        conservative_cntl: h(header::PA_SC_CONSERVATIVE_RASTERIZATION_CNTL)?,
    })
}

/// The clip and cull distances a VS exports to `pos1` and `pos2`, as (clip, cull) counts, from its
/// `SPI_SHADER_POS_FORMAT` and `PA_CL_VS_OUT_CNTL`. Distance k is channel k % 4 of `pos1` (k < 4)
/// or `pos2`. The translator takes `pos1`/`pos2` as the output signature's clip distances then its
/// cull distances, in order: so the distances enabled must be 0 to m - 1, the clip ones 0 to c - 1
/// (`CLIP_DIST_ENA`) and the others cull only (`CULL_DIST_ENA` holds every distance, clip ones
/// too: all four values of the dump are so), and the positions exported exactly those that carry
/// them.
pub fn clip_distances(pos_format: u32, clip_cntl: u32) -> Result<(u32, u32), ShaderError> {
    let (clip, cull) = (clip_cntl & 0xff, (clip_cntl >> 8) & 0xff);
    let all = clip | cull;
    // Bits 16-21: point size, edge flag, layer, viewport, kill flag, the misc vector.
    if clip_cntl & 0x003f_0000 != 0 {
        return Err(refused(
            "a 0x1c8 vertex shader exporting the misc vector (point size, layer or viewport)",
        ));
    }
    if pos_format & !0xfff != 0 {
        return Err(refused("a 0x1c8 vertex shader exporting pos3"));
    }
    // Each position carries its four distances: pos1 exported exactly where 0-3 are enabled, pos2
    // where 4-7 are.
    let (pos1, pos2) = ((pos_format >> 4) & 0xf != 0, (pos_format >> 8) & 0xf != 0);
    let ones = |m: u32| m & (m + 1) == 0;
    if !ones(all)
        || !ones(clip)
        || cull & clip != clip
        || pos1 != (all & 0xf != 0)
        || pos2 != (all & 0xf0 != 0)
    {
        return Err(refused(
            "0x1c8 clip and cull distances the translator does not order so",
        ));
    }
    // VS_OUT_CCDIST0_VEC_ENA (bit 22) / VS_OUT_CCDIST1_VEC_ENA (bit 23): the clipper reads pos1 /
    // pos2 as distances only where they are set, as in every value of the dump. Bit 24
    // (VS_OUT_MISC_SIDE_BUS_ENA) is set in all of them; the bits above it in none.
    let (vec0, vec1) = (clip_cntl & 1 << 22 != 0, clip_cntl & 1 << 23 != 0);
    if vec0 != (all & 0xf != 0) || vec1 != (all & 0xf0 != 0) || clip_cntl & 0xfe00_0000 != 0 {
        return Err(refused("0x1c8 clip control bits the dump does not show"));
    }
    Ok((clip.count_ones(), all.count_ones() - clip.count_ones()))
}

/// A stage's code cut to its program's length (its metadata's +0x08, dwords), and its metadata,
/// checked to be of the 0x1c8 form.
fn graphics_code<'a>(p: GraphicsPieces<'a>) -> Result<(&'a [u8], &'a [u8]), ShaderError> {
    if u32_at(p.meta, 0)? != GRAPHICS_META_VERSION
        || u32_at(p.meta, 4)? as usize + 0xc != p.meta.len()
    {
        return Err(Malformed("0x1c8 stage metadata of another form"));
    }
    let dwords = u32_at(p.meta, 8)? as usize;
    let code = p
        .code
        .get(..4 * dwords)
        .ok_or(Malformed("0x1c8 code shorter than its metadata says"))?;
    Ok((code, p.meta))
}

/// 32 or 64: the wave size the code's lane-mask instructions (`s_*saveexec_b32` / `_b64`) show.
/// Without any, 64 where the wave size cannot change what the program computes: every
/// instruction decodes to the same operands as wave32 and as wave64 (lane masks, `vcc` and `exec`
/// are 32 or 64 bits wide by the wave), and none works across lanes. Each lane then computes the
/// same in a wave of either size. `None` otherwise, or where the code shows both.
fn code_wave(code: &[u8]) -> Option<u32> {
    let insts = crate::gfx10::decode(code).ok()?;
    let (mut w32, mut w64) = (false, false);
    for i in &insts {
        match lane_mask_width(i) {
            Some(32) => w32 = true,
            Some(64) => w64 = true,
            _ => {}
        }
    }
    match (w32, w64) {
        (true, false) => Some(32),
        (false, true) => Some(64),
        (true, true) => None,
        (false, false) => wave_free(&insts).then_some(64),
    }
}

/// The wave size a lane-mask instruction shows: `s_*saveexec_b32` / `_b64`, and a scalar
/// instruction of 32 or 64 bits that reads or writes EXEC (`s_mov_b64 s[12:13], exec`,
/// `s_and_b32 exec_lo, ...`): compilers keep the whole mask, 32 bits in wave32 and 64 in wave64.
/// Checked against the header's `PS_W32_EN` over every pixel shader of the dump that has one
/// (`p4_gfx --fields`, "PS wave size").
pub fn lane_mask_width(i: &crate::gfx10::Instruction) -> Option<u32> {
    use crate::gfx10::Encoding::*;
    let name = i.name()?;
    let w = i.words[0];
    let exec = match i.encoding {
        _ if name.contains("saveexec") => true,
        Sop1 => w & 0xff == 126 || (w >> 16 & 0x7f) == 126,
        Sop2 => w & 0xff == 126 || (w >> 8 & 0xff) == 126 || (w >> 16 & 0x7f) == 126,
        _ => false,
    };
    if !exec {
        return None;
    }
    if name.ends_with("_b32") {
        Some(32)
    } else if name.ends_with("_b64") {
        Some(64)
    } else {
        None
    }
}

/// Whether no instruction of `insts` depends on the wave's size: the same operands decoded as
/// wave32 and wave64, and no instruction across lanes (lane reads and writes, lane counts,
/// swizzles and permutes, DPP and SDWA forms: names and encodings that carry lanes).
fn wave_free(insts: &[crate::gfx10::Instruction]) -> bool {
    wave_dependence(insts).is_none()
}

/// What makes a program's result depend on its wave size, the first found ([`wave_free`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dependence {
    /// Lane reads and writes, lane counts, swizzles and permutes.
    Across,
    /// DPP and SDWA forms (src0 250 / 249 and their 64-bit variants).
    Extended,
    /// LDS: lanes share it, and which lanes share a wave is the wave's size.
    Lds,
    /// EXEC or VCC read as a value ([`mask_as_data`]).
    MaskAsData,
    /// Operands that decode otherwise as wave32 and wave64 (lane masks, `vcc`, `exec`).
    Operands,
}

fn wave_dependence(insts: &[crate::gfx10::Instruction]) -> Option<Dependence> {
    const ACROSS: [&str; 8] = [
        "readlane",
        "writelane",
        "readfirstlane",
        "mbcnt",
        "swizzle",
        "permlane",
        "bpermute",
        "permute",
    ];
    insts.iter().find_map(|i| {
        let name = i.name().unwrap_or("");
        let extended = matches!(
            i.encoding,
            crate::gfx10::Encoding::Vop1
                | crate::gfx10::Encoding::Vop2
                | crate::gfx10::Encoding::Vopc
        ) && matches!(i.words[0] & 0x1ff, 0xf9 | 0xfa | 0xe9 | 0xea);
        if ACROSS.iter().any(|a| name.contains(a)) {
            Some(Dependence::Across)
        } else if extended {
            Some(Dependence::Extended)
        } else if i.encoding == crate::gfx10::Encoding::Ds {
            Some(Dependence::Lds)
        } else if mask_as_data(i) {
            Some(Dependence::MaskAsData)
        } else if i.fields(true) != i.fields(false) {
            Some(Dependence::Operands)
        } else {
            None
        }
    })
}

/// Whether `i` reads EXEC or VCC as a value (operands 106/107 `vcc_lo`/`vcc_hi`, 126/127
/// `exec_lo`/`exec_hi`), not as the lane mask an instruction takes: a scalar instruction's source,
/// a vector instruction's source 0, or a VOP3 source other than the carry or select mask (source 2)
/// of the instructions that take one. Those encode the same in wave32 and wave64 but hold other
/// lanes (`exec_lo` is the whole mask in wave32, half of it in wave64).
fn mask_as_data(i: &crate::gfx10::Instruction) -> bool {
    use crate::gfx10::Encoding::*;
    let mask = |op: u32| matches!(op, 106 | 107 | 126 | 127);
    let w = i.words[0];
    match i.encoding {
        Sop1 => mask(w & 0xff),
        // SOPK compares and adds read their sdst field as a source (helper 4's review); its
        // moves write a 32-bit constant there, which is the whole mask in wave32 and half of it in
        // wave64 (`s_movk_i32 exec_lo, 1`). Every SOPK that names EXEC or VCC is taken so.
        Sopk => mask(w >> 16 & 0x7f),
        Sop2 | Sopc => mask(w & 0xff) || mask(w >> 8 & 0xff),
        Vop1 | Vop2 | Vopc => mask(w & 0x1ff),
        Vop3 | Vop3p => {
            let d = i.words.get(1).copied().unwrap_or(0);
            let name = i.name().unwrap_or("");
            let takes_mask = ["v_cndmask", "_co_ci_", "v_addc", "v_subb", "v_div_fmas"]
                .iter()
                .any(|n| name.contains(n));
            mask(d & 0x1ff) || mask(d >> 9 & 0x1ff) || (!takes_mask && mask(d >> 18 & 0x1ff))
        }
        _ => false,
    }
}

/// An FSPX program of version 2: entries code (6), metadata (7) and registers
/// ([`FSPX_GRAPHICS_REGS`]), each 16-byte aligned, as version 1 lays its entries out.
fn graphics_fspx(code: &[u8], meta: &[u8], regs: &[u32], root_flags: Option<u32>) -> Vec<u8> {
    let regs: Vec<u8> = regs.iter().flat_map(|r| r.to_le_bytes()).collect();
    let flags = root_flags.map(u32::to_le_bytes);
    let mut pieces: Vec<(u32, &[u8])> = vec![
        (FSPX_CODE, code),
        (FSPX_METADATA, meta),
        (FSPX_GRAPHICS_REGS, &regs),
    ];
    if let Some(f) = &flags {
        pieces.push((FSPX_ROOT_FLAGS, f));
    }
    let mut fspx = vec![0u8; FSPX_HEADER + 16 * pieces.len()];
    let mut table = Vec::new();
    for &(kind, bytes) in &pieces {
        while fspx.len() % 16 != 0 {
            fspx.push(0);
        }
        table.push((kind, fspx.len() as u32, bytes.len() as u32));
        fspx.extend_from_slice(bytes);
    }
    let size = fspx.len() as u32;
    fspx[0..4].copy_from_slice(b"FSPX");
    fspx[4..8].copy_from_slice(&FSPX_GRAPHICS_VERSION.to_le_bytes());
    fspx[8..12].copy_from_slice(&(pieces.len() as u32).to_le_bytes());
    fspx[12..16].copy_from_slice(&size.to_le_bytes());
    for (i, (kind, offset, len)) in table.into_iter().enumerate() {
        let at = FSPX_HEADER + 16 * i;
        fspx[at..at + 4].copy_from_slice(&kind.to_le_bytes());
        fspx[at + 4..at + 8].copy_from_slice(&offset.to_le_bytes());
        fspx[at + 8..at + 12].copy_from_slice(&len.to_le_bytes());
    }
    fspx
}

/// The program of an FSPX part of version 2 ([`graphics_stages`]): a 0x1c8 vertex or pixel shader.
///
/// Its signature rows (the container's, [`crate::emit::graphics_container`]): a VS's position is
/// row 0 and its parameter k row k + 1; a PS reads input k (`attr` k, `SPI_PS_INPUT_CNTL_k`, whose
/// OFFSET is k in all of the dump's) from row k + 1, so a PS's input k is the VS's parameter k.
fn fspx_graphics(part: &[u8]) -> Result<NativeProgram, ShaderError> {
    let count = u32_at(part, 8)? as usize;
    if count > MAX_XDAT_ENTRIES {
        return Err(Malformed("implausible FSPX entry count"));
    }
    let entry = |kind: u32| -> Result<&[u8], ShaderError> {
        for i in 0..count {
            let at = FSPX_HEADER + 16 * i;
            if u32_at(part, at)? == kind {
                let (offset, size) = (u32_at(part, at + 4)?, u32_at(part, at + 8)?);
                return bytes(part, offset.into(), size.into())
                    .ok_or(Malformed("FSPX entry out of bounds"));
            }
        }
        Err(Malformed("FSPX entry missing"))
    };
    let code = entry(FSPX_CODE)?;
    let meta = entry(FSPX_METADATA)?;
    let regs = entry(FSPX_GRAPHICS_REGS)?;
    if u32_at(meta, 0)? != GRAPHICS_META_VERSION || u32_at(meta, 8)? as usize * 4 != code.len() {
        return Err(Malformed("FSPX graphics metadata disagrees with its code"));
    }
    let r = |i: usize| u32_at(regs, 4 * i);
    let wave64 = match r(1)? {
        64 => true,
        32 => false,
        _ => return Err(Malformed("FSPX graphics wave size")),
    };
    // SPI_SHADER_PGM_RSRC1.VGPRS: granules of 4 (wave64) or 8 (wave32) VGPRs, less one.
    let vgprs = (((r(2)? & 0x3f) + 1) * if wave64 { 4 } else { 8 }).min(256) as u16;
    let (mut layout, used) = fspx_records(meta, GRAPHICS_META_RECORDS)?;
    // The heaps, from the title's root signature flags where they came: the rule of 0x218's,
    // checked for these stages against the code's heap loads (`p4_gfx --heaps`; the USER_SGPR
    // count is the stage's RSRC2).
    let rsrc2 = r(if r(0)? == 0 { 5 } else { 8 })?;
    if let Ok(f) = entry(FSPX_ROOT_FLAGS).and_then(|b| u32_at(b, 0)) {
        heaps_from_flags(&mut layout, ((rsrc2 >> 1) & 0x1f) as u8, f)?;
    }
    let (stage, io) = match r(0)? {
        0 => {
            // SPI_VS_OUT_CONFIG: NO_PC_EXPORT (bit 7), else VS_EXPORT_COUNT + 1 (bits 1-5) parameters.
            let config = r(3)?;
            let params = if config & 0x80 != 0 {
                0
            } else {
                ((config >> 1) & 0x1f) + 1
            };
            let outputs = (0..params as u8)
                .map(|k| VsOutput {
                    usage: Usage::Generic,
                    row: k + 1,
                    param: k,
                    fp16: false,
                    pack2: false,
                })
                .collect();
            // s[0:1]: the vertex buffer table, and s2: the vertex offset, given to every 0x1c8 VS
            // (no record lists them).
            if layout.iter().any(|p| p.user_data < 3 && p.sgprs > 0) {
                return Err(Malformed(
                    "a 0x1c8 vertex shader with a root parameter in s0 to s2",
                ));
            }
            layout.push(RootParam {
                root: RootType::VertexBufferTable,
                table_offset_dwords: 0,
                sgprs: 2,
                base_register: 0,
                user_data: 0,
                slot: VERTEX_TABLE_SLOT,
            });
            layout.push(RootParam {
                root: RootType::VertexOffset,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 2,
                slot: VERTEX_OFFSET_SLOT,
            });
            (
                HwStage::Vs,
                StageIo::Vs {
                    inputs: Vec::new(),
                    outputs,
                },
            )
        }
        1 => {
            let control = r(7)?;
            let inputs = (0..(control & 0x3f) as u8)
                .map(|k| {
                    let cntl = r(10 + usize::from(k))?;
                    if cntl & 0x3f != u32::from(k) {
                        // OFFSET is the input's index in all of the dump's: another is not known.
                        return Err(refused(
                            "a 0x1c8 pixel input not read from its own parameter",
                        ));
                    }
                    Ok(PsInput {
                        usage: Usage::Generic,
                        row: k + 1,
                        mask: 0xf,
                        attr: k,
                        flat: cntl & (1 << 10) != 0,
                        fp16: false,
                        pack2: false,
                        row2: 0,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let per_sample = r(10 + (control & 0x3f) as usize)
                .is_ok_and(|m| m & header::PS_ITER_SAMPLE != 0);
            let io = StageIo::Ps {
                inputs,
                input_addr: r(3)?,
                db_shader_control: r(4)?,
                per_sample,
                patches: Vec::new(),
                formats: Some(ExportFormats {
                    col: r(5)?,
                    z: r(6)?,
                    slots: export_slots(r(5)?, r(9)?),
                }),
            };
            (HwStage::Ps, io)
        }
        _ => return Err(Malformed("FSPX graphics stage")),
    };
    Ok(NativeProgram {
        stage,
        wave64,
        vgprs,
        layout,
        used,
        io,
        code: code.to_vec(),
    })
}

/// The registers of an FSPX graphics part ([`FSPX_GRAPHICS_REGS`]), for the container's signatures:
/// `None` if `part` is not one.
pub fn fspx_graphics_regs(part: &[u8]) -> Option<Vec<u32>> {
    if !part.starts_with(b"FSPX") || u32_at(part, 4).ok()? != FSPX_GRAPHICS_VERSION {
        return None;
    }
    let count = u32_at(part, 8).ok()? as usize;
    (0..count.min(MAX_XDAT_ENTRIES)).find_map(|i| {
        let at = FSPX_HEADER + 16 * i;
        (u32_at(part, at).ok()? == FSPX_GRAPHICS_REGS).then(|| {
            let (offset, size) = (u32_at(part, at + 4).ok()?, u32_at(part, at + 8).ok()?);
            let b = bytes(part, offset.into(), size.into())?;
            Some(
                b.chunks_exact(4)
                    .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
                    .collect(),
            )
        })?
    })
}

fn u16_at(data: &[u8], at: usize) -> Result<u16, ShaderError> {
    data.get(at..at + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .ok_or(Malformed("FSPX data out of bounds"))
}

fn unpack(blob: &[u8]) -> Result<Vec<u8>, ShaderError> {
    if blob.get(0..4) != Some(b"XBCH") {
        return Err(Malformed("native blob lacks XBCH magic"));
    }
    if u32_at(blob, 4)? != XBCH_VERSION {
        return Err(Malformed("unknown XBCH version"));
    }
    let packed = u64_at(blob, 8)?;
    let unpacked = u64_at(blob, 16)?;
    if unpacked > MAX_UNPACKED {
        return Err(Malformed("implausible XBCH unpacked size"));
    }
    let stream =
        bytes(blob, XBCH_HEADER as u64, packed).ok_or(Malformed("XBCH stream out of bounds"))?;
    let out = inflate_zlib_exact(stream, unpacked as usize)
        .ok_or(Malformed("XBCH stream does not inflate to its stated size"))?;
    Ok(out)
}

/// Inflates a zlib stream incrementally up to `expected` bytes, rejecting
/// truncated, corrupt, under-filled, or oversized streams without eagerly
/// allocating the full declared size up front.
fn inflate_zlib_exact(source: &[u8], expected: usize) -> Option<Vec<u8>> {
    let mut state = zlib_rs::Inflate::new(true, 15);
    let mut out = Vec::new();
    let (mut in_pos, mut out_pos) = (0usize, 0usize);
    loop {
        if out_pos == expected {
            let mut extra = [0u8; 1];
            let status = state
                .decompress(
                    &source[in_pos..],
                    &mut extra,
                    zlib_rs::InflateFlush::NoFlush,
                )
                .ok()?;
            return (status == zlib_rs::Status::StreamEnd
                && state.total_out() as usize == expected)
                .then_some(out);
        }
        if out_pos == out.len() {
            let next_len = if out.is_empty() {
                expected.min(source.len().saturating_mul(4).max(4096))
            } else {
                out.len().saturating_mul(2).min(expected)
            };
            out.resize(next_len, 0);
        }
        let status = state
            .decompress(
                &source[in_pos..],
                &mut out[out_pos..],
                zlib_rs::InflateFlush::NoFlush,
            )
            .ok()?;
        let next_in = state.total_in() as usize;
        let next_out = state.total_out() as usize;
        match status {
            zlib_rs::Status::StreamEnd => {
                out.truncate(next_out);
                return (next_out == expected).then_some(out);
            }
            zlib_rs::Status::Ok if next_in != in_pos || next_out != out_pos => {
                in_pos = next_in;
                out_pos = next_out;
            }
            zlib_rs::Status::Ok | zlib_rs::Status::BufError => return None,
        }
    }
}

fn programs(fssm: &[u8]) -> Result<Vec<NativeProgram>, ShaderError> {
    if fssm.get(0..4) != Some(b"FSSM") {
        return Err(Malformed("native blob lacks FSSM magic"));
    }
    if u32_at(fssm, 4)? != FSSM_VERSION {
        return Err(Malformed("unknown FSSM version"));
    }
    let payload = &fssm[FSSM_HEADER.min(fssm.len())..];
    if u64_at(fssm, 8)? != payload.len() as u64 {
        return Err(Malformed("FSSM payload size disagrees"));
    }
    if u64_at(payload, 0)? != GRAPHICS_SLOT_COUNT {
        return Err(Malformed("unexpected FSSM slot count"));
    }
    let mut out = Vec::new();
    for (stage, at) in SLOTS {
        let start = u64_at(payload, at)?;
        if start == ABSENT {
            continue;
        }
        let record =
            bytes(payload, start, RECORD_SIZE).ok_or(Malformed("FSSM record out of bounds"))?;
        let code = bytes(payload, u64_at(record, 0)?, u64_at(record, 8)?)
            .ok_or(Malformed("native code out of bounds"))?;
        let vgprs = (u32_at(record, RECORD_REGS)? & 0x3FF) as u16;
        if vgprs > 256 {
            return Err(Malformed("implausible VGPR count"));
        }
        let table = |at: usize, count_at: usize| -> Result<&[u8], ShaderError> {
            let len = ENTRY_SIZE * u64::from(u32_at(record, count_at)?);
            if len == 0 {
                return Ok(&[]);
            }
            bytes(payload, u64_at(record, at)?, len)
                .ok_or(Malformed("FSSM root table out of bounds"))
        };
        let layout = table(RECORD_LAYOUT, RECORD_COUNTS)?
            .as_chunks::<{ ENTRY_SIZE as usize }>()
            .0
            .iter()
            .map(|e| RootParam {
                root: RootType::from_raw(le32(e, 0)),
                table_offset_dwords: le32(e, 4),
                sgprs: le32(e, 8),
                base_register: le32(e, 12),
                user_data: e[16],
                slot: e[17],
            })
            .collect();
        let used = table(RECORD_USED, RECORD_COUNTS + 4)?
            .as_chunks::<{ ENTRY_SIZE as usize }>()
            .0
            .iter()
            .map(|e| UsedResource {
                kind: match e[0] {
                    0 => ResourceType::Srv,
                    1 => ResourceType::Sampler,
                    2 => ResourceType::Cbv,
                    3 => ResourceType::Uav,
                    n => ResourceType::Other(n),
                },
                root: RootType::from_raw(e[1].into()),
                table_offset_dwords: le32(e, 4),
                lower_bound: le32(e, 8),
                stride: le32(e, 12),
                dwords: e[16],
                user_data: e[17],
                slot: e[18],
            })
            .collect();
        // The record is in bounds, so its end is too.
        let stage_data = &payload[(start + RECORD_SIZE) as usize..];
        let io = match stage {
            HwStage::Ps => ps_io(stage_data, code.len())?,
            HwStage::Vs => vs_io(stage_data)?,
            HwStage::Cs => StageIo::Cs(ComputeIo {
                rsrc2: u32_at(stage_data, CS_RSRC2)?,
                threads: [
                    u32_at(stage_data, CS_THREADS)?,
                    u32_at(stage_data, CS_THREADS + 4)?,
                    u32_at(stage_data, CS_THREADS + 8)?,
                ],
            }),
            HwStage::Ms => ms_io(stage_data, u32_at(record, RECORD_LDS)?)?,
            _ => StageIo::None,
        };
        out.push(NativeProgram {
            stage,
            wave64: u32_at(record, RECORD_FLAGS)? & FLAG_WAVE32 == 0,
            vgprs,
            layout,
            used,
            io,
            code: code.to_vec(),
        });
    }
    Ok(out)
}

/// The entries of `size` bytes from `at`, with their count at `count_at`.
fn semantics(data: &[u8], at: usize, size: usize, count_at: usize) -> Result<&[u8], ShaderError> {
    let count = u32_at(data, count_at)?;
    if count > MAX_SEMANTICS {
        return Err(Malformed("implausible semantic count"));
    }
    data.get(at..at + size * count as usize)
        .ok_or(Malformed("stage data out of bounds"))
}

fn ps_io(data: &[u8], code_len: usize) -> Result<StageIo, ShaderError> {
    let inputs = semantics(data, PS_INPUTS, 8, PS_INPUT_COUNT)?
        .as_chunks::<8>()
        .0
        .iter()
        .map(|e| PsInput {
            usage: Usage::from_raw(e[0]),
            row: e[1],
            mask: e[2] & 0xf,
            attr: e[3],
            flat: e[7] & 1 != 0,
            fp16: e[7] & 8 != 0,
            pack2: e[7] & 0x10 != 0,
            row2: e[5],
        })
        .collect();
    let size = u32_at(data, PS_PATCH_SIZE)? as usize;
    if size > PATCH_SLOT_DWORDS {
        return Err(Malformed("implausible export patch size"));
    }
    let mut patches = Vec::new();
    for mrt in 0..MRTS {
        let at = PS_PATCHES + mrt * PATCH_BYTES;
        let offset = u32_at(data, at)?;
        if offset == u32::MAX {
            continue;
        }
        if (offset as usize + size) * 4 > code_len {
            return Err(Malformed("export patch outside the code"));
        }
        let full = at + 4 + PATCH_FULL * PATCH_SLOT_DWORDS * 4;
        let code = (0..size)
            .map(|i| u32_at(data, full + 4 * i))
            .collect::<Result<_, _>>()?;
        patches.push(ExportPatch {
            mrt: mrt as u8,
            offset,
            code,
        });
    }
    Ok(StageIo::Ps {
        inputs,
        input_addr: u32_at(data, PS_INPUT_ADDR)?,
        db_shader_control: u32_at(data, PS_DB_SHADER_CONTROL)?,
        per_sample: false,
        patches,
        formats: None,
    })
}

fn vs_outputs(data: &[u8]) -> Result<Vec<VsOutput>, ShaderError> {
    Ok(semantics(data, VS_OUTPUTS, 6, VS_OUTPUT_COUNT)?
        .as_chunks::<6>()
        .0
        .iter()
        .map(|e| VsOutput {
            usage: Usage::from_raw(e[0]),
            row: e[1],
            param: e[2],
            fp16: e[5] & 1 != 0,
            pack2: e[5] & 2 != 0,
        })
        .collect())
}

fn vs_io(data: &[u8]) -> Result<StageIo, ShaderError> {
    let inputs = semantics(data, VS_INPUTS, 5, VS_INPUT_COUNT)?
        .as_chunks::<5>()
        .0
        .iter()
        .map(|e| VsInput {
            usage: Usage::from_raw(e[0]),
            row: e[1],
            mask: e[2] & 0xf,
            vgpr: e[3],
        })
        .collect();
    let outputs = vs_outputs(data)?;
    Ok(StageIo::Vs { inputs, outputs })
}

fn ms_io(data: &[u8], lds_bytes: u32) -> Result<StageIo, ShaderError> {
    let outputs = vs_outputs(data)?;
    let info = data
        .get(MS_INFO..MS_INFO + 8)
        .ok_or(Malformed("stage data out of bounds"))?;
    let half = |at: usize| u32::from(u16::from_le_bytes([info[at], info[at + 1]]));
    Ok(StageIo::Ms(MeshIo {
        outputs,
        clip_cntl: u32_at(data, MS_CLIP_CNTL)?,
        threads: half(0),
        max_vertices: half(2),
        max_primitives: half(4),
        topology: info[7],
        lds_bytes,
    }))
}

/// For entries already sized by `as_chunks`.
fn le32(entry: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(entry[at..at + 4].try_into().unwrap())
}

/// `data[offset..offset + len]` with untrusted 64-bit bounds.
fn bytes(data: &[u8], offset: u64, len: u64) -> Option<&[u8]> {
    let start = usize::try_from(offset).ok()?;
    data.get(start..start.checked_add(usize::try_from(len).ok()?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VS_CODE: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    const PS_CODE: [u8; 4] = [9, 10, 11, 12];
    const VGPRS: u32 = 28;

    fn slot(stage: HwStage) -> usize {
        SLOTS.iter().find(|s| s.0 == stage).unwrap().1
    }

    /// Stage data: no semantics, and every export patch absent.
    const STAGE_DATA: usize = PS_PATCHES + MRTS * PATCH_BYTES;

    fn empty_stage_data() -> Vec<u8> {
        let mut data = vec![0; STAGE_DATA];
        for mrt in 0..MRTS {
            let at = PS_PATCHES + mrt * PATCH_BYTES;
            data[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        }
        data
    }

    /// Where a one-program blob's stage data starts.
    fn stage_data_at(blob: &[u8], stage: HwStage) -> usize {
        FSSM_HEADER
            + u64_at(blob, FSSM_HEADER + slot(stage)).unwrap() as usize
            + RECORD_SIZE as usize
    }

    /// FSSM blob with `programs` as (stage, code) pairs.
    fn fssm(programs: &[(HwStage, &[u8])]) -> Vec<u8> {
        let mut payload = GRAPHICS_SLOT_COUNT.to_le_bytes().to_vec();
        payload.resize(slot(HwStage::Cs) + 8, 0);
        for (_, at) in SLOTS {
            payload[at..at + 8].copy_from_slice(&ABSENT.to_le_bytes());
        }
        for &(stage, code) in programs {
            let slot = slot(stage);
            let record = payload.len() as u64;
            payload[slot..slot + 8].copy_from_slice(&record.to_le_bytes());
            let code_at = record + RECORD_SIZE + STAGE_DATA as u64;
            payload.extend_from_slice(&code_at.to_le_bytes());
            payload.extend_from_slice(&(code.len() as u64).to_le_bytes());
            let flags = if stage == HwStage::Ps { FLAG_WAVE32 } else { 0 };
            payload.extend_from_slice(&[0; 4]);
            payload.extend_from_slice(&flags.to_le_bytes());
            payload.resize(record as usize + RECORD_REGS, 0);
            payload.extend_from_slice(&(VGPRS | 31 << 20).to_le_bytes());
            payload.extend_from_slice(&empty_stage_data());
            payload.extend_from_slice(code);
        }
        let mut out = b"FSSM".to_vec();
        out.extend_from_slice(&FSSM_VERSION.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    fn xbch(unpacked: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; zlib_rs::compress_bound(unpacked.len())];
        let (stream, rc) =
            zlib_rs::compress_slice(&mut buf, unpacked, zlib_rs::DeflateConfig::new(6));
        assert_eq!(rc, zlib_rs::ReturnCode::Ok);
        let mut out = b"XBCH".to_vec();
        out.extend_from_slice(&XBCH_VERSION.to_le_bytes());
        out.extend_from_slice(&(stream.len() as u64).to_le_bytes());
        out.extend_from_slice(&(unpacked.len() as u64).to_le_bytes());
        out.extend_from_slice(stream);
        out
    }

    /// `DXIL` part data: program header, XDAT index, then the blobs.
    fn part(blobs: &[(u32, &[u8])]) -> Vec<u8> {
        let mut out = vec![0u8; XDAT_OFFSET];
        out.extend_from_slice(b"XDAT");
        out.extend_from_slice(&(blobs.len() as u32).to_le_bytes());
        out.extend_from_slice(&0x24u32.to_le_bytes());
        let mut offset = out.len() + 12 * blobs.len();
        for (kind, blob) in blobs {
            for v in [*kind, offset as u32, blob.len() as u32] {
                out.extend_from_slice(&v.to_le_bytes());
            }
            offset += blob.len();
        }
        for (_, blob) in blobs {
            out.extend_from_slice(blob);
        }
        out
    }

    /// A synthetic compute part with four user SGPRs and an optional table.
    fn fspx_with_flags(flags: u32, table: Option<u8>) -> Vec<u8> {
        let mut packet = [0u8; PACKET_RSRC2 + 4];
        packet[PACKET_RSRC2] = 4 << 1;
        let mut metadata = vec![0; FSPX_RECORDS];
        metadata[8] = 1;
        if let Some(sgpr) = table {
            let mut record = [0u8; FSPX_RECORD];
            record[0] = 0x41;
            record[5] = 3;
            record[20] = 4;
            record[21] = sgpr;
            metadata.extend_from_slice(&record);
        }
        let code = 0xBF81_0000u32.to_le_bytes(); // s_endpgm
        let flags = flags.to_le_bytes();
        let entries: [(u32, &[u8]); 4] = [
            (FSPX_PACKET, &packet),
            (FSPX_CODE, &code),
            (FSPX_METADATA, &metadata),
            (FSPX_ROOT_FLAGS, &flags),
        ];
        let mut part = vec![0; FSPX_HEADER + 16 * entries.len()];
        part[..4].copy_from_slice(b"FSPX");
        part[4..8].copy_from_slice(&FSPX_VERSION.to_le_bytes());
        part[8..12].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        for (i, (kind, bytes)) in entries.into_iter().enumerate() {
            let index = FSPX_HEADER + 16 * i;
            let offset = part.len() as u32;
            part[index..index + 4].copy_from_slice(&kind.to_le_bytes());
            part[index + 4..index + 8].copy_from_slice(&offset.to_le_bytes());
            part[index + 8..index + 12].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
            part.extend_from_slice(bytes);
        }
        let size = part.len() as u32;
        part[12..16].copy_from_slice(&size.to_le_bytes());
        part
    }

    #[test]
    fn fspx_root_flags_place_heaps_after_the_tables() {
        use RootType::{ResourceHeap, SamplerHeap, Table};
        for (flags, heaps) in [
            (0, vec![]),
            (0x400, vec![(ResourceHeap, 3, 0xFE)]),
            (0x800, vec![(SamplerHeap, 3, 0xFF)]),
            (0xC00, vec![(ResourceHeap, 2, 0xFE), (SamplerHeap, 3, 0xFF)]),
        ] {
            let program = fspx_program(&fspx_with_flags(flags, Some(1))).unwrap();
            let layout: Vec<_> = program
                .layout
                .iter()
                .map(|p| (p.root, p.user_data, p.slot))
                .collect();
            let mut expected = vec![(Table, 1, 0)];
            expected.extend(heaps);
            assert_eq!(layout, expected, "flags {flags:#x}");
        }
    }

    #[test]
    fn fspx_root_flags_refuse_a_table_in_a_heap_register() {
        assert!(fspx_program(&fspx_with_flags(0, Some(3))).is_ok());
        for (flags, sgpr) in [(0x400, 3), (0x800, 3), (0xC00, 2), (0xC00, 3)] {
            assert!(
                matches!(
                    fspx_program(&fspx_with_flags(flags, Some(sgpr))),
                    Err(Malformed("a heap where the root signature puts a table"))
                ),
                "flags {flags:#x}, s{sgpr}"
            );
        }
    }

    #[test]
    fn finds_graphics_programs() {
        let native = xbch(&fssm(&[(HwStage::Vs, &VS_CODE), (HwStage::Ps, &PS_CODE)]));
        let data = part(&[(0x0a, b"xbop"), (KIND_NATIVE, &native)]);
        let found = native_programs(&data).unwrap();
        assert_eq!(
            found,
            [
                NativeProgram {
                    stage: HwStage::Vs,
                    wave64: true,
                    vgprs: 28,
                    layout: vec![],
                    used: vec![],
                    io: StageIo::Vs {
                        inputs: vec![],
                        outputs: vec![],
                    },
                    code: VS_CODE.to_vec()
                },
                NativeProgram {
                    stage: HwStage::Ps,
                    wave64: false,
                    vgprs: 28,
                    layout: vec![],
                    used: vec![],
                    io: StageIo::Ps {
                        inputs: vec![],
                        input_addr: 0,
                        db_shader_control: 0,
                        per_sample: false,
                        patches: vec![],
                        formats: None,
                    },
                    code: PS_CODE.to_vec()
                },
            ]
        );
    }

    #[test]
    fn finds_programs_stored_without_xbch() {
        let blob = fssm(&[(HwStage::Vs, &VS_CODE), (HwStage::Ps, &PS_CODE)]);
        let raw = native_programs(&part(&[(0x12, &[0; 16]), (KIND_NATIVE_RAW, &blob)])).unwrap();
        let packed = native_programs(&part(&[(KIND_NATIVE, &xbch(&blob))])).unwrap();
        assert_eq!(raw.len(), 2);
        assert_eq!(raw, packed);
        // A damaged raw blob is an error, not an empty container.
        assert!(native_programs(&part(&[(KIND_NATIVE_RAW, &blob[..blob.len() - 1])])).is_err());
    }

    #[test]
    fn reads_root_tables() {
        let mut blob = fssm(&[(HwStage::Ps, &PS_CODE)]);
        let record = FSSM_HEADER + u64_at(&blob, FSSM_HEADER + slot(HwStage::Ps)).unwrap() as usize;
        let tables = (blob.len() - FSSM_HEADER) as u64;
        // A table range in s9 (root slot 1), and an SRV read from it.
        for v in [3u32, 2, 1, 5] {
            blob.extend_from_slice(&v.to_le_bytes());
        }
        blob.extend_from_slice(&[9, 1, 0, 0, 0, 3, 0, 0]);
        for v in [2u32, 5, 4] {
            blob.extend_from_slice(&v.to_le_bytes());
        }
        blob.extend_from_slice(&[8, 9, 1, 0]);
        let payload = (blob.len() - FSSM_HEADER) as u64;
        blob[8..16].copy_from_slice(&payload.to_le_bytes());
        blob[record + RECORD_LAYOUT..][..8].copy_from_slice(&tables.to_le_bytes());
        blob[record + RECORD_USED..][..8].copy_from_slice(&(tables + ENTRY_SIZE).to_le_bytes());
        blob[record + RECORD_COUNTS..][..8].copy_from_slice(&[1, 0, 0, 0, 1, 0, 0, 0]);

        let p = &native_programs(&part(&[(KIND_NATIVE, &xbch(&blob))])).unwrap()[0];
        assert_eq!(
            p.layout,
            [RootParam {
                root: RootType::Table,
                table_offset_dwords: 2,
                sgprs: 1,
                base_register: 5,
                user_data: 9,
                slot: 1
            }]
        );
        assert_eq!(
            p.used,
            [UsedResource {
                kind: ResourceType::Srv,
                root: RootType::Table,
                table_offset_dwords: 2,
                lower_bound: 5,
                stride: 4,
                dwords: 8,
                user_data: 9,
                slot: 1
            }]
        );

        blob[record + RECORD_COUNTS] = 9;
        assert!(native_programs(&part(&[(KIND_NATIVE, &xbch(&blob))])).is_err());
    }

    #[test]
    fn reads_pixel_io_and_applies_the_full_export_patch() {
        let code = [0xBF80_0000u32; 4]; // s_nop
        let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
        let mut blob = fssm(&[(HwStage::Ps, &bytes)]);
        let e = stage_data_at(&blob, HwStage::Ps);
        // TEXCOORD in row 1 (xy), read as attr0, flat.
        blob[e + PS_INPUTS..][..8].copy_from_slice(&[6, 1, 3, 0, 0, 0, 1, 1]);
        blob[e + PS_INPUT_COUNT..][..4].copy_from_slice(&1u32.to_le_bytes());
        blob[e + PS_INPUT_ADDR..][..4].copy_from_slice(&2u32.to_le_bytes());
        blob[e + PS_PATCH_SIZE..][..4].copy_from_slice(&2u32.to_le_bytes());
        // MRT1 at dword 1: the 32_ABGR variant is `exp mrt1 v0-v3 done`.
        let patch = e + PS_PATCHES + PATCH_BYTES;
        blob[patch..][..4].copy_from_slice(&1u32.to_le_bytes());
        let full = patch + 4 + PATCH_FULL * PATCH_SLOT_DWORDS * 4;
        blob[full..][..8].copy_from_slice(&[0x1f, 0x18, 0, 0xf8, 0, 1, 2, 3]);

        let p = &native_programs(&part(&[(KIND_NATIVE, &xbch(&blob))])).unwrap()[0];
        let StageIo::Ps {
            inputs,
            input_addr,
            patches,
            ..
        } = &p.io
        else {
            panic!("{:?}", p.io)
        };
        let input = PsInput {
            usage: Usage::Generic,
            row: 1,
            mask: 3,
            attr: 0,
            flat: true,
            fp16: false,
            pack2: false,
            row2: 0,
        };
        assert_eq!((&inputs[..], *input_addr), (&[input][..], 2));
        assert_eq!(patches.len(), 1);
        assert_eq!((patches[0].mrt, patches[0].offset), (1, 1));
        let patched = p.patched_code();
        assert_eq!(patched[..4], p.code[..4]);
        assert_eq!(patched[4..12], [0x1f, 0x18, 0, 0xf8, 0, 1, 2, 3]);
        assert_eq!(patched[12..], p.code[12..]);

        blob[patch..][..4].copy_from_slice(&3u32.to_le_bytes());
        assert!(native_programs(&part(&[(KIND_NATIVE, &xbch(&blob))])).is_err());
    }

    #[test]
    fn finds_mesh_and_compute_programs() {
        for stage in [HwStage::Ms, HwStage::Cs] {
            let data = part(&[(KIND_NATIVE, &xbch(&fssm(&[(stage, &VS_CODE)])))]);
            let found = native_programs(&data).unwrap();
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].stage, stage);
        }
    }

    #[test]
    fn reads_mesh_outputs_and_limits() {
        let mut blob = fssm(&[(HwStage::Ms, &VS_CODE)]);
        let e = stage_data_at(&blob, HwStage::Ms);
        // param0 is row 1 per vertex, param2 row 0 of the primitive signature.
        blob[e + VS_OUTPUTS..][..12].copy_from_slice(&[6, 1, 0, 0, 0, 0, 6, 0, 0x82, 0, 0, 0]);
        blob[e + VS_OUTPUT_COUNT..][..4].copy_from_slice(&2u32.to_le_bytes());
        blob[e + MS_CLIP_CNTL..][..4].copy_from_slice(&0x0040_000Fu32.to_le_bytes());
        // 128 lanes, 128 vertices, 64 primitives, 13 user SGPRs, triangles.
        blob[e + MS_INFO..][..8].copy_from_slice(&[0x80, 0, 0x80, 0, 0x40, 0, 13, 2]);
        let record = e - RECORD_SIZE as usize;
        blob[record + RECORD_LDS..][..4].copy_from_slice(&16u32.to_le_bytes());
        let p = &native_programs(&part(&[(KIND_NATIVE, &xbch(&blob))])).unwrap()[0];
        let out = |row, param| VsOutput {
            usage: Usage::Generic,
            row,
            param,
            fp16: false,
            pack2: false,
        };
        assert_eq!(
            p.io,
            StageIo::Ms(MeshIo {
                outputs: vec![out(1, 0), out(0, 0x82)],
                clip_cntl: 0x0040_000F,
                threads: 128,
                max_vertices: 128,
                max_primitives: 64,
                topology: 2,
                lds_bytes: 16,
            })
        );
    }

    #[test]
    fn mesh_stage_io_ignores_unused_vs_input_count() {
        let mut blob = fssm(&[(HwStage::Ms, &VS_CODE)]);
        let e = stage_data_at(&blob, HwStage::Ms);
        // Mesh stage data has no vertex inputs; E+0xc4 is unused by MS.
        blob[e + VS_INPUT_COUNT..][..4].copy_from_slice(&u32::MAX.to_le_bytes());
        let p = &native_programs(&part(&[(KIND_NATIVE, &xbch(&blob))])).unwrap()[0];
        assert!(matches!(p.io, StageIo::Ms(_)));
    }

    #[test]
    fn compute_dispatch_settings() {
        // 5 user SGPRs, group id x and y, thread ids in v0-v1, 1 KiB LDS.
        let cs = ComputeIo {
            rsrc2: 0x1098A,
            threads: [16, 16, 1],
        };
        assert_eq!(cs.user_sgprs(), 5);
        assert_eq!(cs.system_sgprs(), ([Some(5), Some(6), None], None));
        assert_eq!((cs.thread_id_vgprs(), cs.lds_bytes()), (2, 1024));
        // 6 user SGPRs, all three group ids, v0-v2, no LDS.
        let cs = ComputeIo {
            rsrc2: 0x138C,
            threads: [8, 8, 1],
        };
        assert_eq!(cs.system_sgprs(), ([Some(6), Some(7), Some(8)], None));
        assert_eq!((cs.thread_id_vgprs(), cs.lds_bytes()), (3, 0));
    }

    #[test]
    fn initialized_sgprs_covers_user_system_and_scratch() {
        // 5 user SGPRs, group ids x and y (s5, s6), no scratch: s0..=s6.
        let cs = ComputeIo {
            rsrc2: 0x1098A,
            threads: [16, 16, 1],
        };
        assert_eq!(cs.initialized_sgprs(), 7);
        // All three group ids after 6 user SGPRs, plus the info SGPR: s0..=s9.
        let cs = ComputeIo {
            rsrc2: 0x78C,
            threads: [8, 8, 1],
        };
        assert_eq!(cs.initialized_sgprs(), 10);
        // The same with scratch enabled adds the wave offset: s0..=s10.
        let cs = ComputeIo {
            rsrc2: 0x78D,
            threads: [8, 8, 1],
        };
        assert_eq!(cs.initialized_sgprs(), 11);
    }

    #[test]
    fn reads_every_native_blob() {
        let es = xbch(&fssm(&[(HwStage::Es, &VS_CODE)]));
        let vs = xbch(&fssm(&[(HwStage::Vs, &VS_CODE)]));
        let data = part(&[(0x12, &[0; 16]), (KIND_NATIVE, &es), (KIND_NATIVE, &vs)]);
        let stages: Vec<_> = native_programs(&data)
            .unwrap()
            .iter()
            .map(|p| p.stage)
            .collect();
        assert_eq!(stages, [HwStage::Es, HwStage::Vs]);
    }

    #[test]
    fn pc_layout_has_none() {
        assert!(native_programs(&[0u8; 64]).unwrap().is_empty());
        assert!(
            native_programs(&part(&[(0x0a, b"xbop")]))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn rejects_corrupt_blobs() {
        let good = xbch(&fssm(&[(HwStage::Ls, &VS_CODE)]));
        let corrupt = |at: usize, byte: u8| {
            let mut blob = good.clone();
            blob[at] = byte;
            native_programs(&part(&[(KIND_NATIVE, &blob)]))
        };
        assert!(corrupt(4, 9).is_err(), "unknown version");
        assert!(corrupt(16, 0xFF).is_err(), "stated size");
        assert!(corrupt(XBCH_HEADER + 2, 0xFF).is_err(), "zlib stream");
        assert!(native_programs(&part(&[(KIND_NATIVE, &good[..20])])).is_err());

        let mut bad_record = fssm(&[(HwStage::Ls, &VS_CODE)]);
        let at = FSSM_HEADER + slot(HwStage::Ls);
        bad_record[at..at + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(native_programs(&part(&[(KIND_NATIVE, &xbch(&bad_record))])).is_err());
    }

    #[test]
    fn rejects_truncated_oversized_and_bad_checksum_xbch_streams() {
        let plain = fssm(&[(HwStage::Vs, &VS_CODE)]);
        let good = xbch(&plain);
        assert_eq!(unpack(&good).unwrap(), plain);

        // Truncated zlib stream (drop last byte, update packed length).
        let mut truncated = good[..good.len() - 1].to_vec();
        let new_packed = (truncated.len() - XBCH_HEADER) as u64;
        truncated[8..16].copy_from_slice(&new_packed.to_le_bytes());
        assert!(unpack(&truncated).is_err());

        // Stated unpacked size smaller than the inflated output.
        let mut oversized = good.clone();
        oversized[16..24].copy_from_slice(&((plain.len() - 1) as u64).to_le_bytes());
        assert!(unpack(&oversized).is_err());

        // Stated unpacked size larger than the inflated output.
        let mut underfilled = good.clone();
        underfilled[16..24].copy_from_slice(&((plain.len() + 1) as u64).to_le_bytes());
        assert!(unpack(&underfilled).is_err());

        // Corrupt Adler-32 trailer.
        let mut bad_adler = good.clone();
        *bad_adler.last_mut().unwrap() ^= 1;
        assert!(unpack(&bad_adler).is_err());
    }
}

/// 0x1c8 stages (P.4): rebuilt from synthetic pieces (no title data), read back by `fspx_program`.
#[cfg(test)]
mod graphics_tests {
    use super::*;

    /// `s_endpgm`: a program with nothing that depends on the wave's size.
    const END: [u8; 4] = 0xBF81_0000u32.to_le_bytes();

    /// A 0x1c8 stage's metadata for a program of `dwords` dwords: the header, then the hash record.
    fn meta(dwords: u32) -> Vec<u8> {
        let mut m = Vec::new();
        for w in [GRAPHICS_META_VERSION, 0x30 - 0xc, dwords, 0x0000_0440] {
            m.extend(w.to_le_bytes());
        }
        let mut hash = [0u8; 32];
        hash[0] = 0x43;
        m.extend(hash);
        m
    }

    fn header(set: &[(usize, u32)]) -> Vec<u8> {
        let mut h = vec![0u8; 0x200];
        for &(at, v) in set {
            h[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        h
    }

    #[test]
    fn a_vertex_and_pixel_shader_pipeline_rebuilds() {
        let (code, m) = (END.to_vec(), meta(1));
        let piece = GraphicsPieces {
            code: &code,
            meta: &m,
        };
        let h = header(&[
            (header::VS_RSRC1, 1),           // 8 VGPRs (wave64: 4 a granule)
            (header::VS_OUT_CONFIG, 2 << 1), // 3 parameters
            (header::POS_FORMAT, 4),
            (header::PS_RSRC1, 0), // 8 VGPRs (wave32: 8 a granule)
            (header::PS_IN_CONTROL, 2 | header::PS_W32),
            (header::PS_INPUT_ADDR, 2),
            (header::COL_FORMAT, 0x94),  // target 0 FP16, target 1 32_ABGR
            (header::SHADER_MASK, 0xff), // each export at its own slot
            (header::Z_FORMAT, 1),
            (header::PS_INPUT_CNTL, 0),
            (header::PS_INPUT_CNTL + 4, 1 | 1 << 10), // input 1: flat
        ]);
        let (vs, ps) = graphics_stages(&h, None, Some(piece), Some(piece), None).unwrap();
        let vs = fspx_program(&vs.fspx).unwrap();
        // The vertex buffer table in s[0:1].
        let ours: Vec<_> = vs
            .layout
            .iter()
            .filter(|p| matches!(p.root, RootType::VertexBufferTable | RootType::VertexOffset))
            .map(|p| (p.root, p.user_data, p.sgprs, p.slot))
            .collect();
        assert_eq!(
            ours,
            [
                (RootType::VertexBufferTable, 0, 2, VERTEX_TABLE_SLOT),
                (RootType::VertexOffset, 2, 1, VERTEX_OFFSET_SLOT)
            ]
        );
        assert_eq!((vs.stage, vs.wave64, vs.vgprs), (HwStage::Vs, true, 8));
        let StageIo::Vs { outputs, .. } = &vs.io else {
            panic!("a VS")
        };
        assert_eq!(
            outputs.iter().map(|o| (o.row, o.param)).collect::<Vec<_>>(),
            [(1, 0), (2, 1), (3, 2)]
        );
        let ps = fspx_program(&ps.unwrap().fspx).unwrap();
        assert_eq!((ps.stage, ps.wave64, ps.vgprs), (HwStage::Ps, false, 8));
        let StageIo::Ps {
            inputs,
            input_addr,
            formats,
            ..
        } = &ps.io
        else {
            panic!("a PS")
        };
        assert_eq!(*input_addr, 2);
        assert_eq!(
            *formats,
            Some(ExportFormats {
                col: 0x94,
                z: 1,
                slots: [Some(0), Some(1), None, None, None, None, None, None]
            })
        );
        assert_eq!(
            inputs
                .iter()
                .map(|i| (i.row, i.attr, i.flat))
                .collect::<Vec<_>>(),
            [(1, 0, false), (2, 1, true)]
        );
    }

    #[test]
    fn the_containers_carry_matching_signatures() {
        let (code, m) = (END.to_vec(), meta(1));
        let piece = GraphicsPieces {
            code: &code,
            meta: &m,
        };
        let h = header(&[
            (header::VS_OUT_CONFIG, 0),
            (header::PS_IN_CONTROL, 1),
            (header::COL_FORMAT, 0x40),
            (header::SHADER_MASK, 0xf0),
            (header::Z_FORMAT, 1),
        ]);
        let (vs, ps) = graphics_stages(&h, None, Some(piece), Some(piece), None).unwrap();
        for (stage, isg1, osg1) in [(vs, 0, 2), (ps.unwrap(), 1, 2)] {
            let c = crate::emit::graphics_container(&stage).unwrap();
            let c = crate::dxbc::Container::parse(&c).unwrap();
            let rows = |f| u32_at(c.part(f).unwrap().data, 0).unwrap();
            // VS: SV_Position and TEXCOORD0 out; PS: TEXCOORD0 in, SV_Target1 and SV_Depth out.
            assert_eq!(
                (
                    rows(crate::dxbc::FourCC::ISG1),
                    rows(crate::dxbc::FourCC::OSG1)
                ),
                (isg1, osg1)
            );
            assert!(c.part(crate::dxbc::FourCC::ACCC).is_some());
        }
    }

    #[test]
    fn what_is_not_understood_is_refused() {
        let (code, m) = (END.to_vec(), meta(1));
        let piece = GraphicsPieces {
            code: &code,
            meta: &m,
        };
        let h = header(&[]);
        assert!(
            graphics_stages(&h, None, Some(piece), None, Some(piece)).is_err(),
            "a primitive shader"
        );
        assert!(
            graphics_stages(&h, None, Some(piece), None, None).is_err(),
            "no vertex shader"
        );
        // A PS input read from another parameter than its own (OFFSET 3 for input 0).
        let h = header(&[(header::PS_IN_CONTROL, 1), (header::PS_INPUT_CNTL, 3)]);
        let (_, ps) = graphics_stages(&h, None, Some(piece), Some(piece), None).unwrap();
        assert!(fspx_program(&ps.unwrap().fspx).is_err());
        // Metadata of another form (the 0x218 kind).
        let mut other = m.clone();
        other[0..4].copy_from_slice(&0x403u32.to_le_bytes());
        assert!(
            graphics_stages(
                &h,
                None,
                Some(piece),
                Some(GraphicsPieces {
                    code: &code,
                    meta: &other
                }),
                None
            )
            .is_err()
        );
        // Two exports, the second at target slot 3: the translator would write slot 1.
        let h = header(&[
            (header::POS_FORMAT, 4),
            (header::COL_FORMAT, 0x44),
            (header::SHADER_MASK, 0xf00f),
        ]);
        assert!(
            graphics_stages(&h, None, Some(piece), Some(piece), None).is_err(),
            "compacted exports"
        );
        let h = header(&[
            (header::POS_FORMAT, 4),
            (header::COL_FORMAT, 0x44),
            (header::SHADER_MASK, 0xff),
        ]);
        assert!(
            graphics_stages(&h, None, Some(piece), Some(piece), None).is_ok(),
            "exports in place"
        );
    }

    #[test]
    fn a_vertex_shader_is_taken_as_wave64_only_where_the_wave_cannot_matter() {
        // (encodings from `llvm-mc -mcpu=gfx1030 -show-encoding`)
        let code = |words: &[u32]| {
            words
                .iter()
                .chain(&[0xbf81_0000])
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<u8>>()
        };
        // v_add_f32 v0, v1, v2: the same in waves of 32 and 64.
        assert_eq!(code_wave(&code(&[0x0600_0501])), Some(64));
        // A 32-bit scalar operation on EXEC shows wave32 (s_bcnt1_i32_b32 s0, exec_lo), which a
        // 0x1c8 VS is then refused as (no wave32 VS is known).
        assert_eq!(code_wave(&code(&[0xbe80_0f7e])), Some(32));
        for (words, why) in [
            (&[0x7e00_0500][..], "v_readfirstlane_b32 s0, v0"),
            (&[0xd8d4_001f, 0x0000_0001], "ds_swizzle_b32"),
            (
                &[0xd8d8_0000, 0x0000_0001],
                "ds_read_b32 (LDS shared between lanes)",
            ),
            (&[0xbe80_036b], "s_mov_b32 s0, vcc_hi"),
            (&[0x7e00_027e], "v_mov_b32 v0, exec_lo"),
            (
                &[0xd525_0000, 0x0202_027e],
                "v_add_nc_u32_e64 v0, exec_lo, v1",
            ),
            (&[0x7e00_02fa, 0xff00_b101], "v_mov_b32_dpp"),
            (&[0xd765_0000, 0x0201_00c1], "v_mbcnt_lo_u32_b32"),
        ] {
            assert_eq!(code_wave(&code(words)), None, "{why}");
        }
    }

    /// Review of 4381b893 (helper 4): SOPK compares and adds read their `sdst` field as a source
    /// (`s_cmpk_lg_u32 exec_lo, 0` tests the mask, `s_addk_i32 vcc_lo, 1` adds to it). EXEC or
    /// VCC read that way is a lane mask read as a value, as `s_mov_b32 s0, vcc_hi` is, so such a
    /// vertex shader must not be taken as wave64 (unknown, or shown as wave32, both refused).
    #[test]
    fn sopk_reads_of_exec_or_vcc_are_not_taken_as_wave64() {
        let code = |words: &[u32]| {
            words
                .iter()
                .chain(&[0xbf81_0000])
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<u8>>()
        };
        // And the moves that write a 32-bit constant there: half of the mask in wave64.
        for (word, name) in [
            (0xb57e_0000u32, "s_cmpk_lg_u32"),
            (0xb7ea_0001, "s_addk_i32"),
            (0xb07e_0001, "s_movk_i32"),
            (0xb16a_0001, "s_cmovk_i32"),
        ] {
            let insts = crate::gfx10::decode(&code(&[word])).unwrap();
            assert_eq!(
                insts.first().and_then(|i| i.name()),
                Some(name),
                "{word:#x}"
            );
            assert_ne!(code_wave(&code(&[word])), Some(64), "{name} on a lane mask");
        }
    }

    #[test]
    fn each_export_goes_to_the_slot_the_shader_mask_gives() {
        // In place, a gap kept (exports 0 and 2 at slots 0 and 2), compacted (0 and 1 at 0 and 4).
        assert_eq!(export_slots(0x44, 0xff)[..3], [Some(0), Some(1), None]);
        assert_eq!(export_slots(0x404, 0xf0f)[..3], [Some(0), None, Some(2)]);
        assert_eq!(export_slots(0x44, 0xf000f)[..2], [Some(0), Some(4)]);
        // No colour export: the mask's 0xf names no export.
        assert_eq!(export_slots(0, 0xf), [None; 8]);
    }

    #[test]
    fn the_render_state_is_read_from_both_layouts() {
        let mut h = header(&[
            (header::CB_BLEND_CONTROL + 4, 0xe501_0504),
            (header::DB_DEPTH_CONTROL, 0x0070_07e2),
        ]);
        let r = render_state(&h, false).unwrap();
        assert_eq!((r.blend[1], r.depth_control), (0xe501_0504, 0x0070_07e2));
        h.resize(0x200 + primitive_header::STATE_SHIFT, 0);
        h.copy_within(0..0x180, primitive_header::STATE_SHIFT);
        assert_eq!(render_state(&h, true).unwrap(), r);
    }

    #[test]
    fn integer_16_bit_targets_are_typed_as_integers() {
        let (code, m) = (END.to_vec(), meta(1));
        let piece = GraphicsPieces {
            code: &code,
            meta: &m,
        };
        // Targets 0 FP16, 1 UINT16, 2 SINT16, 3 32_ABGR.
        let h = header(&[
            (header::POS_FORMAT, 4),
            (header::COL_FORMAT, 0x9874),
            (header::SHADER_MASK, 0xffff),
        ]);
        let (_, ps) = graphics_stages(&h, None, Some(piece), Some(piece), None).unwrap();
        let c = crate::emit::graphics_container(&ps.unwrap()).unwrap();
        let c = crate::dxbc::Container::parse(&c).unwrap();
        // OSG1 elements of 32 bytes from +8: semantic index at +8, component type at +16
        // (D3D's: 1 uint, 2 sint, 3 float).
        let osg1 = c.part(crate::dxbc::FourCC::OSG1).unwrap().data;
        let elements: Vec<(u32, u32)> = (0..u32_at(osg1, 0).unwrap() as usize)
            .map(|i| {
                (
                    u32_at(osg1, 8 + 32 * i + 8).unwrap(),
                    u32_at(osg1, 8 + 32 * i + 16).unwrap(),
                )
            })
            .collect();
        assert_eq!(elements, [(0, 3), (1, 1), (2, 2), (3, 3)]);
    }

    #[test]
    fn clip_and_cull_distances_are_taken_in_the_translators_order() {
        // The dump's four values: two clip, four clip, one clip, four cull only.
        assert_eq!(clip_distances(0x44, 0x0140_0303).unwrap(), (2, 0));
        assert_eq!(clip_distances(0x44, 0x0140_0f0f).unwrap(), (4, 0));
        assert_eq!(clip_distances(0x44, 0x0140_0101).unwrap(), (1, 0));
        assert_eq!(clip_distances(0x44, 0x0140_0f00).unwrap(), (0, 4));
        assert_eq!(clip_distances(0x4, 0).unwrap(), (0, 0));
        assert_eq!(clip_distances(0x444, 0x00c0_3f0f).unwrap(), (4, 2));
        for (pos, cntl, why) in [
            (0x4, 0x0101, "distances without pos1"),
            (0x44, 0, "pos1 without distances"),
            (0x44, 0x0c0c, "distances not from 0"),
            (0x44, 0x0f0c, "clip distances after cull ones"),
            (0x44, 0x0203, "a clip distance the cull enables lack"),
            (0x44, 0x0001_0101, "point size"),
            (0x4444, 0x0101, "pos3"),
            (0x44, 0x1f1f, "distance 4 without pos2"),
        ] {
            assert!(clip_distances(pos, cntl).is_err(), "{why}");
        }
    }

    /// Review of 4a070adb (helper 4). `PA_CL_VS_OUT_CNTL` bit 22 (`VS_OUT_CCDIST0_VEC_ENA`) and
    /// bit 23 (`VS_OUT_CCDIST1_VEC_ENA`, Mesa's names) tell the clipper to read `pos1` / `pos2` as
    /// distance vectors. Every value of the dump has bit 22 set with its distances (0x0140_0303,
    /// 0x0140_0f0f, 0x0140_0101, 0x0140_0f00). A distance enabled while its vector's bit is clear
    /// is not in the data and the clipper may not read it: refused. So are the control bits above
    /// 24 that no value of the dump sets (line width 25, VRS rate 26). Fails on 4a070adb.
    #[test]
    fn clip_distances_need_their_vector_enable_bits() {
        for cntl in [0x0140_0303, 0x0140_0f0f, 0x0140_0101, 0x0140_0f00] {
            assert!(
                clip_distances(0x44, cntl).is_ok(),
                "{cntl:#x}, a value of the dump"
            );
        }
        for (pos, cntl, why) in [
            (
                0x44,
                0x0000_0303,
                "distances 0-1 without VS_OUT_CCDIST0_VEC_ENA",
            ),
            (
                0x444,
                0x0040_3f0f,
                "distances 4-5 without VS_OUT_CCDIST1_VEC_ENA",
            ),
            (0x4, 0x0040_0000, "VS_OUT_CCDIST0_VEC_ENA without distances"),
            (0x44, 0x0140_0303 | 1 << 25, "USE_VTX_LINE_WIDTH"),
            (0x44, 0x0140_0303 | 1 << 26, "USE_VTX_VRS_RATE"),
        ] {
            assert!(clip_distances(pos, cntl).is_err(), "{why}");
        }
    }

    #[test]
    fn the_heaps_take_the_last_user_sgprs_by_the_root_flags() {
        let (code, m) = (END.to_vec(), meta(1));
        let piece = GraphicsPieces {
            code: &code,
            meta: &m,
        };
        // 12 user SGPRs in both stages.
        let h = header(&[
            (header::VS_RSRC2, 12 << 1),
            (header::PS_RSRC2, 12 << 1),
            (header::POS_FORMAT, 4),
        ]);
        let heaps = |flags: Option<u32>| -> Vec<(RootType, u8)> {
            let (vs, ps) = graphics_stages(&h, flags, Some(piece), Some(piece), None).unwrap();
            let (vs, ps) = (
                fspx_program(&vs.fspx).unwrap(),
                fspx_program(&ps.unwrap().fspx).unwrap(),
            );
            let of = |p: &NativeProgram| {
                p.layout
                    .iter()
                    .filter(|p| matches!(p.root, RootType::ResourceHeap | RootType::SamplerHeap))
                    .map(|p| (p.root, p.user_data))
                    .collect::<Vec<_>>()
            };
            assert_eq!(of(&vs), of(&ps));
            of(&vs)
        };
        assert_eq!(
            heaps(Some(0xc00)),
            [(RootType::ResourceHeap, 10), (RootType::SamplerHeap, 11)]
        );
        assert_eq!(heaps(Some(0x400)), [(RootType::ResourceHeap, 11)]);
        assert_eq!(heaps(Some(0x800)), [(RootType::SamplerHeap, 11)]);
        assert_eq!(heaps(Some(0)), []);
        assert_eq!(heaps(None), []);
    }

    #[test]
    fn conservative_raster_and_per_sample_decode_from_0x1c8_header() {
        let (code, m) = (END.to_vec(), meta(1));
        let piece = GraphicsPieces {
            code: &code,
            meta: &m,
        };
        let plain = header(&[
            (header::VS_RSRC2, 4 << 1),
            (header::PS_RSRC2, 4 << 1),
            (header::POS_FORMAT, 4),
        ]);
        let rs_plain = render_state(&plain, false).unwrap();
        assert!(!rs_plain.overestimates());
        let (_, ps_plain) = graphics_stages(&plain, None, Some(piece), Some(piece), None).unwrap();
        let ps_plain = fspx_program(&ps_plain.unwrap().fspx).unwrap();
        assert!(matches!(ps_plain.io, StageIo::Ps { per_sample: false, .. }));

        let enabled = header(&[
            (header::VS_RSRC2, 4 << 1),
            (header::PS_RSRC2, 4 << 1),
            (header::POS_FORMAT, 4),
            (
                header::PA_SC_CONSERVATIVE_RASTERIZATION_CNTL,
                header::OVER_RAST_ENABLE,
            ),
            (header::PA_SC_MODE_CNTL_1, header::PS_ITER_SAMPLE),
        ]);
        let rs_on = render_state(&enabled, false).unwrap();
        assert!(rs_on.overestimates());
        let (_, ps_on) = graphics_stages(&enabled, None, Some(piece), Some(piece), None).unwrap();
        let ps_on = fspx_program(&ps_on.unwrap().fspx).unwrap();
        assert!(matches!(ps_on.io, StageIo::Ps { per_sample: true, .. }));
    }
}

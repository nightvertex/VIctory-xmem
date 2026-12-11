use super::{Desc, Dimension, Error, Layout, Pipes, Plane, Swizzle, Texture};

pub const RENDER_TARGET: u32 = 0x1;
pub const DEPTH_STENCIL: u32 = 0x2;
pub const UNORDERED_ACCESS: u32 = 0x4;

pub const LAYOUT_PICK: u32 = 0;
pub const LAYOUT_ROW_MAJOR: u32 = 1;
pub const LAYOUT_SWIZZLE: u32 = 0x100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resource {
    pub dimension: Dimension,
    pub width: u32,
    pub height: u32,
    pub depth_or_array: u32,
    pub mips: u32,
    pub format: u32,
    pub samples: u32,
    pub layout: u32,
    pub flags: u32,
}

pub const LAYOUT_64KB_UNDEFINED: u32 = 2;
pub const ALLOW_DCC: u32 = 0x40_0000;

pub const USAGE_DATA: u32 = 1;
pub const USAGE_LUMA: u32 = 5;
pub const USAGE_CHROMA: u32 = 6;
pub const USAGE_DEPTH: u32 = 7;
pub const USAGE_STENCIL: u32 = 8;

impl Resource {
    pub fn pick(&self) -> Swizzle {
        let depth = self.flags & DEPTH_STENCIL != 0;
        let target = self.flags & RENDER_TARGET != 0;
        match self.dimension {
            _ if depth => Swizzle::SW_64KB_Z_X,
            Dimension::Tex1d if target && self.flags & ALLOW_DCC != 0 => Swizzle::SW_64KB_R_X,
            Dimension::Tex1d => Swizzle::LINEAR,
            _ if target => Swizzle::SW_64KB_R_X,
            Dimension::Tex2d if self.flags & UNORDERED_ACCESS != 0 => {
                let small = self.samples <= 1
                    && self.planes(1).and_then(|p| p.first().copied()).is_some_and(
                        |(_, bytes, block)| {
                            let elements = u64::from(self.width.max(1).div_ceil(block))
                                * u64::from(self.height.max(1).div_ceil(block));
                            elements * u64::from(bytes) <= 64 << 10
                        },
                    );
                if small {
                    Swizzle::SW_4KB_S_X
                } else {
                    Swizzle::SW_64KB_R_X
                }
            }
            _ => Swizzle::SW_4KB_S,
        }
    }

    pub fn swizzle(&self) -> Option<Swizzle> {
        match (self.layout, self.dimension) {
            (LAYOUT_PICK, _) => Some(self.pick()),
            (LAYOUT_ROW_MAJOR, _) => Some(Swizzle::LINEAR),
            (LAYOUT_64KB_UNDEFINED, Dimension::Tex1d) if self.flags & DEPTH_STENCIL != 0 => {
                Some(Swizzle::SW_64KB_Z_X)
            }
            (LAYOUT_64KB_UNDEFINED, Dimension::Tex1d) => Some(Swizzle::LINEAR),
            (LAYOUT_64KB_UNDEFINED, Dimension::Tex2d) if self.paired() => None,
            (LAYOUT_64KB_UNDEFINED, Dimension::Tex2d) if self.flags & DEPTH_STENCIL != 0 => {
                Some(Swizzle::SW_64KB_Z_X)
            }
            (LAYOUT_64KB_UNDEFINED, Dimension::Tex2d) => Some(Swizzle::SW_64KB_D),
            (LAYOUT_64KB_UNDEFINED, _) => None,
            (l, _) if l & !0xff == LAYOUT_SWIZZLE => Some(Swizzle(l & 0xff)),
            _ => None,
        }
    }

    fn paired(&self) -> bool {
        matches!(self.format, 19 | 20 | 22 | 44 | 45 | 47 | 118 | 120)
    }

    pub(super) fn planes(&self, mips: u32) -> Option<Vec<(u32, u32, u32)>> {
        if self.dimension == Dimension::Tex1d && self.paired() {
            return None;
        }
        let f = super::format(self.format)?;
        let whole = match self.format {
            19..=22 => 8,
            44..=47 => 4,
            118 | 119 => 2,
            120 => 1,
            _ => f.bytes,
        };
        let depth = self.flags & DEPTH_STENCIL != 0 && self.dimension == Dimension::Tex2d;
        let single = |usage| Some(vec![(usage, f.bytes, f.block)]);
        match self.format {
            _ if self.dimension == Dimension::Tex3d => Some(vec![(USAGE_DATA, whole, f.block)]),
            22 | 47 | 120 if self.samples <= 1 && depth && mips > 1 => {
                Some(vec![(USAGE_DEPTH, 0, 1), (USAGE_STENCIL, 1, 1)])
            }
            19 | 20 | 22 | 44 | 45 | 47 | 118 | 120 if depth => {
                Some(vec![(USAGE_DEPTH, f.bytes, 1), (USAGE_STENCIL, 1, 1)])
            }
            22 | 47 | 120 if self.samples <= 1 && !depth => {
                Some(vec![(USAGE_LUMA, 0, 1), (USAGE_CHROMA, 1, 1)])
            }
            19 | 20 | 44 | 45 | 118 if self.samples <= 1 => {
                Some(vec![(USAGE_LUMA, f.bytes, 1), (USAGE_CHROMA, 1, 1)])
            }
            19 | 20 | 22 | 44 | 45 | 47 | 118 | 120 => None,
            21 | 46 | 119 if !depth || mips > 1 => Some(vec![(USAGE_DATA, whole, 1)]),
            _ if depth && mips == 1 => single(USAGE_DEPTH),
            _ => single(USAGE_DATA),
        }
    }
}

pub const MAX_REPORTED_MIPS: usize = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MipReport {
    pub size: u64,
    pub offset: u64,
    pub slice_size: u64,
    pub pitch_texels: u32,
    pub pitch_bytes: u32,
    pub alignment: u32,
    pub padded: [u32; 3],
    pub elements: [u32; 2],
    pub texels: [u32; 2],
    pub depth_or_array: u32,
    pub samples: u32,
    pub swizzle: u32,
    pub bank_rotation: [u64; 2],
    pub slice_depth: u32,
    pub in_tail: bool,
    pub tail: [u32; 3],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaneReport {
    pub usage: u32,
    pub data: Option<usize>,
    pub size: u64,
    pub slice_size: u64,
    pub offset: u64,
    pub alignment: u64,
    pub element_bytes: u32,
    pub standard_mips: u32,
    pub tail_mips: u32,
    pub mips: Vec<MipReport>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub size: u64,
    pub alignment: u64,
    pub mips: u32,
    pub dimension: Dimension,
    pub planes: Vec<PlaneReport>,
}

fn bank_rotation(l: &Layout) -> [u64; 2] {
    let first = 10 + l.pipes.pipes_log2;
    if !matches!(l.desc.swizzle.0, 24..=27) || first >= 16 {
        return [0, 0];
    }
    let banks = (16 - first).min(4);
    [((1 << banks) - 1) << first, 1 << first]
}

fn mip_report(l: &Layout, i: usize) -> MipReport {
    let m = &l.mips[i];
    let d = &l.desc;
    let bpe = u64::from(d.element_bytes);
    let three_d = d.dimension == Dimension::Tex3d;
    let array = d.depth.max(1);
    let mut out = MipReport {
        pitch_texels: m.pitch * d.block,
        pitch_bytes: m.pitch * d.element_bytes,
        padded: [m.pitch, m.rows, if three_d { m.depth_pitch } else { array }],
        elements: [m.width, m.height],
        texels: [(d.width >> i).max(1), (d.height >> i).max(1)],
        depth_or_array: if three_d { m.depth } else { array },
        samples: d.samples,
        swizzle: d.swizzle.0,
        bank_rotation: bank_rotation(l),
        slice_depth: l.block[2],
        ..MipReport::default()
    };
    let slice = u64::from(m.pitch) * u64::from(m.rows) * bpe;
    let depth = u64::from(if three_d { m.depth_pitch } else { 1 });
    match m.tail {
        None => {
            out.offset = m.offset;
            out.slice_size = slice * u64::from(d.samples);
            out.size = out.slice_size * depth;
            out.alignment = l.alignment as u32;
        }
        Some(t) => {
            out.in_tail = true;
            out.alignment = 256;
            out.tail = [t.x, t.y, 0];
            if three_d {
                out.slice_size = l.alignment / u64::from(l.block[2]);
            } else {
                out.offset = u64::from(t.offset);
                out.slice_size = slice;
            }
            out.size = out.slice_size * depth;
        }
    }
    out
}

impl Texture {
    pub fn of(resource: &Resource, pipes: Pipes) -> Result<Texture, Error> {
        Texture::place(resource, pipes, 0)
    }

    pub(super) fn place(
        resource: &Resource,
        pipes: Pipes,
        pipe_bank_xor: u32,
    ) -> Result<Texture, Error> {
        let swizzle = resource.swizzle().ok_or(Error::Invalid)?;
        let depth3d = if resource.dimension == Dimension::Tex3d {
            resource.depth_or_array
        } else {
            1
        };
        let mips = match resource.mips {
            0 => {
                32 - resource
                    .width
                    .max(resource.height)
                    .max(depth3d)
                    .max(1)
                    .leading_zeros()
            }
            n => n,
        };
        let compressed_depth = resource.flags & DEPTH_STENCIL != 0
            && resource.dimension == Dimension::Tex2d
            && mips == 1;
        let refused = (compressed_depth && !swizzle.z_order())
            || (resource.flags & ALLOW_DCC != 0 && swizzle != Swizzle::SW_64KB_R_X)
            || mips as usize > MAX_REPORTED_MIPS;
        if refused {
            return Err(Error::Invalid);
        }
        let mut planes: Vec<Plane> = Vec::new();
        let mut empty = None;
        for (usage, bytes, block) in resource.planes(mips).ok_or(Error::Invalid)? {
            if bytes == 0 {
                empty = Some(usage);
                continue;
            }
            if resource.samples > 1 && swizzle.z_order() && bytes > 4 {
                return Err(Error::Invalid);
            }
            let layout = Layout::for_gpu(
                &Desc {
                    dimension: resource.dimension,
                    width: resource.width,
                    height: resource.height,
                    depth: resource.depth_or_array,
                    mips,
                    element_bytes: bytes,
                    block,
                    samples: resource.samples.max(1),
                    swizzle,
                },
                pipes,
                pipe_bank_xor,
            )?;
            let offset = planes.last().map_or(0, |p| {
                (p.offset + p.layout.size).next_multiple_of(layout.alignment)
            });
            planes.push(Plane {
                offset,
                stencil: matches!(usage, USAGE_STENCIL | USAGE_CHROMA),
                usage,
                layout,
            });
        }
        let last = planes.last().ok_or(Error::Invalid)?;
        let size = last.offset + last.layout.size;
        let alignment = planes.iter().map(|p| p.layout.alignment).max().unwrap_or(1);
        Ok(Texture {
            planes,
            empty,
            size,
            alignment,
        })
    }

    pub fn plane(&self, reported: u32) -> Option<&Plane> {
        let index = (reported as usize).checked_sub(usize::from(self.empty.is_some()))?;
        self.planes.get(index)
    }

    pub fn report(&self) -> Report {
        let first = &self.planes[0].layout;
        let mips = first.mips.len() as u32;
        let empty = self.empty.map(|usage| PlaneReport {
            usage,
            data: None,
            size: 0,
            slice_size: 0,
            offset: 0,
            alignment: 0,
            element_bytes: 0,
            standard_mips: 0,
            tail_mips: 0,
            mips: vec![MipReport::default(); mips as usize],
        });
        let planes = empty
            .into_iter()
            .chain(self.planes.iter().enumerate().map(|(index, p)| {
                let l = &p.layout;
                PlaneReport {
                    usage: p.usage,
                    data: Some(index),
                    size: l.size,
                    slice_size: l.slice_size,
                    offset: p.offset,
                    alignment: l.alignment,
                    element_bytes: l.desc.element_bytes,
                    standard_mips: l.first_tail_mip,
                    tail_mips: mips - l.first_tail_mip,
                    mips: (0..l.mips.len()).map(|i| mip_report(l, i)).collect(),
                }
            }))
            .collect();
        Report {
            size: self.size,
            alignment: self.alignment,
            mips,
            dimension: first.desc.dimension,
            planes,
        }
    }
}

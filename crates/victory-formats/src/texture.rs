//! Texture layouts of the console GPU (RDNA2, GFX10.3): a texture's size and
//! alignment, where each mip and array slice starts, the address of each
//! element, and copies between tiled memory and linear rows.
//!
//! Units: an element is a texel, or a 4x4 block of a block-compressed
//! format. Mips of one array slice (or one depth slab of a thick 3D texture)
//! are stored together, smallest first: the mip tail (the small mips sharing
//! one block) at offset 0, mip 0 last.
//!
//! The algorithm follows AMD's address library (addrlib), as shipped in Mesa
//! under `src/amd/addrlib`: block dimensions, mip placement and mip tails
//! from `gfx10addrlib.cpp` and `addrlib2.cpp`
//! (`ComputeSurfaceInfoMacroTiled`, `ComputeThinBlockDimension`,
//! `GetMipTailDim`, `GetMaxNumMipsInTail`, `HwlComputeSurfaceInfoLinear`,
//! `ComputeSurfaceAddrFromCoordMacroTiled` with its pipe and bank XOR,
//! `GetSwizzlePatternInfo`, `HwlInitGlobalParams`), and the block patterns
//! of `gfx10SwizzlePattern.h` (the RB+ tables, as on RDNA2), which
//! `texture/generate.rs` turns into `texture/patterns.rs`. addrlib carries
//! this notice:
//!
//! Copyright (C) 2007-2026 Advanced Micro Devices, Inc. All rights reserved.
//! SPDX-License-Identifier: MIT
//!
//! Permission is hereby granted, free of charge, to any person obtaining a
//! copy of this software and associated documentation files (the
//! "Software"), to deal in the Software without restriction, including
//! without limitation the rights to use, copy, modify, merge, publish,
//! distribute, sublicense, and/or sell copies of the Software, and to permit
//! persons to whom the Software is furnished to do so, subject to the
//! following conditions: the above copyright notice and this permission
//! notice shall be included in all copies or substantial portions of the
//! Software. THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
//! EXPRESS OR IMPLIED.

/// A swizzle mode, by its hardware number (addrlib's `ADDR_SW_*` order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Swizzle(pub u32);

impl Swizzle {
    pub const LINEAR: Swizzle = Swizzle(0);
    pub const SW_256B_S: Swizzle = Swizzle(1);
    pub const SW_256B_D: Swizzle = Swizzle(2);
    pub const SW_4KB_S: Swizzle = Swizzle(5);
    pub const SW_4KB_D: Swizzle = Swizzle(6);
    pub const SW_64KB_S: Swizzle = Swizzle(9);
    pub const SW_64KB_D: Swizzle = Swizzle(10);
    #[cfg(test)]
    pub(crate) const SW_64KB_S_T: Swizzle = Swizzle(17);
    #[cfg(test)]
    pub(crate) const SW_64KB_D_T: Swizzle = Swizzle(18);
    pub const SW_4KB_S_X: Swizzle = Swizzle(21);
    #[cfg(test)]
    pub(crate) const SW_4KB_D_X: Swizzle = Swizzle(22);
    #[cfg(test)]
    pub(crate) const SW_4KB_R_X: Swizzle = Swizzle(23);
    pub const SW_64KB_Z_X: Swizzle = Swizzle(24);
    #[cfg(test)]
    pub(crate) const SW_64KB_S_X: Swizzle = Swizzle(25);
    #[cfg(test)]
    pub(crate) const SW_64KB_D_X: Swizzle = Swizzle(26);
    pub const SW_64KB_R_X: Swizzle = Swizzle(27);

    /// log2 of the block size in bytes (0 for linear); `None` for modes
    /// GFX10 does not have.
    pub(crate) fn block_log2(self) -> Option<u32> {
        Some(match self.0 {
            0 => 0,
            1 | 2 => 8,
            5 | 6 | 21..=23 => 12,
            9 | 10 | 17 | 18 | 24..=27 => 16,
            _ => return None,
        })
    }

    fn standard(self) -> bool {
        matches!(self.0, 1 | 5 | 9 | 17 | 21 | 25)
    }

    fn display(self) -> bool {
        matches!(self.0, 2 | 6 | 10 | 18 | 22 | 26)
    }

    fn z_order(self) -> bool {
        self.0 == 24
    }

    /// Pipe and bank XOR modes (`_T`, `_X`): their addresses depend on the
    /// GPU's pipe configuration.
    pub fn xor(self) -> bool {
        self.0 >= 16
    }
}

/// The GPU's pipe and packer counts (log2), from its address configuration
/// (`GB_ADDR_CONFIG`): the addresses of the XOR modes depend on them, the
/// others' do not. Pipe interleave is 256 bytes on every console.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Pipes {
    pub pipes_log2: u32,
    pub packers_log2: u32,
}

impl Pipes {
    /// Xbox Series X: 32 pipes, 8 packers.
    pub const SERIES_X: Pipes = Pipes {
        pipes_log2: 5,
        packers_log2: 3,
    };
    /// Xbox Series S: 8 pipes, 4 packers.
    pub const SERIES_S: Pipes = Pipes {
        pipes_log2: 3,
        packers_log2: 2,
    };
}

#[rustfmt::skip]
mod patterns;

mod resource;
pub use resource::*;

#[cfg(test)]
mod generate;

/// A block's swizzle pattern (generated in `patterns.rs`): for each address
/// bit inside the block, low to high, the element coordinate bits whose
/// parity it takes ([`x`], [`y`] and [`z`] bits; 0 for the bytes inside an
/// element). Coordinates above the block take part in the XOR modes.
struct Pattern {
    swizzle: Swizzle,
    /// The 3D pattern of a thick block; else z is the array or depth slice.
    thick: bool,
    /// The configuration an XOR mode's pattern is for; `None` for the modes
    /// without XOR, whose patterns hold for every one.
    pipes: Option<Pipes>,
    element_log2: u32,
    bits: &'static [u64],
}

/// Coordinate bits of a pattern's address bit: x in bits 0-15, y 16-31, z
/// 32-47.
const fn x(bit: u32) -> u64 {
    1 << bit
}

const fn y(bit: u32) -> u64 {
    1 << (16 + bit)
}

const fn z(bit: u32) -> u64 {
    1 << (32 + bit)
}

/// Bits of a coordinate: every extent is below 2^14 ([`MAX_EXTENT`]).
const COORD_BITS: usize = 14;

/// For each axis and coordinate bit, the address bits inside a block it
/// flips: a pattern's address bits read the other way round.
type Flips = [[u32; COORD_BITS]; 3];

/// The pattern of a mode, if this module has it: all GFX10 modes but
/// `4KB_R_X` (addrlib has no pattern for it), single-sampled.
fn flips(swizzle: Swizzle, thick: bool, element_log2: u32, pipes: Pipes) -> Option<Flips> {
    let p = patterns::PATTERNS.iter().find(|p| {
        p.swizzle == swizzle
            && p.thick == thick
            && p.element_log2 == element_log2
            && p.pipes.is_none_or(|q| q == pipes)
    })?;
    let mut flips = [[0; COORD_BITS]; 3];
    for (bit, &coords) in p.bits.iter().enumerate() {
        for (axis, f) in flips.iter_mut().enumerate() {
            let mask = (coords >> (16 * axis)) & 0xffff;
            for (c, f) in f.iter_mut().enumerate() {
                if mask >> c & 1 != 0 {
                    *f |= 1 << bit;
                }
            }
        }
    }
    Some(flips)
}

/// The XOR of the address bits a coordinate's set bits flip.
fn flip(flips: &[u32; COORD_BITS], c: u32) -> u32 {
    flips
        .iter()
        .enumerate()
        .filter(|&(bit, _)| c >> bit & 1 != 0)
        .fold(0, |acc, (_, &f)| acc ^ f)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dimension {
    Tex1d,
    Tex2d,
    Tex3d,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The description makes no texture (zero size, bad element size, a
    /// mode this dimension cannot use, too many mips).
    Invalid,
    /// A valid layout whose addressing is not implemented here.
    Unsupported,
    /// A buffer is smaller than the layout or the rows need.
    TooSmall,
}

/// One plane of a texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Desc {
    pub dimension: Dimension,
    /// In texels.
    pub width: u32,
    pub height: u32,
    /// Depth of a 3D texture, else the array size.
    pub depth: u32,
    pub mips: u32,
    /// 1, 2, 4, 8 or 16.
    pub element_bytes: u32,
    /// Texels per element side: 1, or 4 for block compression.
    pub block: u32,
    pub samples: u32,
    pub swizzle: Swizzle,
}

/// Elements along one side of mip `mip`, as data and copies see it: texels
/// halve rounding down (to at least 1), then round up to whole elements.
fn dim(texels: u32, mip: u32, block: u32) -> u32 {
    (texels >> mip).max(1).div_ceil(block)
}

/// Elements along one side of mip `mip` for placement (padding, tail,
/// offsets): addrlib halves mip 0's elements rounding up, which can be one
/// more than [`dim`] for odd sizes.
fn padded_dim(texels: u32, mip: u32, block: u32) -> u32 {
    texels.max(1).div_ceil(block).div_ceil(1 << mip)
}

/// Where one mip lives inside a slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mip {
    /// Size in elements (depth 1 unless the texture is 3D).
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    /// Padded size in elements: whole blocks, or the tail's share of one.
    pub pitch: u32,
    pub rows: u32,
    pub depth_pitch: u32,
    /// Byte offset of its first block in the slice (0 in the tail).
    pub offset: u64,
    /// In the mip tail: byte offset inside the tail block and the element
    /// position the mip starts at.
    pub tail: Option<Tail>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tail {
    pub offset: u32,
    pub x: u32,
    pub y: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub desc: Desc,
    /// Block dimensions in elements (linear: the pitch alignment, 1, 1).
    pub block: [u32; 3],
    /// 3D blocks span `block[2]` depth slices (GFX10 3D `S` and `D` modes).
    pub thick: bool,
    /// Array slices, depth slabs of `block[2]` slices (thick), or depth
    /// slices (thin and linear 3D).
    pub slices: u32,
    /// Bytes of one slice: its whole mip chain.
    pub slice_size: u64,
    pub size: u64,
    pub alignment: u64,
    /// The first mip in the tail; `mips.len()` without one.
    pub first_tail_mip: u32,
    pub mips: Vec<Mip>,
    /// The pipe configuration the XOR modes' addresses follow.
    pub pipes: Pipes,
    /// The base swizzle (addrlib's `pipeBankXor`) of an XOR mode, 0 for the
    /// others: pipe bits, then bank bits, XORed into every block from
    /// address bit 8.
    pub pipe_bank_xor: u32,
    /// The pattern, read by coordinate bit; `None` for linear and the
    /// layouts without addressing.
    flips: Option<Flips>,
    /// `pipe_bank_xor` as it lands in a block's offset.
    xor: u32,
}

const MAX_MIPS: u32 = 16;

/// The largest width, height and depth (or array size) accepted, in texels.
/// GFX10's image descriptors hold at most 16384 texels per side, so no
/// texture the GPU can use is refused. The bound also keeps every size
/// computed below within `u64` (and its `u32` steps), which unchecked
/// values from a title would otherwise overflow.
const MAX_EXTENT: u32 = 1 << 14;

/// 256-byte micro tile dimensions by log2 element size, 2D and 3D.
const BLOCK_256_2D: [[u32; 2]; 5] = [[16, 16], [16, 8], [8, 8], [8, 4], [4, 4]];
const BLOCK_256_3D: [[u32; 3]; 5] = [[8, 4, 8], [4, 4, 8], [4, 4, 4], [4, 2, 4], [2, 2, 4]];
const BLOCK_1K_3D: [[u32; 3]; 5] = [[16, 8, 8], [8, 8, 8], [8, 8, 4], [8, 4, 4], [4, 4, 4]];

impl Layout {
    /// The layout on an Xbox Series X, with base swizzle 0.
    pub fn new(desc: &Desc) -> Result<Layout, Error> {
        Layout::for_gpu(desc, Pipes::SERIES_X, 0)
    }

    /// The layout on a GPU of `pipes`, whose XOR modes take base swizzle
    /// `pipe_bank_xor` (its bits past the configuration's pipe and bank bits
    /// are ignored, as the GPU does).
    pub fn for_gpu(desc: &Desc, pipes: Pipes, pipe_bank_xor: u32) -> Result<Layout, Error> {
        let d = *desc;
        let block_log2 = d.swizzle.block_log2().ok_or(Error::Invalid)?;
        let valid = (1..=MAX_EXTENT).contains(&d.width)
            && (1..=MAX_EXTENT).contains(&d.height)
            && (1..=MAX_EXTENT).contains(&d.depth)
            && (1..=MAX_MIPS).contains(&d.mips)
            && d.element_bytes.is_power_of_two()
            && d.element_bytes <= 16
            && matches!(d.block, 1 | 4)
            && d.samples.is_power_of_two()
            && d.samples <= 8
            && (d.samples == 1
                || (d.block == 1
                    && d.dimension == Dimension::Tex2d
                    && d.mips == 1
                    && matches!(d.swizzle.0, 24 | 27)))
            && (d.dimension != Dimension::Tex1d || (d.height == 1 && d.block == 1))
            && (!d.swizzle.z_order() || (d.block == 1 && d.element_bytes <= 8))
            && match d.dimension {
                Dimension::Tex1d => matches!(d.swizzle.0, 0 | 24 | 27),
                Dimension::Tex2d => true,
                Dimension::Tex3d => matches!(d.swizzle.0, 0 | 5 | 9 | 17 | 21 | 24..=27),
            };
        if !valid {
            return Err(Error::Invalid);
        }
        if block_log2 == 0 {
            Ok(Layout::linear(d, pipes))
        } else {
            Ok(Layout::tiled(d, block_log2, pipes, pipe_bank_xor))
        }
    }

    /// `HwlComputeSurfaceInfoLinear`: rows aligned to 256 bytes, mips packed
    /// smallest first, a 3D texture's depth slices each hold the chain.
    fn linear(d: Desc, pipes: Pipes) -> Layout {
        let bpe = u64::from(d.element_bytes);
        let align = 256 / d.element_bytes;
        let three_d = d.dimension == Dimension::Tex3d;
        let mut mips = vec![];
        let mut offset = 0;
        for i in (0..d.mips).rev() {
            let h = padded_dim(d.height, i, d.block);
            let pitch = padded_dim(d.width, i, d.block).next_multiple_of(align);
            mips.push(Mip {
                width: dim(d.width, i, d.block),
                height: dim(d.height, i, d.block),
                depth: if three_d { dim(d.depth, i, 1) } else { 1 },
                pitch,
                rows: h,
                depth_pitch: if three_d { d.depth } else { 1 },
                offset,
                tail: None,
            });
            offset += u64::from(pitch) * u64::from(h) * bpe;
        }
        mips.reverse();
        Layout {
            desc: d,
            block: [align, 1, 1],
            thick: false,
            slices: d.depth,
            slice_size: offset,
            size: offset * u64::from(d.depth),
            alignment: 256,
            first_tail_mip: d.mips,
            mips,
            pipes,
            pipe_bank_xor: 0,
            flips: None,
            xor: 0,
        }
    }

    fn tiled(d: Desc, block_log2: u32, pipes: Pipes, pipe_bank_xor: u32) -> Layout {
        let element_log2 = d.element_bytes.trailing_zeros();
        let bpe = u64::from(d.element_bytes);
        let block_bytes = 1u64 << block_log2;
        let thick =
            d.dimension == Dimension::Tex3d && (d.swizzle.standard() || d.swizzle.display());
        let block = if thick {
            // ComputeThickBlockDimension
            let amp = (block_log2 - 10) / 3;
            let rest = (block_log2 - 10) % 3;
            let b = BLOCK_1K_3D[element_log2 as usize];
            [
                b[0] << amp,
                b[1] << (amp + rest / 2),
                b[2] << (amp + u32::from(rest != 0)),
            ]
        } else {
            // ComputeThinBlockDimension
            let samples_log2 = d.samples.trailing_zeros();
            let elements_log2 = block_log2 - element_log2 - samples_log2;
            let wide = samples_log2 & 1 == 0 || block_log2 & 1 != 0;
            let w = (elements_log2 + u32::from(wide)) / 2;
            [1 << w, 1 << (elements_log2 - w), 1]
        };
        let slices = d.depth.next_multiple_of(block[2]);
        let three_d = d.dimension == Dimension::Tex3d;
        // Mip depths placed by a thick layout (thin ones store depth as
        // slices).
        let mip_depth = |i: u32| if thick { padded_dim(d.depth, i, 1) } else { 1 };
        let depth_of = |i: u32| if three_d { dim(d.depth, i, 1) } else { 1 };
        let (width, height) = (|i| dim(d.width, i, d.block), |i| dim(d.height, i, d.block));
        let padded = |i| {
            (
                padded_dim(d.width, i, d.block),
                padded_dim(d.height, i, d.block),
            )
        };
        let mut mips = Vec::with_capacity(d.mips as usize);
        let mut first_tail_mip = d.mips;
        let mut slice_size = 0u64;
        if d.mips == 1 {
            mips.push(Mip {
                width: width(0),
                height: height(0),
                depth: depth_of(0),
                pitch: width(0).next_multiple_of(block[0]),
                rows: height(0).next_multiple_of(block[1]),
                depth_pitch: if three_d { slices } else { 1 },
                offset: 0,
                tail: None,
            });
            slice_size =
                u64::from(mips[0].pitch) * u64::from(mips[0].rows) * bpe * u64::from(d.samples);
        } else {
            // GetMipTailDim: the largest mip the tail takes.
            let mut tail_max = block;
            if thick {
                match block_log2 % 3 {
                    0 => tail_max[1] >>= 1,
                    1 => tail_max[0] >>= 1,
                    _ => tail_max[2] >>= 1,
                }
            } else {
                tail_max[0] >>= 1;
            }
            // GetMaxNumMipsInTail; 256-byte blocks have no tail
            // (`ComputeSurfaceInfoMicroTiled`).
            let effective = if thick {
                block_log2 - (block_log2 - 8) / 3
            } else {
                block_log2
            };
            let max_in_tail = match effective {
                8 => 0,
                9..=11 => 1 + (1 << (effective - 9)),
                _ => effective - 4,
            };
            // dsMipmapHtileFix: 8- and 16-bit depth enter the tail as 32-bit.
            let mut fixed = tail_max;
            if d.swizzle.z_order() && element_log2 <= 1 {
                let b = BLOCK_256_2D[element_log2 as usize];
                fixed[0] /= b[0] / BLOCK_256_2D[2][0];
                fixed[1] /= b[1] / BLOCK_256_2D[2][1];
            }
            let mut sizes = vec![];
            for i in 0..d.mips {
                let (w, h) = padded(i);
                if w <= fixed[0] && h <= fixed[1] && d.mips - i <= max_in_tail {
                    first_tail_mip = i;
                    slice_size += block_bytes / u64::from(block[2]);
                    break;
                }
                let pitch = w.next_multiple_of(block[0]);
                let rows = h.next_multiple_of(block[1]);
                let depth = mip_depth(i).next_multiple_of(block[2]);
                let one = u64::from(pitch) * u64::from(rows) * bpe;
                slice_size += one;
                sizes.push(one * u64::from(block[2]));
                mips.push(Mip {
                    width: width(i),
                    height: height(i),
                    depth: depth_of(i),
                    pitch,
                    rows,
                    depth_pitch: if three_d { depth } else { 1 },
                    offset: 0,
                    tail: None,
                });
            }
            // Standard mips from the smallest up, after the tail block.
            let mut offset = if first_tail_mip < d.mips {
                block_bytes
            } else {
                0
            };
            for i in (0..first_tail_mip as usize).rev() {
                mips[i].offset = offset;
                offset += sizes[i];
            }
            let micro = if thick {
                let b = BLOCK_256_3D[element_log2 as usize];
                [b[0], b[1]]
            } else {
                BLOCK_256_2D[element_log2 as usize]
            };
            let (mut pitch, mut rows) = (tail_max[0], tail_max[1]);
            for i in first_tail_mip..d.mips {
                let m = max_in_tail - 1 - (i - first_tail_mip);
                let offset = if m > 6 { 16 << m } else { m << 8 };
                // Address bits 8.. of the offset, odd ones x, even ones y.
                let bits = |from: u32| (0..6).map(|b| ((offset >> (from + 2 * b)) & 1) << b).sum();
                let (mut x, mut y): (u32, u32) = (bits(9), bits(8));
                if block_log2 & 1 != 0 {
                    std::mem::swap(&mut x, &mut y);
                    if element_log2 & 1 != 0 {
                        y = (y << 1) | (x & 1);
                        x >>= 1;
                    }
                }
                mips.push(Mip {
                    width: width(i),
                    height: height(i),
                    depth: depth_of(i),
                    pitch,
                    rows,
                    depth_pitch: if thick {
                        mip_depth(i).next_multiple_of(BLOCK_256_3D[element_log2 as usize][2])
                    } else {
                        1
                    },
                    offset: 0,
                    tail: Some(Tail {
                        offset,
                        x: x * micro[0],
                        y: y * micro[1],
                    }),
                });
                pitch = (pitch >> 1).max(micro[0]);
                rows = (rows >> 1).max(micro[1]);
            }
        }
        // Thick layouts store each depth slab's chain together.
        let slab = if thick { u64::from(block[2]) } else { 1 };
        let slice_size = slice_size * slab;
        let slices = slices / block[2];
        let flips = if d.samples == 1 {
            flips(d.swizzle, thick, element_log2, pipes)
        } else {
            None
        };
        // ComputeSurfaceAddrFromCoordMacroTiled: the pipe bits and the bank
        // bits above them (GetBankXorBits, 2 column bits between), shifted
        // past the 256-byte pipe interleave, inside the block.
        let xor = if d.swizzle.xor() {
            let p = pipes.pipes_log2;
            let banks = block_log2.saturating_sub(8 + p + 2).min(4);
            let mask = ((1 << p) - 1) | (((1 << banks) - 1) << (p + 2));
            ((pipe_bank_xor & mask) << 8) & ((1 << block_log2) - 1)
        } else {
            0
        };
        Layout {
            desc: d,
            block,
            thick,
            slices,
            slice_size,
            size: slice_size * u64::from(slices),
            alignment: block_bytes,
            first_tail_mip,
            mips,
            pipes,
            pipe_bank_xor: if d.swizzle.xor() { pipe_bank_xor } else { 0 },
            flips,
            xor,
        }
    }

    /// Whether [`Layout::offset`] and the copies work for this layout:
    /// every single-sampled GFX10 mode but `4KB_R_X`, which addrlib has no
    /// pattern for.
    ///
    /// shortcut: no addressing for MSAA; titles render those on the host
    /// GPU. Add the sample patterns (`*_2xaa` to `*_8xaa`) when a title
    /// copies one through the CPU.
    pub fn addressable(&self) -> bool {
        self.desc.swizzle == Swizzle::LINEAR || self.flips.is_some()
    }

    /// The slice and the depth inside it for `z` (an array slice or a 3D
    /// depth slice).
    fn split(&self, z: u32) -> (u32, u32) {
        if self.thick {
            (z / self.block[2], z % self.block[2])
        } else {
            (z, 0)
        }
    }

    /// Byte offset of element (`x`, `y`) of mip `mip` in array slice or
    /// depth slice `z`. Coordinates must lie inside the mip.
    pub fn offset(&self, mip: u32, x: u32, y: u32, z: u32) -> Result<u64, Error> {
        let m = self.mips.get(mip as usize).ok_or(Error::Invalid)?;
        let depth = if self.desc.dimension == Dimension::Tex3d {
            m.depth
        } else {
            self.slices
        };
        let inside = x < m.width && y < m.height && z < depth;
        if !inside || !self.addressable() {
            return Err(if inside {
                Error::Unsupported
            } else {
                Error::Invalid
            });
        }
        let (slice, _) = self.split(z);
        let base = u64::from(slice) * self.slice_size + m.offset;
        let Some(flips) = &self.flips else {
            let row = u64::from(y) * u64::from(m.pitch) + u64::from(x);
            return Ok(base + row * u64::from(self.desc.element_bytes));
        };
        let (row, xor) = self.row(flips, m, y, z);
        Ok(base + row + (self.column(flips, m, x) ^ u64::from(xor)))
    }

    /// The part of an address that depends on the row and the slice: whole
    /// blocks, and the bits it XORs into the block offset (y, slice and the
    /// base swizzle). `z` is the array slice or depth slice: thick blocks
    /// take its bits inside the block, the XOR modes its bits above too.
    fn row(&self, flips: &Flips, m: &Mip, y: u32, z: u32) -> (u64, u32) {
        let [bw, bh, _] = self.block;
        let log2 = self.alignment.trailing_zeros();
        // In the tail the pattern of the shifted position gives the mip's
        // offset inside the tail block.
        let y = y + m.tail.map_or(0, |t| t.y);
        let blocks = u64::from(y / bh) * u64::from(m.pitch / bw);
        let xor = flip(&flips[1], y) ^ flip(&flips[2], z) ^ self.xor;
        (blocks << log2, xor)
    }

    /// The part of an address that depends on the column: whole blocks plus
    /// the bits the column flips inside the block. A row's XOR applies to
    /// the low bits alone, so it combines with this by XOR.
    fn column(&self, flips: &Flips, m: &Mip, x: u32) -> u64 {
        let bw = self.block[0];
        let x = x + m.tail.map_or(0, |t| t.x);
        (u64::from(x / bw) << self.alignment.trailing_zeros()) | u64::from(flip(&flips[0], x))
    }

    /// Depth slices a subresource of mip `mip` covers: the mip's depth for
    /// 3D textures, else 1 (one array slice).
    pub fn subresource_depth(&self, mip: u32) -> u32 {
        self.mips.get(mip as usize).map_or(0, |m| m.depth)
    }

    /// The bytes from the texture's start that mip `first` and the smaller
    /// ones take: the smaller a mip, the nearer the start it lies, so a
    /// title that streams textures has memory for the smaller mips only and
    /// another texture right behind them. All of the layout where slices
    /// follow each other (each holds its whole chain).
    pub fn bytes_from(&self, first: u32) -> u64 {
        let whole = first == 0
            || self.slices != 1
            || self.thick
            || self.desc.dimension == Dimension::Tex3d
            || self.desc.samples != 1
            || first >= self.desc.mips;
        if whole {
            return self.size;
        }
        self.mips[first as usize..]
            .iter()
            .map(|m| match m.tail {
                Some(_) => self.alignment,
                None => {
                    m.offset
                        + u64::from(m.pitch)
                            * u64::from(m.rows)
                            * u64::from(self.desc.element_bytes)
                }
            })
            .max()
            .unwrap_or(self.size)
            .min(self.size)
    }

    /// Copies one subresource out of tiled memory (the whole texture,
    /// [`Layout::size`] bytes, or the [`Layout::bytes_from`] of the mip)
    /// into linear rows: mip `mip` of array slice
    /// `slice` (3D: every depth slice of the mip, `slice` 0). Rows are
    /// `row_pitch` bytes apart, depth slices `depth_pitch`.
    pub fn detile(
        &self,
        tiled: &[u8],
        mip: u32,
        slice: u32,
        linear: &mut [u8],
        row_pitch: usize,
        depth_pitch: usize,
    ) -> Result<(), Error> {
        self.walk::<true>(tiled, linear, mip, slice, row_pitch, depth_pitch)
    }

    /// The reverse of [`Layout::detile`]: linear rows into tiled memory.
    pub fn tile(
        &self,
        tiled: &mut [u8],
        mip: u32,
        slice: u32,
        linear: &[u8],
        row_pitch: usize,
        depth_pitch: usize,
    ) -> Result<(), Error> {
        self.walk::<false>(linear, tiled, mip, slice, row_pitch, depth_pitch)
    }

    /// Copies contiguous runs in one direction between the two layouts.
    #[allow(clippy::too_many_arguments)]
    fn walk<const DETILE: bool>(
        &self,
        src: &[u8],
        dst: &mut [u8],
        mip: u32,
        slice: u32,
        row_pitch: usize,
        depth_pitch: usize,
    ) -> Result<(), Error> {
        if detile_avx2_enabled() {
            self.walk_impl::<DETILE, true>(src, dst, mip, slice, row_pitch, depth_pitch)
        } else {
            self.walk_impl::<DETILE, false>(src, dst, mip, slice, row_pitch, depth_pitch)
        }
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn walk_avx2<const DETILE: bool>(
        &self,
        src: &[u8],
        dst: &mut [u8],
        mip: u32,
        slice: u32,
        row_pitch: usize,
        depth_pitch: usize,
    ) -> Result<(), Error> {
        self.walk_impl::<DETILE, true>(src, dst, mip, slice, row_pitch, depth_pitch)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn walk_legacy<const DETILE: bool>(
        &self,
        src: &[u8],
        dst: &mut [u8],
        mip: u32,
        slice: u32,
        row_pitch: usize,
        depth_pitch: usize,
    ) -> Result<(), Error> {
        self.walk_impl::<DETILE, false>(src, dst, mip, slice, row_pitch, depth_pitch)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_impl<const DETILE: bool, const USE_TILE64: bool>(
        &self,
        src: &[u8],
        dst: &mut [u8],
        mip: u32,
        slice: u32,
        row_pitch: usize,
        depth_pitch: usize,
    ) -> Result<(), Error> {
        let m = self.mips.get(mip as usize).ok_or(Error::Invalid)?;
        let depth = m.depth;
        let first = if self.desc.dimension == Dimension::Tex3d {
            if slice != 0 {
                return Err(Error::Invalid);
            }
            0
        } else {
            slice
        };
        if first >= self.slices {
            return Err(Error::Invalid);
        }
        if !self.addressable() {
            return Err(Error::Unsupported);
        }
        let n = self.desc.element_bytes as usize;
        let bytes = m.width as usize * n;
        let slice_bytes = (m.height as usize - 1)
            .checked_mul(row_pitch)
            .and_then(|offset| offset.checked_add(bytes))
            .ok_or(Error::TooSmall)?;

        // Multiple depth slices must not overwrite each other.
        if depth > 1 && depth_pitch < slice_bytes {
            return Err(Error::TooSmall);
        }

        let need = (depth as usize - 1)
            .checked_mul(depth_pitch)
            .and_then(|offset| offset.checked_add(slice_bytes))
            .ok_or(Error::TooSmall)?;
        let (tiled_len, linear_len) = if DETILE {
            (src.len(), dst.len())
        } else {
            (dst.len(), src.len())
        };
        let tiled_need = if DETILE {
            self.bytes_from(mip)
        } else {
            self.size
        };
        if tiled_len < tiled_need as usize || linear_len < need || row_pitch < bytes {
            return Err(Error::TooSmall);
        }
        if USE_TILE64
            && try_walk_64kb_tiles::<DETILE>(
                self,
                src,
                dst,
                m,
                first,
                depth,
                row_pitch,
                depth_pitch,
            )
        {
            return Ok(());
        }
        // The row and slice add whole blocks to every column and XOR the same
        // bits into each block offset, so the same runs repeat on every row,
        // including mip tails: no run reaches the lowest bit a row may flip,
        // since that bit is the row's own, which no column sets (checked for
        // every pattern by `rows_flip_a_low_bit_of_their_own`).
        let mut runs = Vec::new();
        if let Some(flips) = &self.flips {
            let mut first_linear = 0;
            let mut first_tiled = self.column(flips, m, 0) as usize;
            for x in 1..m.width {
                let offset = self.column(flips, m, x) as usize;
                let at = x as usize * n;
                if offset != first_tiled + (at - first_linear) {
                    runs.push((first_tiled, first_linear, at - first_linear));
                    first_tiled = offset;
                    first_linear = at;
                }
            }
            runs.push((first_tiled, first_linear, bytes - first_linear));
        }
        // A mip can end partway through the last run. Check the other runs
        // once so each row can copy them as fixed-size chunks.
        let (body, last) = runs.split_at(runs.len().saturating_sub(1));
        let chunk_size = body.first().map(|run| run.2).filter(|&size| {
            body.iter()
                .all(|&(offset, _, len)| len == size && offset.is_multiple_of(size))
        });
        for z in 0..depth {
            let (s, _) = self.split(first + z);
            let base = u64::from(s) * self.slice_size + m.offset;
            for y in 0..m.height {
                let linear_row = z as usize * depth_pitch + y as usize * row_pitch;
                let Some(flips) = &self.flips else {
                    let tiled_row = base + u64::from(y) * u64::from(m.pitch) * n as u64;
                    copy_run::<DETILE>(src, dst, tiled_row as usize, linear_row, bytes);
                    continue;
                };
                let (row, xor) = self.row(flips, m, y, first + z);
                let mut tiled_row = (base + row) as usize;
                let columns = flips[0].iter().fold(0, |a, &f| a | f);
                if xor & columns == 0 {
                    // No column sets the bits the row flips: they add.
                    tiled_row += xor as usize;
                }
                if xor & columns != 0 {
                    // XOR modes: the row flips bits the columns set too.
                    for &(tiled, linear, len) in &runs {
                        copy_run::<DETILE>(
                            src,
                            dst,
                            tiled_row + (tiled ^ xor as usize),
                            linear_row + linear,
                            len,
                        );
                    }
                } else {
                    match chunk_size {
                        Some(8) if tiled_row.is_multiple_of(8) => {
                            copy_runs::<8, DETILE>(src, dst, body, tiled_row, linear_row)
                        }
                        Some(16) if tiled_row.is_multiple_of(16) => {
                            copy_runs::<16, DETILE>(src, dst, body, tiled_row, linear_row)
                        }
                        Some(32) if tiled_row.is_multiple_of(32) => {
                            copy_runs::<32, DETILE>(src, dst, body, tiled_row, linear_row)
                        }
                        _ => copy_runs::<0, DETILE>(src, dst, body, tiled_row, linear_row),
                    }
                    copy_runs::<0, DETILE>(src, dst, last, tiled_row, linear_row);
                }
            }
        }
        Ok(())
    }
}

fn copy_run<const DETILE: bool>(
    src: &[u8],
    dst: &mut [u8],
    tiled: usize,
    linear: usize,
    len: usize,
) {
    let (from, to) = if DETILE {
        (tiled, linear)
    } else {
        (linear, tiled)
    };
    dst[to..][..len].copy_from_slice(&src[from..][..len]);
}

/// A row of equal runs is contiguous in linear memory. Treat it as a
/// slice of arrays so only the tiled chunk needs a bounds check per copy.
/// Use the byte ranges for irregular runs and the last run of each row.
fn copy_runs<const N: usize, const DETILE: bool>(
    src: &[u8],
    dst: &mut [u8],
    runs: &[(usize, usize, usize)],
    tiled_row: usize,
    linear_row: usize,
) {
    if N == 0 {
        for &(tiled, linear, len) in runs {
            copy_run::<DETILE>(src, dst, tiled_row + tiled, linear_row + linear, len);
        }
    } else if DETILE {
        let tiled = src.as_chunks::<N>().0;
        let linear = dst[linear_row..][..runs.len() * N].as_chunks_mut::<N>().0;
        for (out, &(offset, ..)) in linear.iter_mut().zip(runs) {
            *out = tiled[(tiled_row + offset) / N];
        }
    } else {
        let tiled = dst.as_chunks_mut::<N>().0;
        let linear = src[linear_row..][..runs.len() * N].as_chunks::<N>().0;
        for (input, &(offset, ..)) in linear.iter().zip(runs) {
            tiled[(tiled_row + offset) / N] = *input;
        }
    }
}

/// What a DXGI format stores per element: bytes, texels per element side
/// (4 for block compression), and whether its stencil is a second plane
/// (the GPU keeps depth and stencil apart).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Format {
    pub bytes: u32,
    pub block: u32,
    pub stencil: bool,
}

/// By DXGI format number. `None` for 96-bit, 1-bit, packed 4:2:2 and video
/// formats.
///
/// shortcut: those formats have no layout here; add them when a title uses
/// one.
fn parse_detile_avx2_switch(val: Option<&str>) -> bool {
    val.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Opt-in 64 KiB BCn AVX2 detile/tile fast path (`VICTORY_DETILE_AVX2=1`, default OFF).
pub fn detile_avx2_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| parse_detile_avx2_switch(std::env::var("VICTORY_DETILE_AVX2").ok().as_deref()))
}

/// Zero-allocation stack plan for 64 KiB AVX2 detiling/tiling
/// (`SW_64KB_S`, `SW_64KB_D`, `SW_64KB_S_T`, `SW_64KB_D_T`, `SW_64KB_Z_X`,
/// `SW_64KB_S_X`, `SW_64KB_D_X`, `SW_64KB_R_X`).
///
/// Key optimizations over the generic path:
/// - Zero heap allocations: builds intra-tile column offsets (`<= 64` `u16`s),
///   row XOR table (`<= 128` `u16`s), and tile-column XORs directly on the stack
///   using the precomputed GF(2) pattern cache.
/// - Works uniformly across BOTH non-XOR (`SW_64KB_S`, `SW_64KB_D`) and XOR
///   (`SW_64KB_R_X`, `SW_64KB_S_X`, `SW_64KB_D_X`, `SW_64KB_Z_X`) modes on
///   both Series X and Series S, and on both default and `VICTORY_DSTORAGE_FAST` paths.
/// - Processes consecutive row pairs `(y, y+1)` sequentially across tile columns
///   `bx = 0..num_tiles_x`, keeping destination writes 100% sequential across
///   just 2 write streams (ideal for L1d/dTLB and D3D12 write-combined upload
///   heaps) while reading both halves of every 64-byte micro-tile cache line
///   in a single visit:
///   - `chunk == 32` (`SW_64KB_D`/`D_X`/`R_X`/`Z_X` 16B BC2/3/5/6H/7): adjacent
///     pair `(o ^ x0, (o ^ x0) + 32)` -> two 256-bit AVX2 loads from the same
///     64B cache line with a single address calculation.
///   - `chunk == 16` (`SW_64KB_S`/`S_X` 8B/16B, `SW_64KB_D`/`D_X`/`R_X` 8B BC1/4):
///     adjacent pair `(o ^ x0, (o ^ x0) + 16)` -> ONE 256-bit AVX2 load fetches
///     both rows, transposed in-register via `vperm2i128` (`0x20` / `0x31`) into
///     two 256-bit AVX2 stores (2x fewer load uops, zero split-line loads).
#[allow(clippy::too_many_arguments)]
fn try_walk_64kb_tiles<const DETILE: bool>(
    layout: &Layout,
    src: &[u8],
    dst: &mut [u8],
    m: &Mip,
    first: u32,
    depth: u32,
    row_pitch: usize,
    depth_pitch: usize,
) -> bool {
    const TILE_BYTES: usize = 65536;
    const MAX_RUNS: usize = 128;
    const MAX_BH: usize = 128;

    if layout.alignment as usize != TILE_BYTES || m.tail.is_some() {
        return false;
    }
    let Some(flips) = &layout.flips else {
        return false;
    };
    let n = layout.desc.element_bytes as usize;
    let [bw, bh, _] = layout.block;
    if !matches!(n, 4 | 8 | 16) || (bh as usize) > MAX_BH || (bw as usize) * n > 1024 {
        return false;
    }

    let prefix_xor = |axis: &[u32; COORD_BITS]| -> [u32; COORD_BITS] {
        let mut out = [0u32; COORD_BITS];
        let mut acc = 0u32;
        for (slot, &bit_flip) in out.iter_mut().zip(axis.iter()) {
            acc ^= bit_flip;
            *slot = acc;
        }
        out
    };
    let prefix_x = prefix_xor(&flips[0]);
    let prefix_y = prefix_xor(&flips[1]);

    // Build full-tile column offsets (x_local in 0..bw) on the stack.
    let mut full_cols = [0u16; MAX_RUNS];
    let mut full_len = 0usize;
    let mut chunk = 0usize;
    let mut col_or = 0u16;
    {
        let mut x_flip = 0u32;
        let mut first_lin = 0usize;
        let mut first_tiled = 0usize;
        for x in 1..bw {
            let tz = (x - 1).trailing_ones() as usize;
            x_flip ^= prefix_x[tz];
            let off = x_flip as usize;
            let at = x as usize * n;
            if off != first_tiled + (at - first_lin) {
                let run_len = at - first_lin;
                if chunk == 0 {
                    if !matches!(run_len, 8 | 16 | 32 | 64) {
                        return false;
                    }
                    chunk = run_len;
                } else if run_len != chunk {
                    return false;
                }
                if first_tiled >= TILE_BYTES
                    || (first_tiled & (chunk - 1)) != 0
                    || full_len >= MAX_RUNS
                {
                    return false;
                }
                full_cols[full_len] = first_tiled as u16;
                col_or |= first_tiled as u16;
                full_len += 1;
                first_tiled = off;
                first_lin = at;
            }
        }
        let tile_row_bytes = bw as usize * n;
        let last_len = tile_row_bytes - first_lin;
        if chunk == 0 {
            if !matches!(last_len, 8 | 16 | 32 | 64) {
                return false;
            }
            chunk = last_len;
        } else if last_len != chunk {
            return false;
        }
        if first_tiled >= TILE_BYTES || (first_tiled & (chunk - 1)) != 0 || full_len >= MAX_RUNS {
            return false;
        }
        full_cols[full_len] = first_tiled as u16;
        col_or |= first_tiled as u16;
        full_len += 1;
    }

    // Build intra-tile row XOR table (y_local in 0..bh) on the stack.
    let mut y_local_flips = [0u16; MAX_BH];
    let mut y_local_or = 0u32;
    {
        let mut y_flip = 0u32;
        for y in 0..bh {
            if y != 0 {
                let tz = (y - 1).trailing_ones() as usize;
                y_flip ^= prefix_y[tz];
            }
            if y_flip >= TILE_BYTES as u32 {
                return false;
            }
            y_local_flips[y as usize] = y_flip as u16;
            y_local_or |= y_flip;
        }
    }

    // Upper-bound OR of all tile-coordinate XOR bits (bx >= 1, by >= 1).
    let bw_shift = bw.trailing_zeros();
    let bh_shift = bh.trailing_zeros();
    let mut bx_by_or = 0u32;
    for k in (bw_shift as usize)..COORD_BITS {
        bx_by_or |= flips[0][k];
    }
    for k in (bh_shift as usize)..COORD_BITS {
        bx_by_or |= flips[1][k];
    }
    let static_xor_or = y_local_or | bx_by_or | layout.xor;
    if static_xor_or >= TILE_BYTES as u32 || (static_xor_or & (chunk as u32 - 1)) != 0 {
        return false;
    }

    let tiled_len = if DETILE { src.len() } else { dst.len() };
    let pitch_blocks = (m.pitch >> bw_shift) as usize;
    let full_tiles_x = (m.width >> bw_shift) as usize;
    let rem_x = (m.width & (bw - 1)) as usize;
    let num_tiles_x = full_tiles_x + usize::from(rem_x != 0);
    let num_tiles_y = (m.height as usize).div_ceil(bh as usize);
    if num_tiles_x == 0 || num_tiles_y == 0 || num_tiles_x > pitch_blocks {
        return false;
    }

    let rem_bytes = rem_x * n;
    let partial_full_chunks = rem_bytes / chunk;
    let partial_tail_len = rem_bytes % chunk;
    let partial_tail_lin = partial_full_chunks * chunk;
    let partial_tail_off = if partial_tail_len > 0 {
        if partial_full_chunks >= full_len {
            return false;
        }
        full_cols[partial_full_chunks] as usize
    } else {
        0
    };
    if partial_tail_len > 0 {
        let la = partial_tail_len.next_power_of_two();
        if la > TILE_BYTES
            || (static_xor_or & (la as u32 - 1)) != 0
            || (partial_tail_off & (la - 1)) + partial_tail_len > la
        {
            return false;
        }
    }

    let tiles_span_bytes = match (num_tiles_y - 1)
        .checked_mul(pitch_blocks)
        .and_then(|v| v.checked_add(num_tiles_x))
        .and_then(|v| v.checked_shl(16))
    {
        Some(v) => v,
        None => return false,
    };
    for z in 0..depth {
        let (s, _) = layout.split(first + z);
        let base = (u64::from(s) * layout.slice_size + m.offset) as usize;
        if base
            .checked_add(tiles_span_bytes)
            .is_none_or(|end| end > tiled_len)
        {
            return false;
        }
        let z_flip = flip(&flips[2], first + z);
        let z_xor = z_flip ^ layout.xor;
        if z_xor >= TILE_BYTES as u32 || (z_xor & (chunk as u32 - 1)) != 0 {
            return false;
        }
        if partial_tail_len > 0 {
            let la = partial_tail_len.next_power_of_two();
            if (z_xor & (la as u32 - 1)) != 0 {
                return false;
            }
        }
    }

    // Precompute bx_flips on the stack for up to 256 tile columns (up to 16384 elements wide).
    let mut bx_flips = [0u16; 256];
    if num_tiles_x > bx_flips.len() {
        return false;
    }
    for (bx, slot) in bx_flips[..num_tiles_x].iter_mut().enumerate() {
        *slot = flip(&flips[0], (bx as u32) << bw_shift) as u16;
    }

    let full_cols_slice = &full_cols[..full_len];
    let partial_cols_slice = &full_cols[..partial_full_chunks];
    let tile_row_bytes = bw as usize * n;

    for z in 0..depth {
        let (s, _) = layout.split(first + z);
        let base = (u64::from(s) * layout.slice_size + m.offset) as usize;
        let z_xor = flip(&flips[2], first + z) ^ layout.xor;
        let z_lin = z as usize * depth_pitch;

        for by in 0..num_tiles_y {
            let y_start = by * bh as usize;
            let y_count = (m.height as usize - y_start).min(bh as usize);
            let by_flip = flip(&flips[1], (by as u32) << bh_shift);
            let row_tile_base = base + ((by * pitch_blocks) << 16);
            let by_z_xor = (by_flip ^ z_xor) as u16;

            let mut yl = 0usize;
            while yl + 2 <= y_count {
                let yf0 = y_local_flips[yl] ^ by_z_xor;
                let yf1 = y_local_flips[yl + 1] ^ by_z_xor;
                let lr0 = z_lin + (y_start + yl) * row_pitch;
                let lr1 = lr0 + row_pitch;

                for bx in 0..full_tiles_x {
                    let tile_base = row_tile_base + (bx << 16);
                    let bxf = bx_flips[bx];
                    let x0 = (yf0 ^ bxf) as usize;
                    let x1 = (yf1 ^ bxf) as usize;
                    let lx = bx * tile_row_bytes;
                    // SAFETY: upfront bounds & alignment proof guarantees all reads/writes are in-bounds.
                    unsafe {
                        if DETILE {
                            detile_2rows_in_tile_64kb(
                                src.as_ptr().add(tile_base),
                                dst.as_mut_ptr().add(lr0 + lx),
                                dst.as_mut_ptr().add(lr1 + lx),
                                full_cols_slice,
                                col_or,
                                x0,
                                x1,
                                chunk,
                            );
                        } else {
                            tile_2rows_in_tile_64kb(
                                src.as_ptr().add(lr0 + lx),
                                src.as_ptr().add(lr1 + lx),
                                dst.as_mut_ptr().add(tile_base),
                                full_cols_slice,
                                col_or,
                                x0,
                                x1,
                                chunk,
                            );
                        }
                    }
                }

                if rem_x != 0 {
                    let bx = full_tiles_x;
                    let tile_base = row_tile_base + (bx << 16);
                    let bxf = bx_flips[bx];
                    let x0 = (yf0 ^ bxf) as usize;
                    let x1 = (yf1 ^ bxf) as usize;
                    let lx = bx * tile_row_bytes;
                    unsafe {
                        if DETILE {
                            if !partial_cols_slice.is_empty() {
                                detile_2rows_in_tile_64kb(
                                    src.as_ptr().add(tile_base),
                                    dst.as_mut_ptr().add(lr0 + lx),
                                    dst.as_mut_ptr().add(lr1 + lx),
                                    partial_cols_slice,
                                    col_or,
                                    x0,
                                    x1,
                                    chunk,
                                );
                            }
                            if partial_tail_len > 0 {
                                let tp = src.as_ptr().add(tile_base);
                                std::ptr::copy_nonoverlapping(
                                    tp.add(partial_tail_off ^ x0),
                                    dst.as_mut_ptr().add(lr0 + lx + partial_tail_lin),
                                    partial_tail_len,
                                );
                                std::ptr::copy_nonoverlapping(
                                    tp.add(partial_tail_off ^ x1),
                                    dst.as_mut_ptr().add(lr1 + lx + partial_tail_lin),
                                    partial_tail_len,
                                );
                            }
                        } else {
                            if !partial_cols_slice.is_empty() {
                                tile_2rows_in_tile_64kb(
                                    src.as_ptr().add(lr0 + lx),
                                    src.as_ptr().add(lr1 + lx),
                                    dst.as_mut_ptr().add(tile_base),
                                    partial_cols_slice,
                                    col_or,
                                    x0,
                                    x1,
                                    chunk,
                                );
                            }
                            if partial_tail_len > 0 {
                                let tp = dst.as_mut_ptr().add(tile_base);
                                std::ptr::copy_nonoverlapping(
                                    src.as_ptr().add(lr0 + lx + partial_tail_lin),
                                    tp.add(partial_tail_off ^ x0),
                                    partial_tail_len,
                                );
                                std::ptr::copy_nonoverlapping(
                                    src.as_ptr().add(lr1 + lx + partial_tail_lin),
                                    tp.add(partial_tail_off ^ x1),
                                    partial_tail_len,
                                );
                            }
                        }
                    }
                }
                yl += 2;
            }

            while yl < y_count {
                let yf0 = y_local_flips[yl] ^ by_z_xor;
                let lr0 = z_lin + (y_start + yl) * row_pitch;
                for bx in 0..full_tiles_x {
                    let tile_base = row_tile_base + (bx << 16);
                    let x0 = (yf0 ^ bx_flips[bx]) as usize;
                    let lx = bx * tile_row_bytes;
                    unsafe {
                        if DETILE {
                            detile_1row_in_tile_64kb(
                                src.as_ptr().add(tile_base),
                                dst.as_mut_ptr().add(lr0 + lx),
                                full_cols_slice,
                                x0,
                                chunk,
                            );
                        } else {
                            tile_1row_in_tile_64kb(
                                src.as_ptr().add(lr0 + lx),
                                dst.as_mut_ptr().add(tile_base),
                                full_cols_slice,
                                x0,
                                chunk,
                            );
                        }
                    }
                }
                if rem_x != 0 {
                    let bx = full_tiles_x;
                    let tile_base = row_tile_base + (bx << 16);
                    let x0 = (yf0 ^ bx_flips[bx]) as usize;
                    let lx = bx * tile_row_bytes;
                    unsafe {
                        if DETILE {
                            if !partial_cols_slice.is_empty() {
                                detile_1row_in_tile_64kb(
                                    src.as_ptr().add(tile_base),
                                    dst.as_mut_ptr().add(lr0 + lx),
                                    partial_cols_slice,
                                    x0,
                                    chunk,
                                );
                            }
                            if partial_tail_len > 0 {
                                std::ptr::copy_nonoverlapping(
                                    src.as_ptr().add(tile_base + (partial_tail_off ^ x0)),
                                    dst.as_mut_ptr().add(lr0 + lx + partial_tail_lin),
                                    partial_tail_len,
                                );
                            }
                        } else {
                            if !partial_cols_slice.is_empty() {
                                tile_1row_in_tile_64kb(
                                    src.as_ptr().add(lr0 + lx),
                                    dst.as_mut_ptr().add(tile_base),
                                    partial_cols_slice,
                                    x0,
                                    chunk,
                                );
                            }
                            if partial_tail_len > 0 {
                                std::ptr::copy_nonoverlapping(
                                    src.as_ptr().add(lr0 + lx + partial_tail_lin),
                                    dst.as_mut_ptr().add(tile_base + (partial_tail_off ^ x0)),
                                    partial_tail_len,
                                );
                            }
                        }
                    }
                }
                yl += 1;
            }
        }
    }

    true
}

#[allow(clippy::too_many_arguments)]
#[inline]
unsafe fn detile_2rows_in_tile_64kb(
    tile_ptr: *const u8,
    d0: *mut u8,
    d1: *mut u8,
    col_offsets: &[u16],
    col_or: u16,
    x0: usize,
    x1: usize,
    chunk: usize,
) {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    {
        unsafe {
            detile_2rows_in_tile_64kb_avx2(tile_ptr, d0, d1, col_offsets, col_or, x0, x1, chunk);
        }
        return;
    }
    #[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
    if std::arch::is_x86_feature_detected!("avx2") {
        unsafe {
            detile_2rows_in_tile_64kb_avx2(tile_ptr, d0, d1, col_offsets, col_or, x0, x1, chunk);
        }
        return;
    }
    #[allow(unreachable_code)]
    {
        let _ = col_or;
        let (mut d0, mut d1) = (d0, d1);
        unsafe {
            for &off in col_offsets {
                let o = off as usize;
                std::ptr::copy_nonoverlapping(tile_ptr.add(o ^ x0), d0, chunk);
                std::ptr::copy_nonoverlapping(tile_ptr.add(o ^ x1), d1, chunk);
                d0 = d0.add(chunk);
                d1 = d1.add(chunk);
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn detile_2rows_in_tile_64kb_avx2(
    tile_ptr: *const u8,
    mut d0: *mut u8,
    mut d1: *mut u8,
    col_offsets: &[u16],
    col_or: u16,
    x0: usize,
    x1: usize,
    chunk: usize,
) {
    use std::arch::x86_64::*;
    unsafe {
        let len = col_offsets.len();
        match chunk {
            32 => {
                if (col_or & 0x20) == 0 && (x0 & 0x20) == 0 && x1 == (x0 | 0x20) {
                    for &off in col_offsets {
                        let s = tile_ptr.add((off as usize) ^ x0);
                        let v0 = _mm256_loadu_si256(s.cast());
                        let v1 = _mm256_loadu_si256(s.add(32).cast());
                        _mm256_storeu_si256(d0.cast(), v0);
                        _mm256_storeu_si256(d1.cast(), v1);
                        d0 = d0.add(32);
                        d1 = d1.add(32);
                    }
                } else {
                    for &off in col_offsets {
                        let o = off as usize;
                        let v0 = _mm256_loadu_si256(tile_ptr.add(o ^ x0).cast());
                        let v1 = _mm256_loadu_si256(tile_ptr.add(o ^ x1).cast());
                        _mm256_storeu_si256(d0.cast(), v0);
                        _mm256_storeu_si256(d1.cast(), v1);
                        d0 = d0.add(32);
                        d1 = d1.add(32);
                    }
                }
            }
            16 => {
                let mut i = 0usize;
                if (col_or & 0x10) == 0 && (x0 & 0x10) == 0 && x1 == (x0 | 0x10) {
                    while i + 2 <= len {
                        let o0 = *col_offsets.get_unchecked(i) as usize;
                        let o1 = *col_offsets.get_unchecked(i + 1) as usize;
                        let v0 = _mm256_loadu_si256(tile_ptr.add(o0 ^ x0).cast());
                        let v1 = _mm256_loadu_si256(tile_ptr.add(o1 ^ x0).cast());
                        let r0 = _mm256_permute2x128_si256::<0x20>(v0, v1);
                        let r1 = _mm256_permute2x128_si256::<0x31>(v0, v1);
                        _mm256_storeu_si256(d0.cast(), r0);
                        _mm256_storeu_si256(d1.cast(), r1);
                        d0 = d0.add(32);
                        d1 = d1.add(32);
                        i += 2;
                    }
                    if i < len {
                        let o = *col_offsets.get_unchecked(i) as usize;
                        let v = _mm256_loadu_si256(tile_ptr.add(o ^ x0).cast());
                        _mm_storeu_si128(d0.cast(), _mm256_castsi256_si128(v));
                        _mm_storeu_si128(d1.cast(), _mm256_extracti128_si256::<1>(v));
                    }
                } else {
                    while i + 2 <= len {
                        let o0 = *col_offsets.get_unchecked(i) as usize;
                        let o1 = *col_offsets.get_unchecked(i + 1) as usize;
                        let a0 = _mm_loadu_si128(tile_ptr.add(o0 ^ x0).cast());
                        let a1 = _mm_loadu_si128(tile_ptr.add(o1 ^ x0).cast());
                        let b0 = _mm_loadu_si128(tile_ptr.add(o0 ^ x1).cast());
                        let b1 = _mm_loadu_si128(tile_ptr.add(o1 ^ x1).cast());
                        _mm256_storeu_si256(d0.cast(), _mm256_set_m128i(a1, a0));
                        _mm256_storeu_si256(d1.cast(), _mm256_set_m128i(b1, b0));
                        d0 = d0.add(32);
                        d1 = d1.add(32);
                        i += 2;
                    }
                    if i < len {
                        let o = *col_offsets.get_unchecked(i) as usize;
                        _mm_storeu_si128(d0.cast(), _mm_loadu_si128(tile_ptr.add(o ^ x0).cast()));
                        _mm_storeu_si128(d1.cast(), _mm_loadu_si128(tile_ptr.add(o ^ x1).cast()));
                    }
                }
            }
            64 => {
                for &off in col_offsets {
                    let o = off as usize;
                    let s0 = tile_ptr.add(o ^ x0);
                    let s1 = tile_ptr.add(o ^ x1);
                    let a0 = _mm256_loadu_si256(s0.cast());
                    let a1 = _mm256_loadu_si256(s0.add(32).cast());
                    let b0 = _mm256_loadu_si256(s1.cast());
                    let b1 = _mm256_loadu_si256(s1.add(32).cast());
                    _mm256_storeu_si256(d0.cast(), a0);
                    _mm256_storeu_si256(d0.add(32).cast(), a1);
                    _mm256_storeu_si256(d1.cast(), b0);
                    _mm256_storeu_si256(d1.add(32).cast(), b1);
                    d0 = d0.add(64);
                    d1 = d1.add(64);
                }
            }
            8 => {
                let mut i = 0usize;
                if (col_or & 0x08) == 0 && (x0 & 0x08) == 0 && x1 == (x0 | 0x08) {
                    while i + 4 <= len {
                        let o0 = *col_offsets.get_unchecked(i) as usize;
                        let o1 = *col_offsets.get_unchecked(i + 1) as usize;
                        let o2 = *col_offsets.get_unchecked(i + 2) as usize;
                        let o3 = *col_offsets.get_unchecked(i + 3) as usize;
                        let p0 = _mm_loadu_si128(tile_ptr.add(o0 ^ x0).cast());
                        let p1 = _mm_loadu_si128(tile_ptr.add(o1 ^ x0).cast());
                        let p2 = _mm_loadu_si128(tile_ptr.add(o2 ^ x0).cast());
                        let p3 = _mm_loadu_si128(tile_ptr.add(o3 ^ x0).cast());
                        let r0_lo = _mm_unpacklo_epi64(p0, p1);
                        let r1_lo = _mm_unpackhi_epi64(p0, p1);
                        let r0_hi = _mm_unpacklo_epi64(p2, p3);
                        let r1_hi = _mm_unpackhi_epi64(p2, p3);
                        _mm256_storeu_si256(d0.cast(), _mm256_set_m128i(r0_hi, r0_lo));
                        _mm256_storeu_si256(d1.cast(), _mm256_set_m128i(r1_hi, r1_lo));
                        d0 = d0.add(32);
                        d1 = d1.add(32);
                        i += 4;
                    }
                } else {
                    while i + 4 <= len {
                        let o0 = *col_offsets.get_unchecked(i) as usize;
                        let o1 = *col_offsets.get_unchecked(i + 1) as usize;
                        let o2 = *col_offsets.get_unchecked(i + 2) as usize;
                        let o3 = *col_offsets.get_unchecked(i + 3) as usize;
                        let a0 = tile_ptr.add(o0 ^ x0).cast::<i64>().read_unaligned();
                        let a1 = tile_ptr.add(o1 ^ x0).cast::<i64>().read_unaligned();
                        let a2 = tile_ptr.add(o2 ^ x0).cast::<i64>().read_unaligned();
                        let a3 = tile_ptr.add(o3 ^ x0).cast::<i64>().read_unaligned();
                        let b0 = tile_ptr.add(o0 ^ x1).cast::<i64>().read_unaligned();
                        let b1 = tile_ptr.add(o1 ^ x1).cast::<i64>().read_unaligned();
                        let b2 = tile_ptr.add(o2 ^ x1).cast::<i64>().read_unaligned();
                        let b3 = tile_ptr.add(o3 ^ x1).cast::<i64>().read_unaligned();
                        _mm256_storeu_si256(d0.cast(), _mm256_set_epi64x(a3, a2, a1, a0));
                        _mm256_storeu_si256(d1.cast(), _mm256_set_epi64x(b3, b2, b1, b0));
                        d0 = d0.add(32);
                        d1 = d1.add(32);
                        i += 4;
                    }
                }
                while i < len {
                    let o = *col_offsets.get_unchecked(i) as usize;
                    d0.cast::<u64>()
                        .write_unaligned(tile_ptr.add(o ^ x0).cast::<u64>().read_unaligned());
                    d1.cast::<u64>()
                        .write_unaligned(tile_ptr.add(o ^ x1).cast::<u64>().read_unaligned());
                    d0 = d0.add(8);
                    d1 = d1.add(8);
                    i += 1;
                }
            }
            _ => {
                for &off in col_offsets {
                    let o = off as usize;
                    std::ptr::copy_nonoverlapping(tile_ptr.add(o ^ x0), d0, chunk);
                    std::ptr::copy_nonoverlapping(tile_ptr.add(o ^ x1), d1, chunk);
                    d0 = d0.add(chunk);
                    d1 = d1.add(chunk);
                }
            }
        }
    }
}

#[inline]
unsafe fn detile_1row_in_tile_64kb(
    tile_ptr: *const u8,
    mut d0: *mut u8,
    col_offsets: &[u16],
    x0: usize,
    chunk: usize,
) {
    unsafe {
        for &off in col_offsets {
            std::ptr::copy_nonoverlapping(tile_ptr.add((off as usize) ^ x0), d0, chunk);
            d0 = d0.add(chunk);
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
unsafe fn tile_2rows_in_tile_64kb(
    s0: *const u8,
    s1: *const u8,
    tile_ptr: *mut u8,
    col_offsets: &[u16],
    col_or: u16,
    x0: usize,
    x1: usize,
    chunk: usize,
) {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    {
        unsafe {
            tile_2rows_in_tile_64kb_avx2(s0, s1, tile_ptr, col_offsets, col_or, x0, x1, chunk);
        }
        return;
    }
    #[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
    if std::arch::is_x86_feature_detected!("avx2") {
        unsafe {
            tile_2rows_in_tile_64kb_avx2(s0, s1, tile_ptr, col_offsets, col_or, x0, x1, chunk);
        }
        return;
    }
    #[allow(unreachable_code)]
    {
        let _ = col_or;
        let (mut s0, mut s1) = (s0, s1);
        unsafe {
            for &off in col_offsets {
                let o = off as usize;
                std::ptr::copy_nonoverlapping(s0, tile_ptr.add(o ^ x0), chunk);
                std::ptr::copy_nonoverlapping(s1, tile_ptr.add(o ^ x1), chunk);
                s0 = s0.add(chunk);
                s1 = s1.add(chunk);
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn tile_2rows_in_tile_64kb_avx2(
    mut s0: *const u8,
    mut s1: *const u8,
    tile_ptr: *mut u8,
    col_offsets: &[u16],
    col_or: u16,
    x0: usize,
    x1: usize,
    chunk: usize,
) {
    use std::arch::x86_64::*;
    unsafe {
        let len = col_offsets.len();
        match chunk {
            32 => {
                if (col_or & 0x20) == 0 && (x0 & 0x20) == 0 && x1 == (x0 | 0x20) {
                    for &off in col_offsets {
                        let d = tile_ptr.add((off as usize) ^ x0);
                        let v0 = _mm256_loadu_si256(s0.cast());
                        let v1 = _mm256_loadu_si256(s1.cast());
                        _mm256_storeu_si256(d.cast(), v0);
                        _mm256_storeu_si256(d.add(32).cast(), v1);
                        s0 = s0.add(32);
                        s1 = s1.add(32);
                    }
                } else {
                    for &off in col_offsets {
                        let o = off as usize;
                        let v0 = _mm256_loadu_si256(s0.cast());
                        let v1 = _mm256_loadu_si256(s1.cast());
                        _mm256_storeu_si256(tile_ptr.add(o ^ x0).cast(), v0);
                        _mm256_storeu_si256(tile_ptr.add(o ^ x1).cast(), v1);
                        s0 = s0.add(32);
                        s1 = s1.add(32);
                    }
                }
            }
            16 => {
                let mut i = 0usize;
                if (col_or & 0x10) == 0 && (x0 & 0x10) == 0 && x1 == (x0 | 0x10) {
                    while i + 2 <= len {
                        let o0 = *col_offsets.get_unchecked(i) as usize;
                        let o1 = *col_offsets.get_unchecked(i + 1) as usize;
                        let r0 = _mm256_loadu_si256(s0.cast());
                        let r1 = _mm256_loadu_si256(s1.cast());
                        let v0 = _mm256_permute2x128_si256::<0x20>(r0, r1);
                        let v1 = _mm256_permute2x128_si256::<0x31>(r0, r1);
                        _mm256_storeu_si256(tile_ptr.add(o0 ^ x0).cast(), v0);
                        _mm256_storeu_si256(tile_ptr.add(o1 ^ x0).cast(), v1);
                        s0 = s0.add(32);
                        s1 = s1.add(32);
                        i += 2;
                    }
                    if i < len {
                        let o = *col_offsets.get_unchecked(i) as usize;
                        let a = _mm_loadu_si128(s0.cast());
                        let b = _mm_loadu_si128(s1.cast());
                        _mm256_storeu_si256(tile_ptr.add(o ^ x0).cast(), _mm256_set_m128i(b, a));
                    }
                } else {
                    for &off in col_offsets {
                        let o = off as usize;
                        let a = _mm_loadu_si128(s0.cast());
                        let b = _mm_loadu_si128(s1.cast());
                        _mm_storeu_si128(tile_ptr.add(o ^ x0).cast(), a);
                        _mm_storeu_si128(tile_ptr.add(o ^ x1).cast(), b);
                        s0 = s0.add(16);
                        s1 = s1.add(16);
                    }
                }
            }
            64 => {
                for &off in col_offsets {
                    let o = off as usize;
                    let d0 = tile_ptr.add(o ^ x0);
                    let d1 = tile_ptr.add(o ^ x1);
                    let a0 = _mm256_loadu_si256(s0.cast());
                    let a1 = _mm256_loadu_si256(s0.add(32).cast());
                    let b0 = _mm256_loadu_si256(s1.cast());
                    let b1 = _mm256_loadu_si256(s1.add(32).cast());
                    _mm256_storeu_si256(d0.cast(), a0);
                    _mm256_storeu_si256(d0.add(32).cast(), a1);
                    _mm256_storeu_si256(d1.cast(), b0);
                    _mm256_storeu_si256(d1.add(32).cast(), b1);
                    s0 = s0.add(64);
                    s1 = s1.add(64);
                }
            }
            8 => {
                for &off in col_offsets {
                    let o = off as usize;
                    tile_ptr
                        .add(o ^ x0)
                        .cast::<u64>()
                        .write_unaligned(s0.cast::<u64>().read_unaligned());
                    tile_ptr
                        .add(o ^ x1)
                        .cast::<u64>()
                        .write_unaligned(s1.cast::<u64>().read_unaligned());
                    s0 = s0.add(8);
                    s1 = s1.add(8);
                }
            }
            _ => {
                for &off in col_offsets {
                    let o = off as usize;
                    std::ptr::copy_nonoverlapping(s0, tile_ptr.add(o ^ x0), chunk);
                    std::ptr::copy_nonoverlapping(s1, tile_ptr.add(o ^ x1), chunk);
                    s0 = s0.add(chunk);
                    s1 = s1.add(chunk);
                }
            }
        }
    }
}

#[inline]
unsafe fn tile_1row_in_tile_64kb(
    mut s0: *const u8,
    tile_ptr: *mut u8,
    col_offsets: &[u16],
    x0: usize,
    chunk: usize,
) {
    unsafe {
        for &off in col_offsets {
            std::ptr::copy_nonoverlapping(s0, tile_ptr.add((off as usize) ^ x0), chunk);
            s0 = s0.add(chunk);
        }
    }
}

pub(crate) fn format(dxgi: u32) -> Option<Format> {
    let (bytes, block, stencil) = match dxgi {
        1..=4 => (16, 1, false),
        9..=18 => (8, 1, false),
        19..=22 | 44..=47 => (4, 1, true),
        23..=43 | 67 | 87..=93 | 116 | 117 | 189 | 191 => (4, 1, false),
        48..=59 | 85 | 86 | 115 => (2, 1, false),
        118..=120 => (2, 1, true),
        60..=65 | 190 => (1, 1, false),
        70..=72 | 79..=81 => (8, 4, false),
        73..=78 | 82..=84 | 94..=99 => (16, 4, false),
        _ => return None,
    };
    Some(Format {
        bytes,
        block,
        stencil,
    })
}

/// A texture as the console allocates it: a D3D12-style description with
/// a swizzle mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureDesc {
    pub dimension: Dimension,
    /// In texels.
    pub width: u32,
    pub height: u32,
    /// Depth of a 3D texture, else the array size.
    pub depth_or_array: u32,
    /// 0: the full chain.
    pub mips: u32,
    /// DXGI format number.
    pub format: u32,
    pub samples: u32,
    pub swizzle: Swizzle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plane {
    /// From the start of the texture.
    pub offset: u64,
    /// The second plane of a pair (stencil beside depth, chroma beside luma).
    pub stencil: bool,
    /// What the console's library calls the plane.
    pub usage: u32,
    pub layout: Layout,
}

/// Every data plane of a texture (depth then stencil, luma then chroma),
/// placed one after the other, as the console's layout library places them.
///
/// shortcut: no compression metadata planes (HTILE, CMASK, FMASK, DCC);
/// the console adds them to render targets and depth buffers unless the
/// description denies them, so those are smaller here than on the console.
/// The host GPU renders them, so nothing reads that memory; add the planes
/// if a title sizes a pool from console sizes and runs out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Texture {
    pub planes: Vec<Plane>,
    pub empty: Option<u32>,
    pub size: u64,
    pub alignment: u64,
}

impl Texture {
    /// The texture on an Xbox Series X, with base swizzle 0.
    pub fn new(desc: &TextureDesc) -> Result<Texture, Error> {
        Texture::for_gpu(desc, Pipes::SERIES_X, 0)
    }

    /// The texture on a GPU of `pipes`; every plane takes base swizzle
    /// `pipe_bank_xor` (see [`Layout::for_gpu`]). A description without the
    /// title's layout and flags: a depth mode stands for a depth target.
    /// [`Texture::of`] takes the title's own description.
    pub fn for_gpu(desc: &TextureDesc, pipes: Pipes, pipe_bank_xor: u32) -> Result<Texture, Error> {
        Texture::place(
            &Resource {
                dimension: desc.dimension,
                width: desc.width,
                height: desc.height,
                depth_or_array: desc.depth_or_array,
                mips: desc.mips,
                format: desc.format,
                samples: desc.samples,
                layout: LAYOUT_SWIZZLE | desc.swizzle.0,
                flags: if desc.swizzle.z_order() {
                    DEPTH_STENCIL
                } else {
                    0
                },
            },
            pipes,
            pipe_bank_xor,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc(w: u32, h: u32, mips: u32, bpe: u32, swizzle: Swizzle) -> Desc {
        Desc {
            dimension: Dimension::Tex2d,
            width: w,
            height: h,
            depth: 1,
            mips,
            element_bytes: bpe,
            block: 1,
            samples: 1,
            swizzle,
        }
    }

    const RGBA8_TEXTURE: TextureDesc = TextureDesc {
        dimension: Dimension::Tex2d,
        width: 4,
        height: 4,
        depth_or_array: 1,
        mips: 1,
        format: 28, // R8G8B8A8_UNORM
        samples: 1,
        swizzle: Swizzle::SW_4KB_S,
    };

    #[test]
    fn bc_formats_accept_single_sample_layouts() {
        for format in (70..=84).chain(94..=99) {
            let desc = TextureDesc {
                format,
                ..RGBA8_TEXTURE
            };
            assert!(Texture::new(&desc).is_ok(), "DXGI format {format}");
        }
    }

    #[test]
    fn bc_formats_reject_multisampled_layouts() {
        // DXGI BC1 through BC5, then BC6H and BC7.
        for format in (70..=84).chain(94..=99) {
            for samples in [2, 4, 8] {
                let desc = TextureDesc {
                    format,
                    samples,
                    swizzle: Swizzle::SW_64KB_R_X,
                    ..RGBA8_TEXTURE
                };
                assert_eq!(
                    Texture::new(&desc),
                    Err(Error::Invalid),
                    "DXGI format {format} with {samples} samples"
                );
            }
        }
    }

    #[test]
    fn uncompressed_formats_keep_multisample_layout_rules() {
        let color = TextureDesc {
            samples: 4,
            swizzle: Swizzle::SW_64KB_R_X,
            ..RGBA8_TEXTURE
        };
        assert!(Texture::new(&color).is_ok());

        let packed = TextureDesc {
            format: 24, // R10G10B10A2_UNORM
            ..color
        };
        assert!(Texture::new(&packed).is_ok());

        let depth = TextureDesc {
            format: 40, // D32_FLOAT
            swizzle: Swizzle::SW_64KB_Z_X,
            ..color
        };
        assert!(Texture::new(&depth).is_ok());

        let linear = TextureDesc {
            swizzle: Swizzle::LINEAR,
            ..color
        };
        assert_eq!(Texture::new(&linear), Err(Error::Invalid));
    }

    #[test]
    fn linear_layouts_require_one_sample() {
        let linear = desc(256, 256, 1, 4, Swizzle::LINEAR);
        let single = Layout::new(&linear).unwrap();
        assert!(single.addressable());
        assert_eq!(single.size, 256 * 256 * 4);

        for samples in [2, 4, 8] {
            let multisampled = Desc { samples, ..linear };
            assert_eq!(Layout::new(&multisampled), Err(Error::Invalid));

            let tiled = Layout::new(&Desc {
                swizzle: Swizzle::SW_64KB_R_X,
                ..multisampled
            })
            .unwrap();
            assert_eq!(tiled.size, single.size * u64::from(samples));
        }
    }

    #[test]
    fn console_formats_have_layouts() {
        for (dxgi, bytes) in [(189, 4), (190, 1), (191, 4)] {
            assert_eq!(
                format(dxgi),
                Some(Format {
                    bytes,
                    block: 1,
                    stencil: false
                })
            );
        }
    }

    /// Sizes past the hardware's 16384 texels per side are refused instead
    /// of overflowing the size arithmetic (found by random-input testing).
    #[test]
    fn extents_past_the_hardware_limit_are_invalid() {
        for swizzle in [Swizzle::LINEAR, Swizzle::SW_64KB_D_X] {
            let largest = Layout::new(&desc(MAX_EXTENT, MAX_EXTENT, 15, 16, swizzle)).unwrap();
            assert!(largest.size >= u64::from(MAX_EXTENT) * u64::from(MAX_EXTENT) * 16);
            for (w, h) in [
                (MAX_EXTENT + 1, 1),
                (1, MAX_EXTENT + 1),
                (u32::MAX, u32::MAX),
            ] {
                let result = Layout::new(&desc(w, h, 1, 16, swizzle));
                assert_eq!(result, Err(Error::Invalid), "{w}x{h}");
            }
            let mut deep = desc(1, 1, 1, 16, swizzle);
            deep.depth = u32::MAX;
            assert_eq!(Layout::new(&deep), Err(Error::Invalid));
        }
    }

    #[test]
    fn blocks_hold_their_size_in_elements() {
        for log2 in [8u32, 12, 16] {
            let swizzle = match log2 {
                8 => Swizzle::SW_256B_S,
                12 => Swizzle::SW_4KB_S,
                _ => Swizzle::SW_64KB_D,
            };
            for e in 0..5 {
                let l = Layout::new(&desc(1, 1, 1, 1 << e, swizzle)).unwrap();
                let [w, h, d] = l.block;
                assert_eq!(u64::from(w * h * d) << e, 1 << log2, "{log2} {e}");
                // The pattern covers exactly the block's coordinates.
                let flips = l.flips.unwrap();
                for (axis, side) in [w, h].into_iter().enumerate() {
                    let inside = side.trailing_zeros() as usize;
                    assert!(flips[axis][..inside].iter().all(|&f| f != 0));
                    assert!(flips[axis][inside..].iter().all(|&f| f == 0));
                }
            }
        }
        // 64 KiB, 16-byte elements: 64x64 (a 256x256 BC7 texture).
        let l = Layout::new(&desc(64, 64, 1, 16, Swizzle::SW_64KB_D)).unwrap();
        assert_eq!(l.block, [64, 64, 1]);
        assert_eq!((l.size, l.alignment), (65536, 65536));
    }

    /// Every element of every mip and slice lands on its own address, inside
    /// the texture, and tiling then detiling gives the rows back.
    #[test]
    fn addresses_are_a_bijection_and_copies_round_trip() {
        let cases = [
            desc(64, 64, 7, 16, Swizzle::SW_64KB_D),
            desc(100, 60, 7, 4, Swizzle::SW_64KB_D),
            desc(250, 175, 8, 8, Swizzle::SW_4KB_S),
            desc(33, 17, 6, 1, Swizzle::SW_4KB_D),
            desc(40, 9, 3, 2, Swizzle::SW_64KB_S),
            desc(30, 20, 5, 4, Swizzle::LINEAR),
            desc(83, 31, 6, 1, Swizzle::SW_256B_S),
            Desc {
                block: 4,
                ..desc(109, 71, 6, 16, Swizzle::SW_256B_D)
            },
            Desc {
                depth: 3,
                ..desc(70, 70, 4, 16, Swizzle::SW_4KB_S)
            },
            Desc {
                dimension: Dimension::Tex3d,
                depth: 16,
                ..desc(64, 32, 7, 4, Swizzle::SW_4KB_S)
            },
            // The XOR modes, below with each console's pipes.
            desc(300, 200, 9, 4, Swizzle::SW_64KB_R_X),
            desc(129, 257, 9, 1, Swizzle::SW_64KB_R_X),
            desc(96, 80, 7, 16, Swizzle::SW_64KB_S_X),
            desc(70, 300, 9, 8, Swizzle::SW_64KB_D_X),
            desc(260, 66, 9, 2, Swizzle::SW_64KB_Z_X),
            desc(65, 33, 7, 1, Swizzle::SW_64KB_Z_X),
            desc(90, 50, 7, 2, Swizzle::SW_64KB_S_T),
            desc(77, 99, 7, 16, Swizzle::SW_64KB_D_T),
            desc(61, 45, 6, 4, Swizzle::SW_4KB_S_X),
            desc(50, 70, 7, 8, Swizzle::SW_4KB_D_X),
            Desc {
                block: 4,
                ..desc(200, 120, 6, 16, Swizzle::SW_64KB_S_X)
            },
            Desc {
                depth: 5,
                ..desc(130, 70, 3, 4, Swizzle::SW_64KB_R_X)
            },
            Desc {
                depth: 3,
                ..desc(40, 24, 4, 2, Swizzle::SW_4KB_D_X)
            },
            Desc {
                dimension: Dimension::Tex3d,
                depth: 20,
                ..desc(40, 36, 6, 4, Swizzle::SW_64KB_S_X)
            },
            Desc {
                dimension: Dimension::Tex3d,
                depth: 9,
                ..desc(33, 20, 5, 8, Swizzle::SW_64KB_D_X)
            },
            Desc {
                dimension: Dimension::Tex3d,
                depth: 12,
                ..desc(30, 30, 5, 1, Swizzle::SW_4KB_S_X)
            },
            Desc {
                dimension: Dimension::Tex3d,
                depth: 7,
                ..desc(24, 40, 5, 16, Swizzle::SW_64KB_S_T)
            },
            Desc {
                dimension: Dimension::Tex3d,
                depth: 6,
                ..desc(70, 40, 4, 4, Swizzle::SW_64KB_Z_X)
            },
        ];
        let gpus = [
            (Pipes::SERIES_X, 0),
            (Pipes::SERIES_S, 0x2d),
            (Pipes::SERIES_X, 0x1f3),
        ];
        let layouts = cases.iter().flat_map(|d| {
            let gpus = if d.swizzle.xor() {
                &gpus[..]
            } else {
                &gpus[..1]
            };
            gpus.iter()
                .map(|&(pipes, xor)| (*d, Layout::for_gpu(d, pipes, xor).unwrap()))
        });
        for (d, l) in layouts {
            assert!(l.addressable(), "{d:?}");
            let mut seen = vec![false; l.size as usize];
            let mut tiled = vec![0u8; l.size as usize];
            let n = d.element_bytes as usize;
            let slices = if d.dimension == Dimension::Tex3d {
                1
            } else {
                d.depth
            };
            for slice in 0..slices {
                for mip in 0..d.mips {
                    let m = l.mips[mip as usize];
                    let active = m.width as usize * n;
                    let row = active + 13;
                    let plane = row * m.height as usize + 11;
                    let linear: Vec<u8> = (0..plane * m.depth as usize)
                        .map(|i| (i * 7 + mip as usize * 13 + slice as usize) as u8)
                        .collect();
                    l.tile(&mut tiled, mip, slice, &linear, row, plane).unwrap();
                    let mut back = vec![0xcc; linear.len()];
                    l.detile(&tiled, mip, slice, &mut back, row, plane).unwrap();
                    for z in 0..m.depth {
                        let base = z as usize * plane;
                        for y in 0..m.height {
                            let start = base + y as usize * row;
                            assert_eq!(back[start..start + active], linear[start..start + active]);
                            assert!(back[start + active..start + row].iter().all(|&b| b == 0xcc));
                            for x in 0..m.width {
                                let at = l.offset(mip, x, y, slice + z).unwrap() as usize;
                                let source = start + x as usize * n;
                                assert_eq!(tiled[at..at + n], linear[source..source + n]);
                                assert!(at + n <= seen.len(), "{d:?} mip {mip} outside");
                                assert!(at.is_multiple_of(n));
                                assert!(!seen[at], "{d:?} mip {mip} ({x},{y},{z}) twice");
                                seen[at] = true;
                            }
                        }
                        assert!(
                            back[base + plane - 11..base + plane]
                                .iter()
                                .all(|&b| b == 0xcc)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn tiled_chunks_match_element_offsets_with_odd_row_pitches() {
        for swizzle in [
            Swizzle::SW_256B_S,
            Swizzle::SW_256B_D,
            Swizzle::SW_4KB_S,
            Swizzle::SW_4KB_D,
            Swizzle::SW_64KB_S,
            Swizzle::SW_64KB_D,
            Swizzle::SW_4KB_S_X,
            Swizzle::SW_4KB_D_X,
            Swizzle::SW_64KB_Z_X,
            Swizzle::SW_64KB_S_X,
            Swizzle::SW_64KB_D_X,
            Swizzle::SW_64KB_R_X,
        ] {
            for (n, pipes, pipe_bank_xor) in [1, 2, 4, 8, 16].into_iter().flat_map(|n| {
                [
                    (n, Pipes::SERIES_X, 0),
                    (n, Pipes::SERIES_S, 0),
                    (n, Pipes::SERIES_S, 5),
                ]
            }) {
                if swizzle == Swizzle::SW_64KB_Z_X && n > 8 {
                    continue;
                }
                let l = Layout::for_gpu(
                    &Desc {
                        depth: 2,
                        ..desc(73, 39, 7, n, swizzle)
                    },
                    pipes,
                    pipe_bank_xor,
                )
                .unwrap();
                let n = n as usize;
                let tiled: Vec<_> = (0..l.size)
                    .map(|i| (i.wrapping_mul(0x9e37_79b9) >> 24) as u8)
                    .collect();
                let mut retiled = vec![0xbb; tiled.len()];
                let mut expected_tiled = retiled.clone();
                for slice in 0..l.slices {
                    for (mip, m) in l.mips.iter().enumerate() {
                        let mip = mip as u32;
                        let bytes = m.width as usize * n;
                        let pitch = bytes + 3;
                        // Keep padding between rows, with exactly the active
                        // bytes in the last row.
                        let len = (m.height as usize - 1) * pitch + bytes;
                        let mut linear = vec![0xcc; len];
                        let mut expected = linear.clone();
                        for y in 0..m.height {
                            for x in 0..m.width {
                                let src = l.offset(mip, x, y, slice).unwrap() as usize;
                                let dst = y as usize * pitch + x as usize * n;
                                expected[dst..][..n].copy_from_slice(&tiled[src..][..n]);
                                expected_tiled[src..][..n].copy_from_slice(&tiled[src..][..n]);
                            }
                        }
                        l.detile(&tiled, mip, slice, &mut linear, pitch, len)
                            .unwrap();
                        assert_eq!(
                            linear, expected,
                            "{swizzle:?} {n} {pipes:?} mip {mip} slice {slice}"
                        );
                        l.tile(&mut retiled, mip, slice, &expected, pitch, len)
                            .unwrap();
                    }
                }
                assert_eq!(retiled, expected_tiled, "{swizzle:?} {n} {pipes:?}");
            }
        }
    }

    /// Hand-checked: in a 64 KiB `D` block of 4-byte elements, x bits go to
    /// address bits 2, 3, 6, 9, 11, 13, 15 and y bits to 4, 5, 7, 8, 10, 12,
    /// 14; a 4 KiB `S` block of 16-byte elements is 16x16 with y first.
    #[test]
    fn hand_checked_addresses() {
        let l = Layout::new(&desc(128, 128, 1, 4, Swizzle::SW_64KB_D)).unwrap();
        assert_eq!(l.offset(0, 1, 0, 0), Ok(1 << 2));
        assert_eq!(l.offset(0, 4, 0, 0), Ok(1 << 6));
        assert_eq!(l.offset(0, 0, 4, 0), Ok(1 << 7));
        assert_eq!(l.offset(0, 0, 8, 0), Ok(1 << 8));
        assert_eq!(l.offset(0, 64, 64, 0), Ok((1 << 15) | (1 << 14)));
        let l = Layout::new(&desc(32, 32, 1, 16, Swizzle::SW_4KB_S)).unwrap();
        assert_eq!(l.block, [16, 16, 1]);
        assert_eq!(l.offset(0, 0, 1, 0), Ok(1 << 4));
        assert_eq!(l.offset(0, 1, 0, 0), Ok(1 << 6));
        // Blocks row by row: (16, 0) is the second block, (0, 16) the third.
        assert_eq!(l.offset(0, 16, 0, 0), Ok(4096));
        assert_eq!(l.offset(0, 0, 16, 0), Ok(8192));
    }

    /// A 256x256 BC7 chain in 64 KiB `D`: one tail block holding mips 1-8,
    /// then mip 0; mip 1 sits at x = 32 elements, 32 KiB into the tail.
    #[test]
    fn mip_tail_comes_first() {
        let l = Layout::new(&desc(64, 64, 9, 16, Swizzle::SW_64KB_D)).unwrap();
        assert_eq!(l.first_tail_mip, 1);
        assert_eq!(l.size, 2 * 65536);
        assert_eq!(l.mips[0].offset, 65536);
        assert_eq!(
            l.mips[1].tail,
            Some(Tail {
                offset: 32768,
                x: 32,
                y: 0
            })
        );
        assert_eq!(l.offset(1, 0, 0, 0), Ok(32768));
        // 4 KiB blocks hold fewer tail mips: 16x16 BC7 mips stay outside.
        let l = Layout::new(&desc(64, 64, 9, 16, Swizzle::SW_4KB_S)).unwrap();
        assert_eq!(l.first_tail_mip, 3);
        assert_eq!(l.mips[2].offset, 4096);
        assert_eq!(l.mips[1].offset, 8192);
        assert_eq!(l.mips[0].offset, 8192 + 16384);
    }

    /// A volume deeper than its block keeps its whole chain in the tail when
    /// every mip's width and height fit it (addrlib's `mipChainInTail`): each
    /// depth slab has its own tail block, holding that slab's slices of
    /// every mip. 16x16x64 in 64 KiB `S` blocks of 32x32x16 is four slabs
    /// of one block; mip 1's 32 slices span the first two. Addresses from
    /// addrlib, as in [`layouts_match_addrlib`].
    #[test]
    fn deep_volumes_keep_their_chain_in_each_slabs_tail() {
        let l = Layout::new(&Desc {
            dimension: Dimension::Tex3d,
            depth: 64,
            ..desc(16, 16, 4, 4, Swizzle::SW_64KB_S)
        })
        .unwrap();
        assert_eq!(l.block, [32, 32, 16]);
        assert_eq!((l.first_tail_mip, l.size), (0, 4 * 65536));
        for (mip, x, y, z, address) in [
            (0, 0, 0, 0, 32768),
            (0, 0, 0, 15, 42128),
            (0, 0, 0, 16, 65536 + 32768),
            (0, 15, 15, 63, 3 * 65536 + 49148),
            (1, 0, 0, 0, 16384),
            (1, 0, 0, 16, 65536 + 16384),
            (1, 0, 0, 31, 65536 + 25744),
            (2, 0, 0, 0, 4096),
            (3, 1, 1, 7, 3740),
        ] {
            let at = l.offset(mip, x, y, z);
            assert_eq!(at, Ok(address), "mip {mip} ({x},{y},{z})");
        }
    }

    /// Layouts as AMD's addrlib computes them (Mesa `src/amd/addrlib` at ed09d38,
    /// `Addr2ComputeSurfaceInfo` and `Addr2ComputeSurfaceAddrFromCoord`,
    /// Navi 21 settings, no pipe-bank XOR): its surface size, its first mip
    /// in the tail (`mipChainInTail` is 0; linear has no tail) and an
    /// FNV-1a hash of the address of every element (mips in order, then
    /// slices, rows and columns; 8 little-endian bytes each). Element sizes
    /// 1-16 bytes, block compression, arrays, mip tails and deep volumes, in
    /// every mode [`Layout::offset`] addresses.
    #[test]
    fn layouts_match_addrlib() {
        use Dimension::{Tex1d, Tex2d, Tex3d};
        #[rustfmt::skip]
        let cases = [
            // mode, dimension, element bytes, texels per element side,
            // [width, height, depth or array], mips,
            //     (size, first tail mip, hash)
            (Swizzle::SW_256B_S, Tex2d, 1, 1, [83, 31, 1], 6,
                (5120, 6, 0x435e_9cad_96ff_dd81)),
            (Swizzle::SW_256B_D, Tex2d, 16, 4, [109, 71, 1], 6,
                (13824, 6, 0xbc2b_b84f_c528_7cb3)),
            (Swizzle::SW_4KB_S, Tex2d, 8, 1, [250, 175, 1], 8,
                (495616, 4, 0x1e87_7240_4dcd_c56e)),
            (Swizzle::SW_4KB_S, Tex2d, 16, 1, [70, 70, 3], 4,
                (479232, 4, 0xf948_6d1d_511c_d75c)),
            (Swizzle::SW_4KB_D, Tex2d, 1, 1, [33, 17, 1], 6,
                (8192, 1, 0xaae1_0e3f_15a1_892e)),
            (Swizzle::SW_64KB_S, Tex2d, 2, 1, [40, 9, 1], 3,
                (65536, 0, 0xf7a3_7fe6_41c2_d565)),
            (Swizzle::SW_64KB_S, Tex2d, 4, 1, [100, 60, 6], 7,
                (786432, 1, 0xe6b7_50a0_b65e_09a3)),
            (Swizzle::SW_64KB_S, Tex2d, 8, 1, [65, 33, 1], 7,
                (131072, 1, 0xdf0a_7ddb_9b93_41ee)),
            (Swizzle::SW_64KB_D, Tex2d, 16, 4, [256, 256, 1], 9,
                (131072, 1, 0xe569_7630_03d8_3e28)),
            (Swizzle::SW_64KB_D, Tex2d, 4, 1, [100, 60, 1], 7,
                (131072, 1, 0xb1db_1641_adaf_77a6)),
            (Swizzle::SW_64KB_D, Tex2d, 1, 1, [255, 129, 2], 8,
                (262144, 1, 0xd706_42f5_9a01_5115)),
            (Swizzle::LINEAR, Tex2d, 4, 1, [30, 20, 1], 5,
                (10240, 5, 0x819a_9c12_81e6_40f2)),
            (Swizzle::LINEAR, Tex2d, 2, 1, [17, 9, 3], 5,
                (15360, 5, 0xbf1a_74f1_7803_df62)),
            (Swizzle::LINEAR, Tex1d, 4, 1, [1000, 1, 1], 10,
                (9216, 10, 0xd37e_f9ac_a5de_cab4)),
            (Swizzle::SW_4KB_S, Tex3d, 4, 1, [64, 32, 16], 7,
                (188416, 3, 0xf06b_d42a_7183_90e6)),
            (Swizzle::SW_4KB_S, Tex3d, 4, 1, [4, 4, 16], 5,
                (8192, 0, 0xbf87_001b_ad72_d375)),
            (Swizzle::SW_4KB_S, Tex3d, 1, 1, [1, 1, 17], 2,
                (8192, 0, 0xcdf4_4ee3_33e5_e03d)),
            (Swizzle::SW_64KB_S, Tex3d, 4, 1, [16, 16, 64], 4,
                (262144, 0, 0x5d1a_a7af_c371_e8e5)),
            (Swizzle::SW_64KB_S, Tex3d, 1, 1, [8, 8, 128], 4,
                (262144, 0, 0x8fec_f010_6542_6225)),
            (Swizzle::SW_64KB_S, Tex3d, 16, 1, [33, 17, 40], 6,
                (1966080, 3, 0xec9c_fd44_b89c_2fd5)),
            (Swizzle::LINEAR, Tex3d, 4, 1, [9, 7, 5], 3,
                (16640, 3, 0x6d5b_351d_4a3d_7b5a)),
        ];
        for (swizzle, dimension, element_bytes, block, extent, mips, expected) in cases {
            let [width, height, depth] = extent;
            let d = Desc {
                dimension,
                width,
                height,
                depth,
                mips,
                element_bytes,
                block,
                samples: 1,
                swizzle,
            };
            let l = Layout::new(&d).unwrap();
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            for (mip, m) in (0..).zip(&l.mips) {
                let slices = if dimension == Tex3d { m.depth } else { depth };
                for z in 0..slices {
                    for y in 0..m.height {
                        for x in 0..m.width {
                            for byte in l.offset(mip, x, y, z).unwrap().to_le_bytes() {
                                h = (h ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
                            }
                        }
                    }
                }
            }
            assert_eq!((l.size, l.first_tail_mip, h), expected, "{d:?}");
        }
    }

    /// The smaller mips lie first: they are read from the memory that holds
    /// them alone, as from the whole texture's.
    #[test]
    fn smaller_mips_need_only_the_start_of_the_texture() {
        for swizzle in [Swizzle::SW_4KB_S, Swizzle(9)] {
            let l = Layout::new(&Desc {
                block: 4,
                ..desc(1024, 1024, 9, 8, swizzle)
            })
            .unwrap();
            assert_eq!(l.bytes_from(0), l.size);
            let needs: Vec<u64> = (0..9).map(|mip| l.bytes_from(mip)).collect();
            assert!(needs.windows(2).all(|w| w[0] >= w[1]), "{needs:?}");
            assert!(needs[3] * 4 < l.size, "{needs:?}");
            let tiled: Vec<u8> = (0..l.size).map(|i| ((i * 7) >> 3) as u8).collect();
            for mip in 1..9 {
                let m = l.mips[mip as usize];
                let pitch = m.width as usize * 8;
                let read = |tiled: &[u8]| {
                    let mut linear = vec![0; pitch * m.height as usize];
                    l.detile(tiled, mip, 0, &mut linear, pitch, pitch * m.height as usize)
                        .map(|()| linear)
                };
                let len = l.bytes_from(mip) as usize;
                assert_eq!(read(&tiled[..len]), read(&tiled));
                assert_eq!(read(&tiled[..len - 1]), Err(Error::TooSmall));
            }
        }
        // Slices each hold their chain: the whole texture.
        let l = Layout::new(&Desc {
            depth: 2,
            block: 4,
            ..desc(1024, 1024, 9, 8, Swizzle::SW_4KB_S)
        })
        .unwrap();
        assert_eq!(l.bytes_from(4), l.size);
    }

    #[test]
    fn depth_stencil_is_two_planes() {
        let t = Texture::new(&TextureDesc {
            dimension: Dimension::Tex2d,
            width: 1920,
            height: 1080,
            depth_or_array: 1,
            mips: 1,
            format: 20,
            samples: 1,
            swizzle: Swizzle::SW_64KB_Z_X,
        })
        .unwrap();
        assert_eq!(t.planes.len(), 2);
        // 4-byte depth in 128x128 blocks, 1-byte stencil in 256x256 blocks.
        assert_eq!(t.planes[0].layout.size, 1920 * 1152 * 4);
        assert_eq!(t.planes[1].offset, t.planes[0].layout.size);
        assert_eq!(t.planes[1].layout.size, 2048 * 1280);
        assert!(t.planes.iter().all(|p| p.layout.addressable()));
    }

    #[test]
    fn texture_copies_reject_overflowing_pitches() {
        let layout = Layout::new(&desc(4, 2, 1, 4, Swizzle::LINEAR)).unwrap();
        let mut tiled = vec![0; layout.size as usize];
        let mut linear = [0; 32];
        assert_eq!(
            layout.detile(&tiled, 0, 0, &mut linear, usize::MAX, 0),
            Err(Error::TooSmall)
        );
        assert_eq!(
            layout.tile(&mut tiled, 0, 0, &linear, usize::MAX, 0),
            Err(Error::TooSmall)
        );
    }

    fn volume_pitch_layout(swizzle: Swizzle) -> Layout {
        Layout::new(&Desc {
            dimension: Dimension::Tex3d,
            depth: 2,
            ..desc(4, 2, 1, 4, swizzle)
        })
        .unwrap()
    }

    #[test]
    fn depth_pitch_rejects_overlapping_detile() {
        for swizzle in [Swizzle::LINEAR, Swizzle::SW_4KB_S] {
            let l = volume_pitch_layout(swizzle);
            let tiled = vec![0x42; l.size as usize];
            let mut linear = [0xcc; 72];

            for pitch in [0, 16, 35] {
                assert_eq!(
                    l.detile(&tiled, 0, 0, &mut linear, 20, pitch),
                    Err(Error::TooSmall),
                    "{swizzle:?}, pitch {pitch}"
                );

                assert_eq!(linear, [0xcc; 72]);
            }
        }
    }

    #[test]
    fn depth_pitch_rejects_overlapping_tile() {
        for swizzle in [Swizzle::LINEAR, Swizzle::SW_4KB_S] {
            let l = volume_pitch_layout(swizzle);
            let mut tiled = vec![0xcc; l.size as usize];
            let linear = [0x42; 72];

            for pitch in [0, 16, 35] {
                assert_eq!(
                    l.tile(&mut tiled, 0, 0, &linear, 20, pitch),
                    Err(Error::TooSmall),
                    "{swizzle:?}, pitch {pitch}"
                );

                assert!(tiled.iter().all(|&b| b == 0xcc));
            }
        }
    }

    #[test]
    fn depth_pitch_accepts_exact_and_padded_slices() {
        for swizzle in [Swizzle::LINEAR, Swizzle::SW_4KB_S] {
            let l = volume_pitch_layout(swizzle);

            for pitch in [36usize, 40, 64] {
                let len = pitch + 36;
                let mut tiled = vec![0; l.size as usize];

                let linear: Vec<u8> = (0..len).map(|i| i as u8).collect();

                let mut back = vec![0xcc; len];

                l.tile(&mut tiled, 0, 0, &linear, 20, pitch).unwrap();

                l.detile(&tiled, 0, 0, &mut back, 20, pitch).unwrap();

                for z in 0..2 {
                    for y in 0..2 {
                        let start = z * pitch + y * 20;

                        assert_eq!(back[start..start + 16], linear[start..start + 16]);
                    }
                }
            }
        }
    }

    #[test]
    fn volume_copy_rejects_overflowing_depth_pitch() {
        let layout = Layout::new(&Desc {
            dimension: Dimension::Tex3d,
            depth: 3,
            ..desc(4, 2, 1, 4, Swizzle::LINEAR)
        })
        .unwrap();
        let tiled = vec![0; layout.size as usize];
        let mut linear = [0; 96];
        assert_eq!(
            layout.detile(&tiled, 0, 0, &mut linear, 16, usize::MAX),
            Err(Error::TooSmall)
        );
    }

    #[test]
    fn bad_descriptions_and_buffers_are_refused() {
        assert_eq!(
            Layout::new(&desc(0, 4, 1, 4, Swizzle::SW_4KB_S)),
            Err(Error::Invalid)
        );
        assert_eq!(
            Layout::new(&desc(4, 4, 1, 12, Swizzle::SW_4KB_S)),
            Err(Error::Invalid)
        );
        assert_eq!(
            Layout::new(&desc(4, 4, 1, 4, Swizzle(3))),
            Err(Error::Invalid)
        );
        let l = Layout::new(&desc(64, 64, 1, 4, Swizzle::SW_4KB_S)).unwrap();
        let mut out = vec![0; 64 * 64 * 4];
        assert_eq!(
            l.detile(&[0; 100], 0, 0, &mut out, 256, 0),
            Err(Error::TooSmall)
        );
        assert_eq!(l.offset(0, 64, 0, 0), Err(Error::Invalid));
    }

    /// The micro tile (256-byte) patterns written by hand from addrlib before
    /// the generated ones, by log2 element size: for each address bit the
    /// element coordinate bit it takes, `--` inside an element. Thin `S`,
    /// thin `D`, thick `S`; larger blocks add bits Y, X (thin) or Y, X, Z
    /// (thick) in turn.
    const MICRO: [[&[u8; 16]; 5]; 3] = [
        [
            b"x0x1x2x3y0y1y2y3",
            b"--x0x1x2y0y1y2x3",
            b"----x0x1y0y1y2x2",
            b"------x0y0y1x1x2",
            b"--------y0y1x0x1",
        ],
        [
            b"x0x1x2y1y0y2x3y3",
            b"--x0x1x2y0y1y2x3",
            b"----x0x1y0y1x2y2",
            b"------x0y0x1x2y1",
            b"--------x0y0x1y1",
        ],
        [
            b"x0x1z0y0z1y1x2z2",
            b"--x0z0y0z1y1x1z2",
            b"----x0y0z0y1x1z1",
            b"------x0z0y0x1z1",
            b"--------z0y0x0z1",
        ],
    ];

    /// For each axis, the address bit each coordinate bit lands on, from
    /// [`MICRO`] and the rule for the bits above it.
    fn hand_made(kind: usize, element_log2: u32, block_log2: u32) -> [Vec<u32>; 3] {
        let mut axes: [Vec<u32>; 3] = Default::default();
        let micro = MICRO[kind][element_log2 as usize];
        for bit in 0..8u32 {
            let (axis, index) = (micro[2 * bit as usize], micro[2 * bit as usize + 1]);
            let axis = match axis {
                b'x' => 0,
                b'y' => 1,
                b'z' => 2,
                _ => continue,
            };
            let index = usize::from(index - b'0');
            let to = &mut axes[axis];
            if to.len() <= index {
                to.resize(index + 1, 0);
            }
            to[index] = bit;
        }
        let order: &[usize] = if kind == 2 { &[1, 0, 2] } else { &[1, 0] };
        for (bit, axis) in (8..block_log2).zip(order.iter().cycle()) {
            axes[*axis].push(bit);
        }
        axes
    }

    /// The generated patterns of the modes without XOR are the hand-made
    /// ones, which the addresses above were checked with: a check of how the
    /// generator reads addrlib's tables.
    #[test]
    fn generated_patterns_match_the_hand_made_ones() {
        let modes = [
            (Dimension::Tex2d, Swizzle::SW_256B_S),
            (Dimension::Tex2d, Swizzle::SW_256B_D),
            (Dimension::Tex2d, Swizzle::SW_4KB_S),
            (Dimension::Tex2d, Swizzle::SW_4KB_D),
            (Dimension::Tex2d, Swizzle::SW_64KB_S),
            (Dimension::Tex2d, Swizzle::SW_64KB_D),
            (Dimension::Tex3d, Swizzle::SW_4KB_S),
            (Dimension::Tex3d, Swizzle::SW_64KB_S),
        ];
        for (dimension, swizzle) in modes {
            for e in 0..5 {
                let d = Desc {
                    dimension,
                    ..desc(1, 1, 1, 1 << e, swizzle)
                };
                for pipes in [Pipes::SERIES_X, Pipes::SERIES_S] {
                    let l = Layout::for_gpu(&d, pipes, 0x3ff).unwrap();
                    let kind = if l.thick {
                        2
                    } else {
                        usize::from(swizzle.display())
                    };
                    let hand = hand_made(kind, e, swizzle.block_log2().unwrap());
                    let flips = l.flips.unwrap();
                    for axis in 0..3 {
                        let mut want = [0; COORD_BITS];
                        for (c, &to) in hand[axis].iter().enumerate() {
                            want[c] = 1 << to;
                        }
                        assert_eq!(flips[axis], want, "{d:?} axis {axis}");
                    }
                    assert_eq!(l.xor, 0);
                }
            }
        }
    }

    /// addrlib's `ComputeOffsetFromSwizzlePattern`: each address bit is the
    /// parity of the coordinate bits its pattern entry names.
    fn pattern_offset(bits: &[u64], x: u32, y: u32, z: u32) -> u64 {
        let coords = u64::from(x) | (u64::from(y) << 16) | (u64::from(z) << 32);
        bits.iter()
            .enumerate()
            .map(|(i, &b)| u64::from((b & coords).count_ones() & 1) << i)
            .sum()
    }

    /// The generated pattern of a layout, as the generator wrote it.
    fn generated(l: &Layout) -> &'static Pattern {
        let e = l.desc.element_bytes.trailing_zeros();
        patterns::PATTERNS
            .iter()
            .find(|p| {
                p.swizzle == l.desc.swizzle
                    && p.thick == l.thick
                    && p.element_log2 == e
                    && p.pipes.is_none_or(|q| q == l.pipes)
            })
            .unwrap()
    }

    /// For every pipe configuration and element size, each pattern maps the
    /// elements of its block onto the block, each once: with the
    /// coordinates above the block at 0, and at other values (which the XOR
    /// modes mix in).
    #[test]
    fn every_pattern_is_a_permutation_of_its_block() {
        for p in patterns::PATTERNS {
            let d = Desc {
                dimension: if p.thick {
                    Dimension::Tex3d
                } else {
                    Dimension::Tex2d
                },
                ..desc(1, 1, 1, 1 << p.element_log2, p.swizzle)
            };
            let made = Layout::for_gpu(&d, p.pipes.unwrap_or(Pipes::SERIES_X), 0);
            // Z order is for depth, which has no 16-byte elements.
            if p.swizzle == Swizzle::SW_64KB_Z_X && p.element_log2 == 4 {
                assert_eq!(made.err(), Some(Error::Invalid), "{d:?} {:?}", p.pipes);
                continue;
            }
            let l = made.unwrap_or_else(|e| panic!("{d:?} {:?}: {e:?}", p.pipes));
            let [bw, bh, bd] = l.block;
            let elements = 1usize << (p.bits.len() as u32 - p.element_log2);
            assert_eq!((bw * bh * bd) as usize, elements);
            for (hx, hy, hz) in [(0, 0, 0), (5 * bw, 3 * bh, 7 * bd), (bw, 0, 2 * bd)] {
                let mut seen = vec![false; elements];
                for z in 0..bd {
                    for y in 0..bh {
                        for x in 0..bw {
                            let at = pattern_offset(p.bits, x + hx, y + hy, z + hz);
                            assert_eq!(at & ((1 << p.element_log2) - 1), 0);
                            let at = (at >> p.element_log2) as usize;
                            assert!(!seen[at], "{d:?} {:?} ({x},{y},{z}) twice", p.pipes);
                            seen[at] = true;
                        }
                    }
                }
            }
        }
    }

    /// `Layout::offset` gives the addresses of addrlib's
    /// `ComputeSurfaceAddrFromCoordMacroTiled`, written out here from the
    /// generated patterns alone: the slice (or thick slab), the mip, the
    /// block, then the pattern of the coordinates (shifted into the tail
    /// for tail mips) XOR the base swizzle's pipe and bank bits.
    #[test]
    fn xor_addresses_follow_addrlib() {
        let cases = [
            desc(300, 200, 9, 4, Swizzle::SW_64KB_R_X),
            desc(513, 40, 10, 1, Swizzle::SW_64KB_R_X),
            desc(200, 300, 9, 16, Swizzle::SW_64KB_R_X),
            desc(260, 66, 9, 2, Swizzle::SW_64KB_Z_X),
            desc(150, 90, 8, 8, Swizzle::SW_64KB_S_X),
            desc(150, 90, 8, 2, Swizzle::SW_64KB_D_X),
            desc(90, 50, 7, 1, Swizzle::SW_64KB_S_T),
            desc(77, 99, 7, 16, Swizzle::SW_64KB_D_T),
            desc(61, 45, 6, 4, Swizzle::SW_4KB_S_X),
            desc(50, 70, 7, 8, Swizzle::SW_4KB_D_X),
            Desc {
                depth: 9,
                ..desc(70, 70, 2, 4, Swizzle::SW_64KB_D_X)
            },
            Desc {
                dimension: Dimension::Tex3d,
                depth: 40,
                ..desc(40, 36, 6, 2, Swizzle::SW_64KB_S_X)
            },
            Desc {
                dimension: Dimension::Tex3d,
                depth: 9,
                ..desc(33, 20, 5, 16, Swizzle::SW_64KB_D_X)
            },
            Desc {
                dimension: Dimension::Tex3d,
                depth: 12,
                ..desc(30, 30, 5, 4, Swizzle::SW_4KB_S_X)
            },
            Desc {
                dimension: Dimension::Tex3d,
                depth: 6,
                ..desc(70, 40, 4, 1, Swizzle::SW_64KB_R_X)
            },
        ];
        for d in cases {
            for (pipes, base) in [(Pipes::SERIES_X, 0x5a5), (Pipes::SERIES_S, 0x0d3)] {
                let l = Layout::for_gpu(&d, pipes, base).unwrap();
                let bits = generated(&l).bits;
                let log2 = l.alignment.trailing_zeros();
                let [bw, bh, bd] = l.block;
                // GetBankXorBits: banks above the pipes and two column bits.
                let p = pipes.pipes_log2;
                let banks = if log2 > 10 + p {
                    (log2 - 10 - p).min(4)
                } else {
                    0
                };
                let mask = ((1 << p) - 1) | (((1 << banks) - 1) << (p + 2));
                let xor = (u64::from(base & mask) << 8) & ((1 << log2) - 1);
                for (mip, m) in l.mips.iter().enumerate() {
                    let depth = if d.dimension == Dimension::Tex3d {
                        m.depth
                    } else {
                        d.depth
                    };
                    let (tx, ty) = m.tail.map_or((0, 0), |t| (t.x, t.y));
                    for z in 0..depth {
                        let slice = if l.thick { z / bd } else { z };
                        for y in 0..m.height {
                            for x in 0..m.width {
                                let block = u64::from(y / bh * (m.pitch / bw) + x / bw);
                                let want = u64::from(slice) * l.slice_size
                                    + m.offset
                                    + (block << log2)
                                    + (pattern_offset(bits, x + tx, y + ty, z) ^ xor);
                                let got = l.offset(mip as u32, x, y, z);
                                assert_eq!(
                                    got,
                                    Ok(want),
                                    "{d:?} {pipes:?} mip {mip} ({x},{y},{z})"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// Hand-checked from addrlib's `GFX10_SW_64K_R_X_1xaa_RBPLUS_PATINFO`
    /// row for 32 pipes, 8 packers, 4-byte elements (nibbles 39, 307, 674):
    /// address bits 8-15 are y4^x7^y7, z2^x4^y4, z1^y5^x6, z0^x5^y6,
    /// x6^x8^y8, x3, y3, y6^x7. Blocks are 128 x 128.
    #[test]
    fn hand_checked_xor_addresses() {
        let l = Layout::new(&Desc {
            depth: 2,
            ..desc(512, 256, 1, 4, Swizzle::SW_64KB_R_X)
        })
        .unwrap();
        assert_eq!(l.block, [128, 128, 1]);
        assert_eq!(l.offset(0, 1, 0, 0), Ok(1 << 2));
        assert_eq!(l.offset(0, 0, 16, 0), Ok((1 << 8) | (1 << 9)));
        // x7 is the next block, and flips bits 8 and 15 inside it.
        assert_eq!(l.offset(0, 128, 0, 0), Ok(65536 | (1 << 8) | (1 << 15)));
        // y = 128: the row of blocks below (4 blocks a row); y7 flips bit 8.
        assert_eq!(l.offset(0, 0, 128, 0), Ok((4 * 65536) | (1 << 8)));
        // The array slice flips bit 11 (z0).
        assert_eq!(l.offset(0, 0, 0, 1), Ok(l.slice_size | (1 << 11)));
        // A base swizzle of pipe 1 flips bit 8 of every element.
        let l2 = Layout::for_gpu(&l.desc, Pipes::SERIES_X, 1).unwrap();
        assert_eq!(l2.offset(0, 0, 16, 0), Ok(1 << 9));
        // 64 KiB blocks of 32 pipes have one bank bit: base swizzle bit 7
        // lands on address bit 15; bits above it are ignored.
        let l3 = Layout::for_gpu(&l.desc, Pipes::SERIES_X, 0x180).unwrap();
        assert_eq!(l3.offset(0, 0, 0, 0), Ok(1 << 15));
    }

    /// What lets copies repeat one row's runs on every row: the lowest
    /// address bit a row can flip (its y or slice bits, or the base swizzle
    /// from bit 8 up) is one no column flips. Columns never set it, so a run
    /// of consecutive column offsets cannot cross it, and a row's XOR moves
    /// each run whole.
    #[test]
    fn rows_flip_a_low_bit_of_their_own() {
        for p in patterns::PATTERNS {
            let d = Desc {
                dimension: if p.thick {
                    Dimension::Tex3d
                } else {
                    Dimension::Tex2d
                },
                ..desc(1, 1, 1, 1 << p.element_log2, p.swizzle)
            };
            let made = Layout::for_gpu(&d, p.pipes.unwrap_or(Pipes::SERIES_X), u32::MAX);
            if p.swizzle == Swizzle::SW_64KB_Z_X && p.element_log2 == 4 {
                assert_eq!(made.err(), Some(Error::Invalid), "{d:?} {:?}", p.pipes);
                continue;
            }
            let l = made.unwrap();
            let flips = l.flips.unwrap();
            let rows = flips[1..].as_flattened().iter().fold(l.xor, |a, &f| a | f);
            let columns = flips[0].iter().fold(0, |a, &f| a | f);
            let lowest = rows & rows.wrapping_neg();
            assert_eq!(columns & lowest, 0, "{d:?} {:?}", p.pipes);
        }
    }

    /// The pipe configuration changes the XOR modes' addresses, not their
    /// sizes.
    #[test]
    fn series_x_and_series_s_differ_for_64kb_r_x() {
        let d = desc(256, 256, 1, 4, Swizzle::SW_64KB_R_X);
        let x = Layout::for_gpu(&d, Pipes::SERIES_X, 0).unwrap();
        let s = Layout::for_gpu(&d, Pipes::SERIES_S, 0).unwrap();
        assert_eq!((x.size, x.block), (s.size, s.block));
        let mut differ = 0;
        for y in 0..256 {
            for c in 0..256 {
                differ += usize::from(x.offset(0, c, y, 0) != s.offset(0, c, y, 0));
            }
        }
        assert!(differ > 256 * 256 / 2, "{differ}");
        // Without XOR the configuration plays no part.
        let d = desc(256, 256, 1, 4, Swizzle::SW_64KB_D);
        let x = Layout::for_gpu(&d, Pipes::SERIES_X, 7).unwrap();
        let s = Layout::for_gpu(&d, Pipes::SERIES_S, 7).unwrap();
        assert_eq!((x.flips, x.xor), (s.flips, 0));
        // addrlib has no 4KB_R_X pattern: such layouts have a size only.
        let l = Layout::new(&desc(64, 64, 1, 4, Swizzle::SW_4KB_R_X)).unwrap();
        assert!(!l.addressable());
        assert_eq!(l.offset(0, 0, 0, 0), Err(Error::Unsupported));
    }

    /// Detile speed per mode on one core:
    /// `cargo test --release -p victory-formats detile_throughput -- --ignored --nocapture`.
    #[test]
    #[ignore = "benchmark"]
    fn detile_throughput() {
        let modes = [
            Swizzle::SW_4KB_S,
            Swizzle::SW_64KB_D,
            Swizzle::SW_4KB_S_X,
            Swizzle::SW_4KB_D_X,
            Swizzle::SW_64KB_S_T,
            Swizzle::SW_64KB_D_T,
            Swizzle::SW_64KB_Z_X,
            Swizzle::SW_64KB_S_X,
            Swizzle::SW_64KB_D_X,
            Swizzle::SW_64KB_R_X,
        ];
        for swizzle in modes {
            for bytes in [4, 16] {
                let l = Layout::new(&desc(2048, 2048, 1, bytes, swizzle)).unwrap();
                let tiled: Vec<u8> = (0..l.size).map(|i| i as u8).collect();
                let row = 2048 * bytes as usize;
                let mut linear = vec![0u8; row * 2048];
                let runs = 10;
                let started = std::time::Instant::now();
                for _ in 0..runs {
                    l.detile(std::hint::black_box(&tiled), 0, 0, &mut linear, row, 0)
                        .unwrap();
                }
                let secs = started.elapsed().as_secs_f64() / f64::from(runs);
                println!(
                    "{swizzle:?} {bytes} B: {:.0} MB/s",
                    linear.len() as f64 / secs / 1e6
                );
            }
        }
    }

    /// Reference element-by-element detiler using `Layout::offset`, independent of
    /// `walk`, used to verify 100% bit-for-bit equality of the 64 KiB AVX2 detiling fast path.
    fn reference_detile_by_offset(
        layout: &Layout,
        tiled: &[u8],
        mip: u32,
        slice: u32,
        linear: &mut [u8],
        row_pitch: usize,
        depth_pitch: usize,
    ) {
        let m = &layout.mips[mip as usize];
        let n = layout.desc.element_bytes as usize;
        let first = if layout.desc.dimension == Dimension::Tex3d {
            0
        } else {
            slice
        };
        for z in 0..m.depth {
            for y in 0..m.height {
                for x in 0..m.width {
                    let src_off = layout.offset(mip, x, y, first + z).unwrap() as usize;
                    let dst_off =
                        z as usize * depth_pitch + y as usize * row_pitch + x as usize * n;
                    linear[dst_off..dst_off + n].copy_from_slice(&tiled[src_off..src_off + n]);
                }
            }
        }
    }

    #[test]
    fn detile_avx2_switch_defaults_off_and_parses_opt_in() {
        assert!(!parse_detile_avx2_switch(None));
        assert!(!parse_detile_avx2_switch(Some("")));
        assert!(!parse_detile_avx2_switch(Some("0")));
        assert!(!parse_detile_avx2_switch(Some("off")));
        assert!(!parse_detile_avx2_switch(Some("false")));
        assert!(!parse_detile_avx2_switch(Some("no")));
        assert!(parse_detile_avx2_switch(Some("1")));
        assert!(parse_detile_avx2_switch(Some(" 1 ")));
        assert!(parse_detile_avx2_switch(Some("on")));
        assert!(parse_detile_avx2_switch(Some("true")));
        assert!(parse_detile_avx2_switch(Some("YES")));
        if std::env::var_os("VICTORY_DETILE_AVX2").is_none() {
            assert!(!detile_avx2_enabled());
        }
    }

    #[test]
    fn detile_64kb_bcn_avx2_bit_exact_against_reference_offset() {
        let swizzles = [
            Swizzle::SW_64KB_S,
            Swizzle::SW_64KB_D,
            Swizzle::SW_64KB_S_T,
            Swizzle::SW_64KB_D_T,
            Swizzle::SW_64KB_Z_X,
            Swizzle::SW_64KB_S_X,
            Swizzle::SW_64KB_D_X,
            Swizzle::SW_64KB_R_X,
        ];
        // (width_texels, height_texels, array_slices, mips, element_bytes)
        // Covers power-of-two, non-power-of-two, partial tiles, multi-tile, mip chains + tail,
        // and both 8B (BC1/BC4) and 16B (BC2/BC3/BC5/BC6H/BC7) formats.
        let configs = [
            (512u32, 512u32, 1u32, 8u32, 8u32), // 128x128 blocks (1x2 tiles), full mip chain
            (512, 512, 1, 8, 16),               // 128x128 blocks (2x2 tiles), full mip chain
            (777, 513, 1, 5, 8), // non-POT partial right & bottom tiles (195x129 blocks)
            (777, 513, 1, 5, 16), // non-POT partial tiles + odd block count (195x129 blocks)
            (300, 180, 2, 4, 8), // array texture, partial tiles
            (300, 180, 2, 4, 16), // array texture, partial tiles
            (40, 28, 1, 3, 8),   // smaller than one 64 KiB tile
            (40, 28, 1, 3, 16),  // smaller than one 64 KiB tile
            (1024, 512, 1, 3, 16), // 256x128 blocks (4x2 tiles)
        ];

        for &pipes in &[Pipes::SERIES_X, Pipes::SERIES_S] {
            for &pbx in &[0u32, 1, 7, 31] {
                for &swizzle in &swizzles {
                    for &(width, height, depth, mips, element_bytes) in &configs {
                        // Z-order swizzles only apply to non-BC depth/stencil (`block == 1 && element_bytes <= 8`).
                        if swizzle == Swizzle::SW_64KB_Z_X && element_bytes > 8 {
                            continue;
                        }
                        let block = if swizzle == Swizzle::SW_64KB_Z_X { 1 } else { 4 };
                        let d = Desc {
                            dimension: Dimension::Tex2d,
                            width,
                            height,
                            depth,
                            mips,
                            element_bytes,
                            block,
                            samples: 1,
                            swizzle,
                        };
                        let layout = Layout::for_gpu(&d, pipes, pbx).unwrap();
                        let tiled_src: Vec<u8> = (0..layout.size as usize)
                            .map(|i| {
                                i.wrapping_mul(37)
                                    .wrapping_add(i >> 7)
                                    .wrapping_add(pbx as usize)
                                    as u8
                            })
                            .collect();
                        let test_mips = [
                            0,
                            layout.mips.len() as u32 / 2,
                            layout.mips.len() as u32 - 1,
                        ];
                        for mip in test_mips {
                            let m = &layout.mips[mip as usize];
                            // Test D3D12 256B-aligned row pitches.
                            let row_pitch =
                                (m.width as usize * element_bytes as usize).next_multiple_of(256);
                            let depth_pitch = row_pitch * m.height as usize;
                            for slice in 0..depth {
                                let mut expected = vec![0xCCu8; depth_pitch];
                                reference_detile_by_offset(
                                    &layout,
                                    &tiled_src,
                                    mip,
                                    slice,
                                    &mut expected,
                                    row_pitch,
                                    depth_pitch,
                                );

                                let mut got_avx2 = vec![0xCCu8; depth_pitch];
                                layout
                                    .walk_avx2::<true>(
                                        &tiled_src,
                                        &mut got_avx2,
                                        mip,
                                        slice,
                                        row_pitch,
                                        depth_pitch,
                                    )
                                    .unwrap();
                                assert_eq!(
                                    got_avx2, expected,
                                    "avx2 detile mismatch: {swizzle:?} {element_bytes}B {pipes:?} pbx={pbx} {width}x{height} mip={mip} slice={slice}"
                                );

                                let mut got_default = vec![0xCCu8; depth_pitch];
                                layout
                                    .detile(
                                        &tiled_src,
                                        mip,
                                        slice,
                                        &mut got_default,
                                        row_pitch,
                                        depth_pitch,
                                    )
                                    .unwrap();
                                assert_eq!(
                                    got_default, expected,
                                    "default detile mismatch: {swizzle:?} {element_bytes}B {pipes:?} pbx={pbx} {width}x{height} mip={mip} slice={slice}"
                                );

                                // Round-trip tile check against legacy tile path.
                                let mut tiled_ref = vec![0x33u8; layout.size as usize];
                                let mut tiled_got = vec![0x33u8; layout.size as usize];
                                layout
                                    .walk_legacy::<false>(
                                        &expected,
                                        &mut tiled_ref,
                                        mip,
                                        slice,
                                        row_pitch,
                                        depth_pitch,
                                    )
                                    .unwrap();
                                layout
                                    .walk_avx2::<false>(
                                        &expected,
                                        &mut tiled_got,
                                        mip,
                                        slice,
                                        row_pitch,
                                        depth_pitch,
                                    )
                                    .unwrap();
                                assert_eq!(
                                    tiled_got, tiled_ref,
                                    "avx2 tile mismatch: {swizzle:?} {element_bytes}B {pipes:?} pbx={pbx} {width}x{height} mip={mip} slice={slice}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "benchmark"]
    fn detile_64kb_bcn_benchmark() {
        let modes = [
            ("SW_64KB_S", Swizzle::SW_64KB_S),
            ("SW_64KB_D", Swizzle::SW_64KB_D),
            ("SW_64KB_S_X", Swizzle::SW_64KB_S_X),
            ("SW_64KB_D_X", Swizzle::SW_64KB_D_X),
            ("SW_64KB_R_X", Swizzle::SW_64KB_R_X),
        ];
        // Real BCn textures: 2048x2048 BC1 (512x512 8B = 2 MiB) & 2048x2048 BC7 (512x512 16B = 4 MiB)
        // plus 4096x4096 BC7 (1024x1024 16B = 16 MiB).
        let cases = [
            ("2048x2048 BC1 (2 MiB)", 2048u32, 2048u32, 8u32, 80u32),
            ("2048x2048 BC7 (4 MiB)", 2048u32, 2048u32, 16u32, 40u32),
            ("4096x4096 BC7 (16 MiB)", 4096u32, 4096u32, 16u32, 12u32),
        ];
        for (label, w, h, bpe, runs) in cases {
            println!("=== {label} ===");
            for (name, swizzle) in modes {
                let d = Desc {
                    dimension: Dimension::Tex2d,
                    width: w,
                    height: h,
                    depth: 1,
                    mips: 1,
                    element_bytes: bpe,
                    block: 4,
                    samples: 1,
                    swizzle,
                };
                let l = Layout::for_gpu(&d, Pipes::SERIES_X, 0).unwrap();
                let m = &l.mips[0];
                let row = (m.width as usize * bpe as usize).next_multiple_of(256);
                let lin_len = row * m.height as usize;
                let tiled: Vec<u8> = (0..l.size).map(|i| i as u8).collect();
                let mut lin_old = vec![0u8; lin_len];
                let mut lin_new = vec![0u8; lin_len];

                // Warm up & verify bit-exact equality.
                l.walk_legacy::<true>(&tiled, &mut lin_old, 0, 0, row, lin_len)
                    .unwrap();
                l.walk_avx2::<true>(&tiled, &mut lin_new, 0, 0, row, lin_len).unwrap();
                assert_eq!(lin_new, lin_old);

                let t0 = std::time::Instant::now();
                for _ in 0..runs {
                    l.walk_legacy::<true>(
                        std::hint::black_box(&tiled),
                        &mut lin_old,
                        0,
                        0,
                        row,
                        lin_len,
                    )
                    .unwrap();
                }
                let s_old = t0.elapsed().as_secs_f64() / f64::from(runs);

                let t1 = std::time::Instant::now();
                for _ in 0..runs {
                    l.walk_avx2::<true>(
                        std::hint::black_box(&tiled),
                        &mut lin_new,
                        0,
                        0,
                        row,
                        lin_len,
                    )
                    .unwrap();
                }
                let s_new = t1.elapsed().as_secs_f64() / f64::from(runs);

                let mb = lin_len as f64 / 1e6;
                println!(
                    "  {name:11}: legacy={:6.0} MB/s | avx2={:6.0} MB/s ({:.2}x)",
                    mb / s_old,
                    mb / s_new,
                    s_old / s_new,
                );
            }
        }
    }
}

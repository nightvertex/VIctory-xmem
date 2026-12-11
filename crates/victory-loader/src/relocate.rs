//! Relocating static data tables out of a mapped PE32+ image with extra tail
//! room, and retargeting every RIP-relative instruction that references them.
//!
//! Discovery (`search`, `function_ends`) is portable so it can be unit-tested
//! on synthetic PE32+ images on any host; in-memory rewriting (`move_data`) is
//! Windows-only.

use std::ops::Range;

#[cfg(windows)]
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
#[cfg(windows)]
use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::x86_decode::{DecodedInsn, decode_insn};

/// A static data range inside the image to relocate with extra room behind it.
#[derive(Debug, Clone, Copy)]
pub struct Moved {
    /// Offset and original byte length in the image.
    pub rva: u32,
    pub len: u32,
    /// Bytes allocated in the relocated block (`>= len`; tail is zeroed).
    pub room: u32,
    /// Expected number of RIP-relative references in executable sections.
    pub sites: u32,
    /// Explicit instruction RVAs reaching this range from outside `[rva, rva + len)`.
    pub extra: &'static [u32],
    /// Explicit `(disp_field_rva, expected_disp32)` entries reached from a base
    /// register pointing to a containing object that stays in place.
    pub fields: &'static [(u32, i32)],
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MoveError {
    #[error("the image's headers cannot be read")]
    Headers,
    #[error("range {0} (title+{1:#x}) has {2} references in this image, not {3}")]
    Sites(usize, u32, u32, u32),
    #[error("an absolute pointer at title+{0:#x} points into range {1}")]
    Pointer(u32, usize),
    #[error("the operand at title+{0:#x} may address range {1} from the image base")]
    ImageRelative(u32, usize),
    #[error("the instruction at title+{0:#x} named for range {1} has no RIP-relative operand")]
    Extra(u32, usize),
    #[error("no room near the image for {0:#x} bytes")]
    NoRoom(usize),
    #[error("the block of ours is out of reach of the reference at title+{0:#x}")]
    Reach(u32),
    #[error("the code at title+{0:#x} cannot be made writable")]
    Protect(u32),
}

struct Layout {
    code: Vec<Range<u32>>,
    functions: Vec<(u32, u32)>,
    pointers: Vec<u32>,
}

/// # Safety
/// `base` is a mapped PE32+ image.
unsafe fn layout(base: usize) -> Option<Layout> {
    // SAFETY: reads PE headers and directories inside the mapped image.
    unsafe {
        let u16_at = |at: usize| ((base + at) as *const u16).read_unaligned();
        let u32_at = |at: usize| ((base + at) as *const u32).read_unaligned();
        if u16_at(0) != 0x5A4D {
            return None;
        }
        let pe = u32_at(0x3C) as usize;
        if u32_at(pe) != 0x4550 || u16_at(pe + 24) != 0x20B {
            return None;
        }
        let sections = u16_at(pe + 6) as usize;
        let optional = pe + 24;
        let first = optional + u16_at(pe + 20) as usize;
        let directory = |i: usize| {
            (
                u32_at(optional + 112 + 8 * i),
                u32_at(optional + 112 + 8 * i + 4),
            )
        };
        let mut code = Vec::new();
        for s in 0..sections {
            let at = first + 40 * s;
            if u32_at(at + 36) & 0x2000_0000 != 0 {
                let start = u32_at(at + 12);
                let vsize = u32_at(at + 8);
                if vsize > 0 {
                    code.push(start..start + vsize);
                }
            }
        }
        let (table, size) = directory(3);
        let mut functions = Vec::new();
        if table != 0 && size >= 12 {
            functions = (0..size as usize / 12)
                .map(|i| {
                    (
                        u32_at(table as usize + 12 * i),
                        u32_at(table as usize + 12 * i + 4),
                    )
                })
                .filter(|&(b, e)| b < e)
                .collect();
            functions.sort_unstable();
        }
        let (relocations, size) = directory(5);
        let mut pointers = Vec::new();
        if relocations != 0 && size >= 8 {
            let mut at = relocations as usize;
            let end = at + size as usize;
            while at + 8 <= end {
                let (page, block) = (u32_at(at), u32_at(at + 4) as usize);
                if block < 8 || at + block > end {
                    break;
                }
                for e in (at + 8..at + block).step_by(2) {
                    let entry = u16_at(e);
                    if entry >> 12 == 10 {
                        // IMAGE_REL_BASED_DIR64
                        pointers.push(page + u32::from(entry & 0xFFF));
                    }
                }
                at += block;
            }
        }
        Some(Layout {
            code,
            functions,
            pointers,
        })
    }
}

/// Returns the range index in sorted `ranges` that contains `rva`.
fn holder(ranges: &[(u32, u32, usize)], rva: u32) -> Option<usize> {
    let i = ranges.partition_point(|&(begin, ..)| begin <= rva);
    let (begin, len, index) = *ranges.get(i.checked_sub(1)?)?;
    (rva - begin < len).then_some(index)
}

/// One discovered displacement field in the image's code and which range it targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Site {
    pub field: u32,
    pub range: usize,
}

/// Decodes `[begin, end)` of `base`, skipping `0xCC` padding and advancing one
/// byte past any unrecognized byte sequence.
///
/// # Safety
/// `[base + begin, base + end)` is mapped code.
unsafe fn decode(base: usize, begin: u32, end: u32, mut each: impl FnMut(u32, DecodedInsn)) {
    // SAFETY: by contract.
    let bytes = unsafe {
        std::slice::from_raw_parts((base + begin as usize) as *const u8, (end - begin) as usize)
    };
    let mut at = 0usize;
    while at < bytes.len() {
        if bytes[at] == 0xCC {
            at += 1;
            continue;
        }
        let mut cur = at;
        while cur < bytes.len() {
            let rva = begin + cur as u32;
            let ip = base as u64 + u64::from(rva);
            let Some(ins) = decode_insn(&bytes[cur..], ip) else {
                break;
            };
            each(rva, ins);
            cur += ins.len;
        }
        at = if cur > at { cur } else { at + 1 };
    }
}

/// Finds every RIP-relative reference to `moved` across the mapped PE32+ image
/// at `base`, checking exact site counts and rejecting absolute or image-relative
/// references into any moved range.
///
/// # Safety
/// `base` points to a mapped PE32+ image.
pub unsafe fn search(
    base: usize,
    moved: &[Moved],
) -> Result<(Vec<Site>, u32, u32, Vec<Range<u32>>), MoveError> {
    // SAFETY: mapped PE32+ image, by contract.
    let layout = unsafe { layout(base) }.ok_or(MoveError::Headers)?;
    let mut ranges: Vec<(u32, u32, usize)> = moved
        .iter()
        .enumerate()
        .map(|(i, m)| (m.rva, m.len, i))
        .collect();
    ranges.sort_unstable();
    let (lowest, highest) = match (ranges.first(), ranges.last()) {
        (Some(first), Some(last)) => (first.0, last.0 + last.1),
        _ => return Ok((Vec::new(), 0, 0, layout.code)),
    };

    for &at in &layout.pointers {
        // SAFETY: relocated DIR64 pointer inside the mapped image.
        let to = unsafe { ((base + at as usize) as *const u64).read_unaligned() };
        if let Some(range) = to
            .checked_sub(base as u64)
            .and_then(|rva| holder(&ranges, u32::try_from(rva).ok()?))
        {
            return Err(MoveError::Pointer(at, range));
        }
    }

    let mut candidates: Vec<u32> = Vec::new();
    for section in &layout.code {
        // SAFETY: executable section inside the mapped image.
        let code = unsafe {
            std::slice::from_raw_parts((base + section.start as usize) as *const u8, section.len())
        };
        for (i, w) in code.windows(4).enumerate() {
            let value = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
            let next = section.start.wrapping_add(i as u32 + 4).wrapping_add(value);
            if next.wrapping_sub(lowest.wrapping_sub(4)) >= highest - lowest + 4
                && value.wrapping_sub(lowest) >= highest - lowest
            {
                continue;
            }
            if [0u32, 1, 2, 4]
                .iter()
                .any(|&tail| holder(&ranges, next.wrapping_add(tail)).is_some())
                || holder(&ranges, value).is_some()
            {
                candidates.push(section.start + i as u32);
            }
        }
    }

    let mut sites: Vec<Site> = Vec::new();
    let mut counts = vec![0u32; moved.len()];
    let mut done_until = 0u32;
    let mut c = 0usize;
    while c < candidates.len() {
        let at = candidates[c];
        if at < done_until {
            c += 1;
            continue;
        }
        let Some(section) = layout.code.iter().find(|s| s.contains(&at)) else {
            c += 1;
            continue;
        };
        let i = layout.functions.partition_point(|&(begin, _)| begin <= at);
        let (begin, end) = match i.checked_sub(1).map(|i| layout.functions[i]) {
            Some((begin, end)) if at < end => (begin, end),
            before => (
                before.map_or(section.start, |(_, end)| end.max(section.start)),
                layout
                    .functions
                    .get(i)
                    .map_or(section.end, |&(begin, _)| begin.min(section.end)),
            ),
        };
        let mut image_relative = None;
        // SAFETY: code range inside the mapped executable section.
        unsafe {
            decode(base, begin, end, |rva, ins| {
                if !ins.has_memory || ins.disp_size != 4 {
                    return;
                }
                if ins.is_ip_rel {
                    let ip = base as u64 + u64::from(rva);
                    let to = ins.ip_rel_memory_address(ip).wrapping_sub(base as u64);
                    if let Some(range) = u32::try_from(to).ok().and_then(|to| holder(&ranges, to)) {
                        sites.push(Site {
                            field: rva + u32::from(ins.disp_offset),
                            range,
                        });
                        counts[range] += 1;
                    }
                } else if ins.has_base_or_index
                    && let Some(range) = holder(&ranges, ins.disp as u32)
                {
                    image_relative.get_or_insert((rva, range));
                }
            });
        }
        if let Some((rva, range)) = image_relative {
            return Err(MoveError::ImageRelative(rva, range));
        }
        done_until = end;
        c += 1;
    }

    for (i, m) in moved.iter().enumerate() {
        if counts[i] != m.sites {
            return Err(MoveError::Sites(i, m.rva, counts[i], m.sites));
        }
    }

    let mut outside: Vec<Site> = Vec::new();
    for (range, m) in moved.iter().enumerate() {
        for &at in m.extra {
            // SAFETY: instruction inside the mapped image, per table.
            let bytes =
                unsafe { std::slice::from_raw_parts((base + at as usize) as *const u8, 15) };
            let ip = base as u64 + u64::from(at);
            let field = decode_insn(bytes, ip)
                .filter(|ins| ins.is_ip_rel && ins.disp_size == 4)
                .map(|ins| at + u32::from(ins.disp_offset))
                .ok_or(MoveError::Extra(at, range))?;
            outside.push(Site { field, range });
        }
        for &(field, value) in m.fields {
            // SAFETY: displacement field inside the mapped image, per table.
            if unsafe { ((base + field as usize) as *const i32).read_unaligned() } != value {
                return Err(MoveError::Extra(field, range));
            }
            outside.push(Site { field, range });
        }
    }
    sites.append(&mut outside);
    Ok((sites, lowest, highest, layout.code))
}

/// Moves every range of `moved` to near writable memory (preserving address
/// mod 64) and retargets every discovered reference.
///
/// # Safety
/// `base` is the mapped title image for this table; no title code has run yet.
#[cfg(windows)]
pub unsafe fn move_data(base: usize, moved: &[Moved]) -> Result<Vec<usize>, MoveError> {
    // SAFETY: forwarded from caller.
    let (sites, lowest, highest, code) = unsafe { search(base, moved) }?;
    if moved.is_empty() {
        return Ok(Vec::new());
    }

    let span =
        |m: &Moved| ((m.rva & 63) as usize + m.room.max(m.len) as usize).next_multiple_of(64);
    let total: usize = moved.iter().map(span).sum();
    let block = crate::tls::near_block(base + lowest as usize, (highest - lowest) as usize, total)
        .map_err(|_| MoveError::NoRoom(total))? as usize;
    let mut homes = Vec::with_capacity(moved.len());
    let mut next = block;
    for m in moved {
        homes.push(next + (m.rva & 63) as usize);
        next += span(m);
    }
    let aimed: Vec<(u32, i32)> = sites
        .iter()
        .map(|s| {
            let delta = homes[s.range] as i64 - (base + moved[s.range].rva as usize) as i64;
            // SAFETY: displacement field inside the mapped image.
            let old = unsafe { ((base + s.field as usize) as *const i32).read_unaligned() };
            i32::try_from(old as i64 + delta)
                .map(|new| (s.field, new))
                .map_err(|_| MoveError::Reach(s.field))
        })
        .collect::<Result<_, _>>()?;

    // SAFETY: copies original table bytes into our allocation and patches code
    // sections before any title thread runs.
    unsafe {
        for (m, &home) in moved.iter().zip(&homes) {
            std::ptr::copy_nonoverlapping(
                (base + m.rva as usize) as *const u8,
                home as *mut u8,
                m.len as usize,
            );
        }
        for section in &code {
            let start = base + section.start as usize;
            let mut old = 0u32;
            if VirtualProtect(
                start as *const _,
                section.len(),
                PAGE_EXECUTE_READWRITE,
                &mut old,
            ) == 0
            {
                return Err(MoveError::Protect(section.start));
            }
            for &(field, new) in aimed.iter().filter(|(field, _)| section.contains(field)) {
                ((base + field as usize) as *mut i32).write_unaligned(new);
            }
            VirtualProtect(start as *const _, section.len(), old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), start as *const _, section.len());
        }
    }
    tracing::debug!(
        ranges = moved.len(),
        references = aimed.len(),
        block = format_args!("{block:#x}"),
        bytes = total,
        "title data: moved"
    );
    Ok(homes)
}

/// Returns the end RVA of each function in `starts`, from `.pdata` or (for leaf
/// functions outside `.pdata`) by decoding to the first `ret`.
///
/// # Safety
/// `base` is a mapped PE32+ image.
pub unsafe fn function_ends(base: usize, starts: &[u32]) -> Vec<Option<u32>> {
    // SAFETY: forwarded from caller.
    let Some(layout) = (unsafe { layout(base) }) else {
        return vec![None; starts.len()];
    };
    starts
        .iter()
        .map(|&start| {
            let i = layout
                .functions
                .partition_point(|&(begin, _)| begin < start);
            layout
                .functions
                .get(i)
                .filter(|&&(begin, _)| begin == start)
                .map(|&(_, end)| end)
                .or_else(|| {
                    let limit = layout
                        .functions
                        .get(i)
                        .map_or(u32::MAX, |&(begin, _)| begin)
                        .min(start.saturating_add(256));
                    layout
                        .functions
                        .get(i.wrapping_sub(1))
                        .is_none_or(|&(_, end)| end <= start)
                        .then_some(())?;
                    // SAFETY: mapped code starting at `start`, by contract.
                    let bytes = unsafe {
                        std::slice::from_raw_parts(
                            (base + start as usize) as *const u8,
                            (limit - start) as usize,
                        )
                    };
                    let mut off = 0usize;
                    while off < bytes.len() {
                        let ip = u64::from(start) + off as u64;
                        let ins = decode_insn(&bytes[off..], ip)?;
                        off += ins.len;
                        if ins.is_near_ret {
                            return Some(start + off as u32);
                        }
                    }
                    None
                })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a minimal mapped PE32+ image in memory with `.text` at 0x1000,
    /// `.pdata` at 0x2000, `.reloc` at 0x3000, and `.data` at 0x4000.
    fn synthetic_pe(
        code: &[u8],
        pdata: &[(u32, u32)],
        reloc_dir64_rvas: &[u32],
        data_ptrs: &[(u32, u64)],
    ) -> Vec<u8> {
        let mut img = vec![0u8; 0x5000];
        let write_u16 = |buf: &mut [u8], at: usize, v: u16| {
            buf[at..at + 2].copy_from_slice(&v.to_le_bytes());
        };
        let write_u32 = |buf: &mut [u8], at: usize, v: u32| {
            buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
        };
        let write_u64 = |buf: &mut [u8], at: usize, v: u64| {
            buf[at..at + 8].copy_from_slice(&v.to_le_bytes());
        };

        // DOS header
        write_u16(&mut img, 0, 0x5A4D);
        let pe = 0x80usize;
        write_u32(&mut img, 0x3C, pe as u32);

        // PE32+ header
        write_u32(&mut img, pe, 0x4550);
        write_u16(&mut img, pe + 6, 1); // 1 section (.text)
        write_u16(&mut img, pe + 20, 0xF0); // SizeOfOptionalHeader
        let opt = pe + 24;
        write_u16(&mut img, opt, 0x20B); // PE32+

        // Data directory 3 (.pdata)
        let pdata_size = (pdata.len() * 12) as u32;
        if pdata_size > 0 {
            write_u32(&mut img, opt + 112 + 8 * 3, 0x2000);
            write_u32(&mut img, opt + 112 + 8 * 3 + 4, pdata_size);
            for (i, &(b, e)) in pdata.iter().enumerate() {
                write_u32(&mut img, 0x2000 + i * 12, b);
                write_u32(&mut img, 0x2000 + i * 12 + 4, e);
            }
        }

        // Data directory 5 (.reloc)
        if !reloc_dir64_rvas.is_empty() {
            let block_size = (8 + reloc_dir64_rvas.len() * 2).next_multiple_of(4) as u32;
            write_u32(&mut img, opt + 112 + 8 * 5, 0x3000);
            write_u32(&mut img, opt + 112 + 8 * 5 + 4, block_size);
            let page = reloc_dir64_rvas[0] & !0xFFF;
            write_u32(&mut img, 0x3000, page);
            write_u32(&mut img, 0x3004, block_size);
            for (i, &rva) in reloc_dir64_rvas.iter().enumerate() {
                assert_eq!(rva & !0xFFF, page);
                write_u16(
                    &mut img,
                    0x3008 + i * 2,
                    (10u16 << 12) | ((rva & 0xFFF) as u16),
                );
            }
        }

        // Section header 0: .text (RVA 0x1000, VSize code.len(), executable)
        let sh = opt + 0xF0;
        img[sh..sh + 5].copy_from_slice(b".text");
        write_u32(&mut img, sh + 8, code.len() as u32);
        write_u32(&mut img, sh + 12, 0x1000);
        write_u32(&mut img, sh + 36, 0x6000_0020);
        img[0x1000..0x1000 + code.len()].copy_from_slice(code);

        for &(rva, val) in data_ptrs {
            write_u64(&mut img, rva as usize, val);
        }
        img
    }

    #[test]
    fn finds_rip_relative_sites_and_checks_counts() {
        // Function at 0x1000:
        //   +0: lea rax, [rip + disp] -> target 0x4100 (7 bytes, next = 0x1007, disp = 0x30F9)
        //   +7: mov dword ptr [rip + disp], 5 -> target 0x4104 (10 bytes, next = 0x1011, disp = 0x30F3)
        //   +17: mov rax, gs:[0x58] (must not trigger ImageRelative)
        //   +26: ret
        let mut code = Vec::new();
        code.extend([0x48, 0x8D, 0x05]);
        code.extend((0x4100i32 - 0x1007).to_le_bytes());
        code.extend([0xC7, 0x05]);
        code.extend((0x4104i32 - 0x1011).to_le_bytes());
        code.extend(5u32.to_le_bytes());
        code.extend([0x65, 0x48, 0x8B, 0x04, 0x25, 0x58, 0x00, 0x00, 0x00]);
        code.push(0xC3);

        // Leaf function at 0x1020 (outside .pdata): xor eax, eax; ret
        let leaf_rva = 0x1020u32;
        code.resize(0x20, 0xCC);
        code.extend([0x31, 0xC0, 0xC3]);

        let img = synthetic_pe(&code, &[(0x1000, 0x101B)], &[], &[]);
        let moved = [Moved {
            rva: 0x4100,
            len: 0x18,
            room: 0x80,
            sites: 2,
            extra: &[],
            fields: &[],
        }];

        // SAFETY: `img` is a valid synthetic mapped PE32+ buffer.
        let (sites, lowest, highest, _) = unsafe { search(img.as_ptr() as usize, &moved) }.unwrap();
        assert_eq!(lowest, 0x4100);
        assert_eq!(highest, 0x4118);
        assert_eq!(
            sites,
            vec![
                Site {
                    field: 0x1003,
                    range: 0
                },
                Site {
                    field: 0x1009,
                    range: 0
                },
            ]
        );

        let wrong = [Moved {
            sites: 3,
            ..moved[0]
        }];
        // SAFETY: as above.
        assert_eq!(
            unsafe { search(img.as_ptr() as usize, &wrong) },
            Err(MoveError::Sites(0, 0x4100, 2, 3))
        );

        // SAFETY: as above.
        let ends = unsafe { function_ends(img.as_ptr() as usize, &[0x1000, leaf_rva]) };
        assert_eq!(ends, vec![Some(0x101B), Some(leaf_rva + 3)]);
    }

    #[test]
    fn rejects_relocated_pointer_and_image_relative_operand() {
        // Relocated pointer at 0x4200 pointing to base + 0x4108 (inside moved range).
        let code = [0xC3u8];
        let mut img = synthetic_pe(&code, &[(0x1000, 0x1001)], &[0x4200], &[]);
        let base = img.as_ptr() as usize;
        let ptr_val = (base + 0x4108) as u64;
        img[0x4200..0x4208].copy_from_slice(&ptr_val.to_le_bytes());
        let moved = [Moved {
            rva: 0x4100,
            len: 0x20,
            room: 0x40,
            sites: 0,
            extra: &[],
            fields: &[],
        }];
        // SAFETY: synthetic mapped PE32+ buffer.
        assert_eq!(
            unsafe { search(img.as_ptr() as usize, &moved) },
            Err(MoveError::Pointer(0x4200, 0))
        );

        // Image-relative operand: mov eax, [rbx + 0x4104] -> 8B 83 04 41 00 00
        let mut code2 = vec![0x8B, 0x83];
        code2.extend(0x4104u32.to_le_bytes());
        code2.push(0xC3);
        let img2 = synthetic_pe(&code2, &[(0x1000, 0x1007)], &[], &[]);
        // SAFETY: synthetic mapped PE32+ buffer.
        assert_eq!(
            unsafe { search(img2.as_ptr() as usize, &moved) },
            Err(MoveError::ImageRelative(0x1000, 0))
        );
    }
}

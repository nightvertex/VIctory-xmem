//! Pure-Rust x86-64 (plus SSE/AVX/AVX2/FMA/BMI/SSE4a) instruction decoder for
//! load-time code analysis: RIP-relative reference discovery (`relocate`),
//! leaf-function end detection, and safe prologue displacement (`replay`).
//!
//! Portable so unit tests run natively on any host without external crates.

/// Control-flow class of a decoded x86-64 instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flow {
    Next,
    DirectCall,
    ConditionalBranch,
    UnconditionalBranch,
    Return,
    Other,
}

/// Decoded properties of a single x86-64 instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DecodedInsn {
    pub len: usize,
    pub flow: Flow,
    pub has_memory: bool,
    pub is_ip_rel: bool,
    /// True when a non-RIP-relative memory operand uses a base or index register
    /// (false for pure `[disp32]` absolute addressing such as `gs:[0x58]`).
    pub has_base_or_index: bool,
    pub disp_offset: u8,
    pub disp_size: u8,
    /// Sign-extended displacement when `disp_size > 0`.
    pub disp: i64,
    /// Near relative target for direct calls and relative branches.
    pub branch_target: u64,
    /// True for `ret` (`0xC3`) and `ret imm16` (`0xC2`).
    pub is_near_ret: bool,
}

impl DecodedInsn {
    /// Effective address of a RIP-relative memory operand at `ip`.
    pub(crate) fn ip_rel_memory_address(self, ip: u64) -> u64 {
        ip.wrapping_add(self.len as u64)
            .wrapping_add_signed(self.disp)
    }
}

#[derive(Debug, Clone, Copy)]
struct ModRm {
    len: usize,
    reg: u8,
    has_memory: bool,
    is_ip_rel: bool,
    has_base_or_index: bool,
    disp_offset: u8,
    disp_size: u8,
    disp: i64,
}

fn parse_modrm(code: &[u8], at: usize, rex_x: bool, vsib: bool) -> Option<ModRm> {
    let modrm = *code.get(at)?;
    let md = modrm >> 6;
    let reg = (modrm >> 3) & 7;
    let rm = modrm & 7;
    if md == 3 {
        return Some(ModRm {
            len: 1,
            reg,
            has_memory: false,
            is_ip_rel: false,
            has_base_or_index: false,
            disp_offset: 0,
            disp_size: 0,
            disp: 0,
        });
    }

    let (disp_at, disp_size, is_ip_rel, has_base_or_index) = if rm == 4 {
        let sib = *code.get(at + 1)?;
        let sib_base = sib & 7;
        let sib_index = (sib >> 3) & 7;
        let has_index = vsib || sib_index != 4 || rex_x;
        match md {
            0 if sib_base == 5 => (at + 2, 4usize, false, has_index),
            0 => (at + 2, 0, false, true),
            1 => (at + 2, 1, false, true),
            _ => (at + 2, 4, false, true),
        }
    } else {
        match md {
            0 if rm == 5 => (at + 1, 4, true, false),
            0 => (at + 1, 0, false, true),
            1 => (at + 1, 1, false, true),
            _ => (at + 1, 4, false, true),
        }
    };

    let end = disp_at + disp_size;
    if end > code.len() {
        return None;
    }
    let disp = match disp_size {
        0 => 0,
        1 => i64::from(code[disp_at] as i8),
        4 => i64::from(i32::from_le_bytes(
            code[disp_at..disp_at + 4].try_into().ok()?,
        )),
        _ => return None,
    };

    Some(ModRm {
        len: end - at,
        reg,
        has_memory: true,
        is_ip_rel,
        has_base_or_index,
        disp_offset: if disp_size > 0 { disp_at as u8 } else { 0 },
        disp_size: disp_size as u8,
        disp,
    })
}

/// Decodes one x86-64 instruction at the start of `code` (address `ip`).
/// Returns `None` on invalid, unsupported, or truncated encodings.
pub(crate) fn decode_insn(code: &[u8], ip: u64) -> Option<DecodedInsn> {
    let mut i = 0usize;
    let (mut p66, mut p67, mut rep, mut rex) = (false, false, 0u8, 0u8);
    while let Some(&b) = code.get(i) {
        match b {
            0x66 => {
                p66 = true;
                rex = 0;
                i += 1;
            }
            0x67 => {
                p67 = true;
                rex = 0;
                i += 1;
            }
            0xF2 | 0xF3 => {
                rep = b;
                rex = 0;
                i += 1;
            }
            0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 | 0xF0 => {
                rex = 0;
                i += 1;
            }
            0x40..=0x4F => {
                rex = b;
                i += 1;
            }
            _ => break,
        }
        if i >= 15 {
            return None;
        }
    }

    let rex_w = rex & 8 != 0;
    let rex_x = rex & 2 != 0;
    let immz = || if p66 && !rex_w { 2usize } else { 4usize };
    let op = *code.get(i)?;

    let mut flow = Flow::Next;
    let mut modrm: Option<ModRm> = None;
    let mut rel_disp: Option<i64> = None;
    let mut is_near_ret = false;

    let len = match op {
        // VEX2: C5 [R vvvv L pp] opcode ...
        0xC5 if rex == 0 && !p66 && rep == 0 => {
            let vop = *code.get(i + 2)?;
            if vop == 0x77 {
                i + 3
            } else {
                let m = parse_modrm(code, i + 3, false, false)?;
                let imm = usize::from(matches!(vop, 0x70..=0x73 | 0xC2 | 0xC4..=0xC6));
                modrm = Some(m);
                i + 3 + m.len + imm
            }
        }
        // VEX3: C4 [R X B m-mmmm] [W vvvv L pp] opcode ...
        0xC4 if rex == 0 && !p66 && rep == 0 => {
            let b1 = *code.get(i + 1)?;
            let map = b1 & 0x1F;
            let vex_x = (b1 & 0x40) == 0;
            let vop = *code.get(i + 3)?;
            match map {
                1 => {
                    if vop == 0x77 {
                        i + 4
                    } else {
                        let m = parse_modrm(code, i + 4, vex_x, false)?;
                        let imm = usize::from(matches!(vop, 0x70..=0x73 | 0xC2 | 0xC4..=0xC6));
                        modrm = Some(m);
                        i + 4 + m.len + imm
                    }
                }
                2 => {
                    let vsib = matches!(vop, 0x90..=0x93);
                    let m = parse_modrm(code, i + 4, vex_x, vsib)?;
                    modrm = Some(m);
                    i + 4 + m.len
                }
                3 => {
                    let m = parse_modrm(code, i + 4, vex_x, false)?;
                    modrm = Some(m);
                    i + 4 + m.len + 1
                }
                _ => return None,
            }
        }
        // 2-byte / 3-byte 0F escape
        0x0F => {
            let op2 = *code.get(i + 1)?;
            match op2 {
                0x38 => {
                    let _op3 = *code.get(i + 2)?;
                    let m = parse_modrm(code, i + 3, rex_x, false)?;
                    modrm = Some(m);
                    i + 3 + m.len
                }
                0x3A => {
                    let _op3 = *code.get(i + 2)?;
                    let m = parse_modrm(code, i + 3, rex_x, false)?;
                    modrm = Some(m);
                    i + 3 + m.len + 1
                }
                0x05 | 0x07 | 0x0B => {
                    flow = Flow::Other;
                    i + 2
                }
                0x06
                | 0x08
                | 0x09
                | 0x0E
                | 0x30..=0x35
                | 0x37
                | 0x77
                | 0xA0..=0xA2
                | 0xA8..=0xAA
                | 0xC8..=0xCF => i + 2,
                0x80..=0x8F if !p66 => {
                    let raw = code.get(i + 2..i + 6)?;
                    rel_disp = Some(i64::from(i32::from_le_bytes(raw.try_into().ok()?)));
                    flow = Flow::ConditionalBranch;
                    i + 6
                }
                0x70..=0x73 | 0xA4 | 0xAC | 0xBA | 0xC2 | 0xC4..=0xC6 => {
                    let m = parse_modrm(code, i + 2, rex_x, false)?;
                    modrm = Some(m);
                    i + 2 + m.len + 1
                }
                // SSE4a immediate forms (66/F2 0F 78 /r ib ib) vs VMREAD (0F 78 /r)
                0x78 => {
                    let m = parse_modrm(code, i + 2, rex_x, false)?;
                    let imm = if !m.has_memory && (rep == 0xF2 || (rep == 0 && p66)) {
                        2
                    } else {
                        0
                    };
                    modrm = Some(m);
                    i + 2 + m.len + imm
                }
                // Hintable multi-byte NOPs: ModRM present, no real memory access.
                0x19..=0x1F => {
                    let m = parse_modrm(code, i + 2, rex_x, false)?;
                    i + 2 + m.len
                }
                // UD1 / UD0
                0xB9 | 0xFF => {
                    let m = parse_modrm(code, i + 2, rex_x, false)?;
                    flow = Flow::Other;
                    modrm = Some(m);
                    i + 2 + m.len
                }
                0x00..=0x03
                | 0x0D
                | 0x10..=0x18
                | 0x20..=0x23
                | 0x28..=0x2F
                | 0x40..=0x4F
                | 0x50..=0x6F
                | 0x74..=0x76
                | 0x79
                | 0x7C..=0x7F
                | 0x90..=0x9F
                | 0xA3
                | 0xA5
                | 0xAB
                | 0xAD..=0xAF
                | 0xB0..=0xB8
                | 0xBB..=0xBF
                | 0xC0..=0xC1
                | 0xC3
                | 0xC7
                | 0xD0..=0xFE => {
                    let m = parse_modrm(code, i + 2, rex_x, false)?;
                    modrm = Some(m);
                    i + 2 + m.len
                }
                _ => return None,
            }
        }
        // LEA: must be a memory operand
        0x8D => {
            let m = parse_modrm(code, i + 1, rex_x, false)?;
            if !m.has_memory {
                return None;
            }
            modrm = Some(m);
            i + 1 + m.len
        }
        // Standard 1-byte ModRM without immediate
        0x00..=0x03
        | 0x08..=0x0B
        | 0x10..=0x13
        | 0x18..=0x1B
        | 0x20..=0x23
        | 0x28..=0x2B
        | 0x30..=0x33
        | 0x38..=0x3B
        | 0x63
        | 0x84..=0x8C
        | 0x8E
        | 0xD0..=0xD3
        | 0xD8..=0xDF => {
            let m = parse_modrm(code, i + 1, rex_x, false)?;
            modrm = Some(m);
            i + 1 + m.len
        }
        // Group 4: INC / DEC r/m8 (/0, /1 only)
        0xFE => {
            let m = parse_modrm(code, i + 1, rex_x, false)?;
            if m.reg > 1 {
                return None;
            }
            modrm = Some(m);
            i + 1 + m.len
        }
        // Group 5: INC/DEC/PUSH (/0, /1, /6) vs CALL/JMP (/2..=5)
        0xFF => {
            let m = parse_modrm(code, i + 1, rex_x, false)?;
            match m.reg {
                0 | 1 | 6 => {}
                2..=5 => flow = Flow::Other,
                _ => return None,
            }
            modrm = Some(m);
            i + 1 + m.len
        }
        // POP r/m (0x8F /0 only; non-zero reg is invalid on Zen 2)
        0x8F => {
            let m = parse_modrm(code, i + 1, rex_x, false)?;
            if m.reg != 0 {
                return None;
            }
            modrm = Some(m);
            i + 1 + m.len
        }
        // MOV r/m8, imm8 (/0 only)
        0xC6 => {
            let m = parse_modrm(code, i + 1, rex_x, false)?;
            if m.reg != 0 {
                return None;
            }
            modrm = Some(m);
            i + 1 + m.len + 1
        }
        // MOV r/m, immz (/0 only)
        0xC7 => {
            let m = parse_modrm(code, i + 1, rex_x, false)?;
            if m.reg != 0 {
                return None;
            }
            modrm = Some(m);
            i + 1 + m.len + immz()
        }
        // ModRM + imm8
        0x6B | 0x80 | 0x83 | 0xC0 | 0xC1 => {
            let m = parse_modrm(code, i + 1, rex_x, false)?;
            modrm = Some(m);
            i + 1 + m.len + 1
        }
        // ModRM + immz
        0x69 | 0x81 => {
            let m = parse_modrm(code, i + 1, rex_x, false)?;
            modrm = Some(m);
            i + 1 + m.len + immz()
        }
        // Group 3 (F6/F7): /0 and /1 (TEST) take an immediate; /2..=7 do not
        0xF6 => {
            let m = parse_modrm(code, i + 1, rex_x, false)?;
            let imm = usize::from(m.reg <= 1);
            modrm = Some(m);
            i + 1 + m.len + imm
        }
        0xF7 => {
            let m = parse_modrm(code, i + 1, rex_x, false)?;
            let imm = if m.reg <= 1 { immz() } else { 0 };
            modrm = Some(m);
            i + 1 + m.len + imm
        }
        // Near return
        0xC3 => {
            flow = Flow::Return;
            is_near_ret = true;
            i + 1
        }
        0xC2 => {
            flow = Flow::Return;
            is_near_ret = true;
            i + 3
        }
        // Far return / iret
        0xCB | 0xCF => {
            flow = Flow::Return;
            i + 1
        }
        0xCA => {
            flow = Flow::Return;
            i + 3
        }
        // Traps / halt
        0xCC | 0xF1 | 0xF4 => {
            flow = Flow::Other;
            i + 1
        }
        0xCD => {
            flow = Flow::Other;
            i + 2
        }
        // 1-byte opcodes with no operand bytes
        0x50..=0x5F
        | 0x6C..=0x6F
        | 0x90..=0x99
        | 0x9B..=0x9F
        | 0xA4..=0xA7
        | 0xAA..=0xAF
        | 0xC9
        | 0xD7
        | 0xEC..=0xEF
        | 0xF5
        | 0xF8..=0xFD => i + 1,
        // Short relative conditional branches
        0x70..=0x7F | 0xE0..=0xE3 => {
            let rel = *code.get(i + 1)? as i8;
            rel_disp = Some(i64::from(rel));
            flow = Flow::ConditionalBranch;
            i + 2
        }
        // Short relative unconditional jump
        0xEB => {
            let rel = *code.get(i + 1)? as i8;
            rel_disp = Some(i64::from(rel));
            flow = Flow::UnconditionalBranch;
            i + 2
        }
        // 1-byte opcode + imm8
        0x04
        | 0x0C
        | 0x14
        | 0x1C
        | 0x24
        | 0x2C
        | 0x34
        | 0x3C
        | 0x6A
        | 0xA8
        | 0xB0..=0xB7
        | 0xE4..=0xE7 => i + 2,
        // ENTER imm16, imm8
        0xC8 => i + 4,
        // 1-byte opcode + immz
        0x05 | 0x0D | 0x15 | 0x1D | 0x25 | 0x2D | 0x35 | 0x3D | 0x68 | 0xA9 => i + 1 + immz(),
        // MOV al/ax/eax/rax, moffs
        0xA0..=0xA3 => i + 1 + if p67 { 4 } else { 8 },
        // MOV r, imm
        0xB8..=0xBF => {
            i + 1
                + if rex_w {
                    8
                } else if p66 {
                    2
                } else {
                    4
                }
        }
        // CALL rel32
        0xE8 if !p66 => {
            let raw = code.get(i + 1..i + 5)?;
            rel_disp = Some(i64::from(i32::from_le_bytes(raw.try_into().ok()?)));
            flow = Flow::DirectCall;
            i + 5
        }
        // JMP rel32
        0xE9 if !p66 => {
            let raw = code.get(i + 1..i + 5)?;
            rel_disp = Some(i64::from(i32::from_le_bytes(raw.try_into().ok()?)));
            flow = Flow::UnconditionalBranch;
            i + 5
        }
        _ => return None,
    };

    if len > 15 || len > code.len() {
        return None;
    }

    let branch_target = rel_disp
        .map(|d| ip.wrapping_add(len as u64).wrapping_add_signed(d))
        .unwrap_or(0);

    let (has_memory, is_ip_rel, has_base_or_index, disp_offset, disp_size, disp) = match modrm {
        Some(m) => (
            m.has_memory,
            m.is_ip_rel,
            m.has_base_or_index,
            m.disp_offset,
            m.disp_size,
            m.disp,
        ),
        None => (false, false, false, 0, 0, 0),
    };

    Some(DecodedInsn {
        len,
        flow,
        has_memory,
        is_ip_rel,
        has_base_or_index,
        disp_offset,
        disp_size,
        disp,
        branch_target,
        is_near_ret,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_rip_relative_and_immediate_tail() {
        // mov dword ptr [rip + 0x05879D7A], 5 (10 bytes: disp at 2, imm32 at 6)
        let bytes = [0xC7, 0x05, 0x7A, 0x9D, 0x87, 0x05, 0x05, 0x00, 0x00, 0x00];
        let ip = 0x1_443C_38DCu64;
        let ins = decode_insn(&bytes, ip).unwrap();
        assert_eq!(ins.len, 10);
        assert_eq!(ins.flow, Flow::Next);
        assert!(ins.has_memory);
        assert!(ins.is_ip_rel);
        assert!(!ins.has_base_or_index);
        assert_eq!(ins.disp_offset, 2);
        assert_eq!(ins.disp_size, 4);
        assert_eq!(ins.ip_rel_memory_address(ip), 0x1_49C3_D660);
    }

    #[test]
    fn distinguishes_absolute_sib_from_indexed_sib() {
        // mov rax, gs:[0x58] -> 65 48 8B 04 25 58 00 00 00 (no base, no index)
        let gs = [0x65, 0x48, 0x8B, 0x04, 0x25, 0x58, 0x00, 0x00, 0x00];
        let ins = decode_insn(&gs, 0x1000).unwrap();
        assert_eq!(ins.len, 9);
        assert!(ins.has_memory);
        assert!(!ins.is_ip_rel);
        assert!(!ins.has_base_or_index);
        assert_eq!(ins.disp, 0x58);

        // mov rax, [r12*8 + 0x123456] -> 4A 8B 04 E5 56 34 12 00 (REX.X=1, sib_index=4 => r12)
        let r12_idx = [0x4A, 0x8B, 0x04, 0xE5, 0x56, 0x34, 0x12, 0x00];
        let ins = decode_insn(&r12_idx, 0x1000).unwrap();
        assert_eq!(ins.len, 8);
        assert!(ins.has_memory);
        assert!(!ins.is_ip_rel);
        assert!(ins.has_base_or_index);
        assert_eq!(ins.disp_size, 4);
        assert_eq!(ins.disp, 0x123456);
    }

    #[test]
    fn decodes_vex_rip_relative_and_branches() {
        // vmovaps xmm0, [rip + 0x100] -> C5 F8 28 05 00 01 00 00
        let vmov = [0xC5, 0xF8, 0x28, 0x05, 0x00, 0x01, 0x00, 0x00];
        let ins = decode_insn(&vmov, 0x2000).unwrap();
        assert_eq!(ins.len, 8);
        assert!(ins.is_ip_rel);
        assert_eq!(ins.disp_offset, 4);
        assert_eq!(ins.ip_rel_memory_address(0x2000), 0x2108);

        // vfmadd213ss xmm0, xmm1, [rip + 0x20] -> C4 E2 71 A9 05 20 00 00 00
        let vfma = [0xC4, 0xE2, 0x71, 0xA9, 0x05, 0x20, 0x00, 0x00, 0x00];
        let ins = decode_insn(&vfma, 0x3000).unwrap();
        assert_eq!(ins.len, 9);
        assert!(ins.is_ip_rel);
        assert_eq!(ins.disp_offset, 5);
        assert_eq!(ins.ip_rel_memory_address(0x3000), 0x3029);

        // jne +0x10 -> 0F 85 10 00 00 00
        let jne = [0x0F, 0x85, 0x10, 0x00, 0x00, 0x00];
        let ins = decode_insn(&jne, 0x4000).unwrap();
        assert_eq!(ins.len, 6);
        assert_eq!(ins.flow, Flow::ConditionalBranch);
        assert_eq!(ins.branch_target, 0x4016);

        // call [rip + 0x40] -> FF 15 40 00 00 00
        let icall = [0xFF, 0x15, 0x40, 0x00, 0x00, 0x00];
        let ins = decode_insn(&icall, 0x5000).unwrap();
        assert_eq!(ins.len, 6);
        assert_eq!(ins.flow, Flow::Other);
        assert!(ins.is_ip_rel);
        assert_eq!(ins.ip_rel_memory_address(0x5000), 0x5046);

        // rep ret -> F3 C3
        let rep_ret = [0xF3, 0xC3];
        let ins = decode_insn(&rep_ret, 0x6000).unwrap();
        assert_eq!(ins.len, 2);
        assert_eq!(ins.flow, Flow::Return);
        assert!(ins.is_near_ret);
    }
}

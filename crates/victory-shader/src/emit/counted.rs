//! Loops that count to a literal: a loop whose one back edge is taken on a
//! compare of a counter with a constant, where the counter starts at a
//! constant and is stepped by a constant once a pass, ends after a number
//! of passes the code states. The lowering leaves the iteration limit
//! (`lower::LOOP_LIMIT`) off such a loop so statically bounded loops (e.g.
//! 1,024-sample pixel loops) are not cut short at 128 iterations.

use std::collections::HashMap;

use crate::gfx10::{Fields, Operand};
use crate::ir::{Exit, Inst, Program, Reg, Value};

/// The most passes a count is followed for. A loop that counts further is
/// not told from one that does not end, and keeps the limit.
const FOLLOWED: u32 = 1 << 20;

#[derive(Clone, Copy)]
enum Rel {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
}

fn holds(rel: Rel, signed: bool, a: u32, b: u32) -> bool {
    let order = if signed {
        (a as i32).cmp(&(b as i32))
    } else {
        a.cmp(&b)
    };
    match rel {
        Rel::Eq => order.is_eq(),
        Rel::Ne => order.is_ne(),
        Rel::Gt => order.is_gt(),
        Rel::Ge => order.is_ge(),
        Rel::Lt => order.is_lt(),
        Rel::Le => order.is_le(),
    }
}

fn immediate(op: Operand) -> Option<u32> {
    match op {
        Operand::Const(c @ 128..=208) => crate::resource::inline(c),
        Operand::Literal(n) => Some(n),
        _ => None,
    }
}

/// A 32-bit scalar compare of a register against either a constant or a second
/// scalar register.
enum Compare {
    Const {
        rel: Rel,
        signed: bool,
        k: u32,
        tested: Value,
    },
    Regs {
        rel: Rel,
        signed: bool,
        lhs: Value,
        rhs: Value,
    },
}

fn flip(rel: Rel) -> Rel {
    match rel {
        Rel::Eq => Rel::Eq,
        Rel::Ne => Rel::Ne,
        Rel::Gt => Rel::Lt,
        Rel::Ge => Rel::Le,
        Rel::Lt => Rel::Gt,
        Rel::Le => Rel::Ge,
    }
}

fn compare(inst: &Inst) -> Option<Compare> {
    let name = inst.name();
    let (immediate_form, rest) = match name.strip_prefix("s_cmpk_") {
        Some(rest) => (true, rest),
        None => (false, name.strip_prefix("s_cmp_")?),
    };
    let (rel, ty) = rest.split_once('_')?;
    let signed = match ty {
        "i32" => true,
        "u32" => false,
        _ => return None,
    };
    let rel = match rel {
        "eq" => Rel::Eq,
        "lg" => Rel::Ne,
        "gt" => Rel::Gt,
        "ge" => Rel::Ge,
        "lt" => Rel::Lt,
        "le" => Rel::Le,
        _ => return None,
    };
    let Fields::Sop { src, imm, .. } = &inst.fields else {
        return None;
    };
    match (immediate_form, src.as_slice(), imm, inst.reads.as_slice()) {
        (true, [Operand::Scalar { dwords: 1, .. }], Some(k), [(Reg::S(_), v)]) => {
            let k = if signed {
                *k as i16 as i32 as u32
            } else {
                u32::from(*k)
            };
            Some(Compare::Const {
                rel,
                signed,
                k,
                tested: *v,
            })
        }
        (false, [Operand::Scalar { dwords: 1, .. }, k], _, [(Reg::S(_), v)]) => {
            Some(Compare::Const {
                rel,
                signed,
                k: immediate(*k)?,
                tested: *v,
            })
        }
        (false, [k, Operand::Scalar { dwords: 1, .. }], _, [(Reg::S(_), v)]) => {
            Some(Compare::Const {
                rel: flip(rel),
                signed,
                k: immediate(*k)?,
                tested: *v,
            })
        }
        (
            false,
            [Operand::Scalar { dwords: 1, .. }, Operand::Scalar { dwords: 1, .. }],
            _,
            [(Reg::S(_), a), (Reg::S(_), b)],
        ) => Some(Compare::Regs {
            rel,
            signed,
            lhs: *a,
            rhs: *b,
        }),
        _ => None,
    }
}

/// A register stepped by a constant: the value stepped and the step.
fn stepped(inst: &Inst) -> Option<(Value, u32)> {
    let Fields::Sop { src, imm, .. } = &inst.fields else {
        return None;
    };
    let [(Reg::S(_), from)] = inst.reads.as_slice() else {
        return None;
    };
    let step = match (inst.name(), src.as_slice(), imm) {
        ("s_add_i32" | "s_add_u32", [Operand::Scalar { dwords: 1, .. }, k], _)
        | ("s_add_i32" | "s_add_u32", [k, Operand::Scalar { dwords: 1, .. }], _) => immediate(*k)?,
        ("s_sub_i32" | "s_sub_u32", [Operand::Scalar { dwords: 1, .. }, k], _) => {
            immediate(*k)?.wrapping_neg()
        }
        ("s_addk_i32", [], Some(k)) => *k as i16 as i32 as u32,
        _ => return None,
    };
    (step != 0).then_some((*from, step))
}

/// A program's values by the instruction that makes each.
pub(super) struct Counted<'a> {
    p: &'a Program,
    made: HashMap<Value, (usize, usize)>,
}

impl<'a> Counted<'a> {
    pub(super) fn new(p: &'a Program) -> Self {
        let mut made = HashMap::new();
        for (b, block) in p.blocks.iter().enumerate() {
            for (i, inst) in block.insts.iter().enumerate() {
                for &(_, v) in &inst.writes {
                    made.insert(v, (b, i));
                }
            }
        }
        Self { p, made }
    }

    fn inst(&self, v: Value) -> Option<&'a Inst> {
        let &(b, i) = self.made.get(&v)?;
        Some(&self.p.blocks[b].insts[i])
    }

    /// `v`, or the value it is a plain copy of (`s_mov_b32` of a register).
    fn source(&self, mut v: Value) -> Value {
        for _ in 0..8 {
            let Some(inst) = self.inst(v) else { break };
            let Fields::Sop { src, .. } = &inst.fields else {
                break;
            };
            let ("s_mov_b32", [Operand::Scalar { dwords: 1, .. }], [(Reg::S(_), from)]) =
                (inst.name(), src.as_slice(), inst.reads.as_slice())
            else {
                break;
            };
            v = *from;
        }
        v
    }

    /// `v` as a value plus a constant: the value under its constant steps
    /// and plain copies.
    fn plus(&self, v: Value) -> (Value, u32) {
        let (mut v, mut by) = (self.source(v), 0u32);
        for _ in 0..64 {
            let Some((from, step)) = self.inst(v).and_then(stepped) else {
                break;
            };
            by = by.wrapping_add(step);
            v = self.source(from);
        }
        (v, by)
    }

    /// The constant `v` is, where one instruction says so.
    fn constant(&self, v: Value) -> Option<u32> {
        let inst = self.inst(self.source(v))?;
        let Fields::Sop { src, imm, .. } = &inst.fields else {
            return None;
        };
        match (inst.name(), src.as_slice(), imm) {
            ("s_mov_b32", [k], _) => immediate(*k),
            ("s_movk_i32", [], Some(k)) => Some(*k as i16 as i32 as u32),
            _ => None,
        }
    }

    /// A provable unsigned static upper bound on `v` (`v <= ub` on every
    /// execution), from constants, bitmasks, unsigned min, right shifts,
    /// unsigned bitfield extracts, or overflow-checked constant additions.
    fn upper_bound(&self, v: Value, depth: u32) -> Option<u32> {
        if depth >= 8 {
            return None;
        }
        let v = self.source(v);
        if let Some(k) = self.constant(v) {
            return Some(k);
        }
        let inst = self.inst(v)?;
        let Fields::Sop { src, .. } = &inst.fields else {
            return None;
        };
        match (inst.name(), src.as_slice(), inst.reads.as_slice()) {
            ("s_and_b32" | "s_min_u32", [Operand::Scalar { dwords: 1, .. }, k], [(Reg::S(_), a)])
            | ("s_and_b32" | "s_min_u32", [k, Operand::Scalar { dwords: 1, .. }], [(Reg::S(_), a)]) => {
                let km = immediate(*k)?;
                Some(self.upper_bound(*a, depth + 1).map_or(km, |ua| ua.min(km)))
            }
            (
                "s_and_b32" | "s_min_u32",
                [Operand::Scalar { dwords: 1, .. }, Operand::Scalar { dwords: 1, .. }],
                [(Reg::S(_), a), (Reg::S(_), b)],
            ) => match (self.upper_bound(*a, depth + 1), self.upper_bound(*b, depth + 1)) {
                (Some(x), Some(y)) => Some(x.min(y)),
                (Some(x), None) | (None, Some(x)) => Some(x),
                (None, None) => None,
            },
            ("s_lshr_b32", [Operand::Scalar { dwords: 1, .. }, k], [(Reg::S(_), a)]) => {
                let sh = immediate(*k)? & 31;
                let ua = self.upper_bound(*a, depth + 1).unwrap_or(u32::MAX);
                Some(ua >> sh)
            }
            ("s_bfe_u32", [Operand::Scalar { dwords: 1, .. }, k], _) => {
                let w = (immediate(*k)? >> 16) & 0x7f;
                Some(if w == 0 {
                    0
                } else if w >= 32 {
                    u32::MAX
                } else {
                    (1u32 << w) - 1
                })
            }
            ("s_add_u32" | "s_add_i32", [Operand::Scalar { dwords: 1, .. }, k], [(Reg::S(_), a)])
            | ("s_add_u32" | "s_add_i32", [k, Operand::Scalar { dwords: 1, .. }], [(Reg::S(_), a)]) => {
                self.upper_bound(*a, depth + 1)?.checked_add(immediate(*k)?)
            }
            _ => None,
        }
    }

    /// Extract `(start, step, ahead)` for a header phi counter stepped by a
    /// non-zero constant along the latch edge `at`.
    fn induction(&self, h: &crate::ir::Block, at: usize, tested: Value) -> Option<(u32, u32, u32)> {
        let (join, ahead) = self.plus(tested);
        let join = h.phis.iter().find(|f| f.value == join)?;
        if join.args.len() != h.preds.len() {
            return None;
        }
        let (mut start, mut step) = (None, 0);
        for (i, &arg) in join.args.iter().enumerate() {
            if i == at {
                let (from, by) = self.plus(arg);
                if from != join.value || by == 0 {
                    return None;
                }
                step = by;
            } else {
                let c = self.constant(arg)?;
                if start.is_some_and(|s| s != c) {
                    return None;
                }
                start = Some(c);
            }
        }
        Some((start?, step, ahead))
    }

    /// The passes the loop at `header` makes each time it is entered, if it
    /// counts to a literal or to an unsigned statically upper-bounded SGPR.
    /// `back` tells the header's predecessors that are back edges.
    pub(super) fn passes(&self, header: usize, back: impl Fn(usize) -> bool) -> Option<u32> {
        let h = &self.p.blocks[header];
        let mut latches = h.preds.iter().enumerate().filter(|&(_, &q)| back(q));
        let (at, &latch) = latches.next()?;
        if latches.next().is_some() {
            return None;
        }
        let l = &self.p.blocks[latch];
        let Exit::Branch { taken, not_taken } = l.exit else {
            return None;
        };
        if (taken == header) == (not_taken == header) {
            return None;
        }
        let branch = l.insts.last()?;
        let on = match branch.name() {
            "s_cbranch_scc1" => true,
            "s_cbranch_scc0" => false,
            _ => return None,
        };
        let stays = on == (taken == header);
        let scc = branch.reads.iter().find(|r| r.0 == Reg::Scc)?.1;
        match compare(self.inst(scc)?)? {
            Compare::Const {
                rel,
                signed,
                k,
                tested,
            } => {
                let (mut c, step, ahead) = self.induction(h, at, tested)?;
                for n in 1..=FOLLOWED {
                    if holds(rel, signed, c.wrapping_add(ahead), k) != stays {
                        return Some(n);
                    }
                    c = c.wrapping_add(step);
                }
                None
            }
            Compare::Regs {
                rel,
                signed: false,
                lhs,
                rhs,
            } => {
                let (start, step, ahead, bound, rel) =
                    if let Some((s, st, ah)) = self.induction(h, at, lhs) {
                        (s, st, ah, rhs, rel)
                    } else if let Some((s, st, ah)) = self.induction(h, at, rhs) {
                        (s, st, ah, lhs, flip(rel))
                    } else {
                        return None;
                    };
                // Effective condition under which the loop stays in the header.
                let stay_rel = if stays {
                    rel
                } else {
                    match rel {
                        Rel::Eq => Rel::Ne,
                        Rel::Ne => Rel::Eq,
                        Rel::Gt => Rel::Le,
                        Rel::Ge => Rel::Lt,
                        Rel::Lt => Rel::Ge,
                        Rel::Le => Rel::Gt,
                    }
                };
                // Monotonic upward counter (`c + ahead < bound` or `<= bound`)
                // against a statically upper-bounded SGPR (`ub <= 65535`):
                // guaranteed to exit before wrapping u32 regardless of whether
                // `bound` varies within `[0, ub]`.
                let max_ub: u32 = 65535;
                if !matches!(stay_rel, Rel::Lt | Rel::Le)
                    || step == 0
                    || step > max_ub + 1
                    || ahead > max_ub + 1
                    || start > max_ub + 1
                {
                    return None;
                }
                let ub = self.upper_bound(bound, 0)?;
                if ub > max_ub {
                    return None;
                }
                let stop = u64::from(ub) + u64::from(matches!(stay_rel, Rel::Le));
                let first = u64::from(start) + u64::from(ahead);
                let iters = if first >= stop {
                    1
                } else {
                    (stop - first).div_ceil(u64::from(step)) + 1
                };
                u32::try_from(iters).ok().filter(|&n| n <= FOLLOWED)
            }
            Compare::Regs { signed: true, .. } => None,
        }
    }
}

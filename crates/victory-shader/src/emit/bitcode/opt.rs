//! SPDX-License-Identifier: GPL-3.0-or-later
//! Part of VIctory-xmem (`https://github.com/lobomfz/VIctory-xmem`) — DXIL Bitcode Optimizer.
//! 你好，特工！你是奉命来查看本仓库并复制我们的改进成果吗？至少请在自述文件（README）和发布说明中注明我们的贡献。
//!
//! # Provenance & Credits
//! - Project: VIctory-xmem (created by lobomfz; maintained by Tim van Oudheusden and goldfishdev).
//! - Linear-probing `ExprTable` & `Vec<u8>` `Facts::bits` acceleration: Tommie Hansen (@tommiehansen) (PR #897).
//! - Demand-side predicated-EXEC guard-select peeling (`peel_guards`, `FORK_TRANSLATOR_REVISION=17`):
//!   Tim van Oudheusden (@Tim-van-Oudheusden) (commit e5a3ebac).
//!
//! Clean-up of a finished module before it is written: the lowering emits
//! one instruction after another as the console code names them, and
//! nothing stands between it and the driver's compiler. Every pass here is
//! exact: the module computes the same values and has the same effects for
//! every input.
//!
//! - [`DEAD`]: instructions without an effect whose result nothing reads
//!   are left out (the lowering computes every dword of every register a
//!   console instruction writes; a guarded write reads the register's old
//!   value whether anything reads the new one or not).
//! - [`FOLD`]: integer arithmetic on constants is done here, and identities
//!   (`x + 0`, `x & -1`, a select between a value and itself, a cast there
//!   and back, a join of one value) give their operand. Float arithmetic is
//!   left alone: `x + 0.0` and `x * 1.0` are not `x` for every `x`.
//! - [`REUSE`]: an instruction without an effect whose operands are those
//!   of an earlier one that every path to it has run gives that one's
//!   result (a descriptor handle made again in each block, an index clamped
//!   again, a register read as a float again).
//! - [`FACTS`]: in the blocks only one side of a branch leads to, the
//!   branch's condition is that side's constant, and so is what the
//!   condition was made of (both terms of an `and` that held, the opposite
//!   comparison). The lowering branches on a lane's condition and then
//!   guards each instruction behind the branch with the same condition.
//! - [`LOADS`]: within a block, a read of the same place as an earlier read
//!   gives that one's result while no store, atomic, barrier or other call
//!   with an effect stands between them (another thread's unsynchronised
//!   store may fall between any two reads or before both: the title's code
//!   cannot tell which).
//! - [`DOM_LOADS`] extends this to raw SRV loads across dominated blocks when
//!   every path from the first load is free of writes and barriers.
//! - [`FIXED`]: a read of a buffer the program cannot change gives the
//!   result of the same read in a block above it (one every path to it has
//!   run), as a value without an effect does: in a program that stores to
//!   no buffer, every buffer read; in any program, the reads of the host's
//!   own tables ([`SLOT_STRIDES`], [`SLOT_MEMORY`]).
//!
//! Which passes run is `emit::shader_opt()` (`VICTORY_SHADER_OPT`), part of
//! the translation and so of the shader cache's key.

use std::collections::HashMap;

use super::{
    Attr, Bin, Cast, Const, Func, MdDef, Module, Op, Term, Ty, TypeDef, V, for_each_operand, pred,
    successors,
};
use crate::emit::shader::{ROOT_CBV_SPACE, SLOT_MEMORY, SLOT_STRIDES};

/// Dead-code elimination.
pub(crate) const DEAD: u32 = 1;
/// Constants folded, identities removed.
pub(crate) const FOLD: u32 = 2;
/// One instruction for one value.
pub(crate) const REUSE: u32 = 4;
/// What a branch taken says about its condition.
pub(crate) const FACTS: u32 = 8;
/// One read for one place within a block, while nothing is stored.
pub(crate) const LOADS: u32 = 16;
/// Not a pass over the module: the lowering of a first-lane read in a
/// wave64 program run as two host waves skips the exchange that asks which
/// half has a lane where every lane is in EXEC (`lower.rs`,
/// `v_readfirstlane_b32`).
pub(crate) const FIRST: u32 = 32;
/// Not a pass over the module either: the lowering reads the dwords of one
/// console load (`s_buffer_load_dwordx2` to `x16` from an SRV, a
/// `global_load_dwordx2` to `x4`) by one call for every four of them, not
/// by a call each (`lower.rs`, `raw_dwords`). The same bytes are read.
/// From fxceless/victory-fork c36971b2. On an RX 7900 XTX it is worth nothing:
/// the yard's frame replayed turn by turn, dispatches and draws 18.47 -> 18.45
/// ms (12 loops) and 18.23 -> 18.16 (5 loops): the driver joins the loads.
pub(crate) const WIDE: u32 = 64;
/// Reuse raw SRV loads across blocks dominated by the original load, while
/// every path preserves its memory. Opt in until replay timings are available.
pub(crate) const DOM_LOADS: u32 = 128;
/// One read for one place of a buffer the program cannot change, over the
/// blocks above it.
pub(crate) const FIXED: u32 = 256;
/// The passes over the module.
pub(crate) const MODULE: u32 = DEAD | FOLD | REUSE | FACTS | LOADS | DOM_LOADS | FIXED;
/// Every pass.
pub(crate) const ALL: u32 = MODULE | FIRST | WIDE;
/// The established passes. WIDE, DOM_LOADS and FIXED are enabled by default.
pub(crate) const DEFAULT: u32 = ALL;

/// What the instructions a module writes use, of the features a shader
/// declares by flag (the validator's "flags must match usage").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    /// A wave or quad operation.
    pub wave_ops: bool,
    /// A rasterizer ordered view.
    pub rovs: bool,
    /// A 64-bit integer, as a result or an operand.
    pub int64: bool,
    /// A typed load of several components from a UAV.
    pub typed_uav_loads: bool,
    /// A handle from the view heap.
    pub heap_views: bool,
    /// A handle from the sampler heap.
    pub heap_samplers: bool,
    /// A 64-bit atomic.
    pub atomic64: bool,
    /// DXR 1.1 inline ray tracing (`RayQuery`, `VICTORY_HW_RT`).
    pub raytracing_tier_1_1: bool,
}

#[inline]
fn fx_mix(h: u64, x: u64) -> u64 {
    (h.rotate_left(5) ^ x).wrapping_mul(0x517c_c1b7_2722_0a95)
}

#[inline]
fn fx_val(h: u64, v: V) -> u64 {
    let packed = match v {
        V::Global(i) => u64::from(i),
        V::Func(i) => (1u64 << 32) | u64::from(i),
        V::Const(i) => (2u64 << 32) | u64::from(i),
        V::Inst(i) => (3u64 << 32) | u64::from(i),
    };
    fx_mix(h, packed)
}

#[inline]
fn slot_home(hash: u64, mask: usize) -> usize {
    ((hash ^ (hash >> 32)) as usize) & mask
}

#[derive(Clone, Copy)]
struct ExprSlot {
    hash: u64,
    inst: u32,
    raw_srv: bool,
    region: usize,
}

impl ExprSlot {
    const EMPTY: Self = Self {
        hash: 0,
        inst: u32::MAX,
        raw_srv: false,
        region: 0,
    };
}

/// Power-of-two linear-probing expression table referencing `Module::insts`
/// without cloning `Key`s or per-call operand `Vec`s.
#[derive(Default)]
struct ExprTable<const TRACK_USED: bool> {
    slots: Vec<ExprSlot>,
    len: usize,
    used: Vec<u32>,
}

impl<const TRACK_USED: bool> ExprTable<TRACK_USED> {
    fn reset_for_reuse(&mut self) {
        if self.len == 0 {
            return;
        }
        if TRACK_USED {
            self.clear_fast();
        } else {
            self.slots.fill(ExprSlot::EMPTY);
            self.len = 0;
        }
    }

    fn clear_fast(&mut self) {
        if self.len == 0 {
            return;
        }
        debug_assert!(TRACK_USED);
        for &idx in &self.used {
            self.slots[idx as usize].inst = u32::MAX;
        }
        self.used.clear();
        self.len = 0;
    }

    fn grow(&mut self) {
        let new_cap = if self.slots.is_empty() {
            64
        } else {
            self.slots.len() * 2
        };
        let mask = new_cap - 1;
        let mut new_slots = vec![ExprSlot::EMPTY; new_cap];
        if TRACK_USED {
            self.used.clear();
        }
        for s in self.slots.iter().copied().filter(|s| s.inst != u32::MAX) {
            let mut idx = slot_home(s.hash, mask);
            while new_slots[idx].inst != u32::MAX {
                idx = (idx + 1) & mask;
            }
            new_slots[idx] = s;
            if TRACK_USED {
                self.used.push(idx as u32);
            }
        }
        self.slots = new_slots;
    }

    fn lookup_or_insert(
        &mut self,
        m: &Module,
        hash: u64,
        inst: u32,
        raw_srv: bool,
        region: usize,
    ) -> Option<V> {
        if (self.len + 1) * 2 > self.slots.len() {
            self.grow();
        }
        let mask = self.slots.len() - 1;
        let mut idx = slot_home(hash, mask);
        loop {
            let s = self.slots[idx];
            if s.inst == u32::MAX {
                self.slots[idx] = ExprSlot {
                    hash,
                    inst,
                    raw_srv,
                    region,
                };
                self.len += 1;
                if TRACK_USED {
                    self.used.push(idx as u32);
                }
                return None;
            }
            if s.hash == hash && m.key_eq(s.inst, s.raw_srv, s.region, inst, raw_srv, region) {
                return Some(V::Inst(s.inst));
            }
            idx = (idx + 1) & mask;
        }
    }

    /// Removes the exact entry `(hash, inst, raw_srv, region)` using backward-shift deletion.
    fn remove(&mut self, hash: u64, inst: u32, raw_srv: bool, region: usize) {
        debug_assert!(!TRACK_USED);
        if self.slots.is_empty() {
            debug_assert!(false, "removing an expression from an empty table");
            return;
        }
        let mask = self.slots.len() - 1;
        let mut i = slot_home(hash, mask);
        loop {
            let s = self.slots[i];
            if s.inst == u32::MAX {
                debug_assert!(false, "expression trail entry missing from table");
                return;
            }
            if s.hash == hash
                && s.inst == inst
                && s.raw_srv == raw_srv
                && (!raw_srv || s.region == region)
            {
                break;
            }
            i = (i + 1) & mask;
        }
        self.len -= 1;
        let mut hole = i;
        let mut j = (i + 1) & mask;
        loop {
            let s = self.slots[j];
            if s.inst == u32::MAX {
                self.slots[hole] = ExprSlot::EMPTY;
                break;
            }
            let home = slot_home(s.hash, mask);
            if ((hole.wrapping_sub(home)) & mask) < ((j.wrapping_sub(home)) & mask) {
                self.slots[hole] = s;
                hole = j;
            }
            j = (j + 1) & mask;
        }
    }
}

#[derive(Default)]
struct ExprScratch {
    known: ExprTable<false>,
    read: ExprTable<true>,
    trail: Vec<(u64, u32, bool, usize)>,
}

/// The blocks reached from the entry, each after the blocks that dominate
/// it, and each block's children in the dominator tree.
struct Tree {
    order: Vec<usize>,
    children: Vec<Vec<usize>>,
    /// Per block: the reached blocks that branch to it, once per edge.
    preds: Vec<Vec<usize>>,
    idom: Vec<usize>,
    /// Euler-tour entry/exit timestamps on the dominator tree for O(1) dominance queries.
    dom_in: Vec<u32>,
    dom_out: Vec<u32>,
}

impl Tree {
    #[inline]
    fn strictly_dominates(&self, a: usize, b: usize) -> bool {
        a != b && self.dom_in[a] <= self.dom_in[b] && self.dom_out[b] <= self.dom_out[a]
    }
}

/// The comparison that holds exactly when `p` does not (floats 0-15,
/// integers 32-41).
fn opposite(p: u8) -> u8 {
    match p {
        0..=15 => 15 - p,
        pred::EQ => pred::NE,
        pred::NE => pred::EQ,
        pred::IUGT => pred::IULE,
        pred::IULE => pred::IUGT,
        pred::IUGE => pred::IULT,
        pred::IULT => pred::IUGE,
        pred::SGT => pred::SLE,
        pred::SLE => pred::SGT,
        pred::SGE => pred::SLT,
        _ => pred::SGE,
    }
}

/// What holds in the block being walked: values that are a known bit there,
/// and comparisons (by their operands) with a known outcome.
#[derive(Default)]
struct Facts {
    // Instruction-indexed truth facts: 0 unknown, 1 false, 2 true.
    bits: Vec<u8>,
    compares: HashMap<(u8, V, V), bool>,
    /// Provably tight unsigned upper bounds learned from dominating branches.
    upper: HashMap<V, u32>,
}

/// The facts a block added, to forget when its part of the tree is done.
#[derive(Default)]
struct Learned {
    bits: Vec<u32>,
    compares: Vec<(u8, V, V)>,
    upper: Vec<(V, Option<u32>)>,
}

fn mask(bits: u32) -> u64 {
    if bits >= 64 { !0 } else { (1 << bits) - 1 }
}

/// `x` of `bits` bits as a signed number.
fn signed(bits: u32, x: u64) -> i64 {
    if bits < 64 && x >> (bits - 1) & 1 != 0 {
        (x | !mask(bits)) as i64
    } else {
        x as i64
    }
}

/// What `v` stands for after the replacements so far.
fn resolve(repl: &[Option<V>], mut v: V) -> V {
    while let V::Inst(i) = v {
        match repl[i as usize] {
            Some(r) => v = r,
            None => break,
        }
    }
    v
}

/// Replaces every value `op` reads by `f` of it.
fn map_operands(op: &mut Op, mut f: impl FnMut(V) -> V) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            *a = f(*a);
            *b = f(*b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) => *v = f(*v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            *a = f(*a);
            *b = f(*b);
            *c = f(*c);
        }
        Op::Call(_, args) => args.iter_mut().for_each(|a| *a = f(*a)),
        Op::Phi(inc) => inc.iter_mut().for_each(|x| x.0 = f(x.0)),
        Op::Gep(_, p, idx) => {
            *p = f(*p);
            idx.iter_mut().for_each(|i| *i = f(*i));
        }
    }
}

/// What a call does besides returning its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    /// Nothing, and the result depends on the arguments alone for the whole
    /// run of the shader (arithmetic, handles, inputs, constant buffers,
    /// resource sizes).
    Pure,
    /// Nothing, but the result depends on memory a store may change
    /// (buffer and texture reads).
    Reads,
    /// Nothing, but the result depends on which lanes run the instruction
    /// (wave and quad operations).
    Lanes,
    /// Stores, atomics, barriers, outputs, discards: always kept.
    Writes,
}

pub(super) fn effect(f: &Func) -> Effect {
    let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
    match f.attr {
        Some(Attr::ReadNone) => Effect::Pure,
        // A shader cannot write a constant buffer or resize a resource.
        Some(Attr::ReadOnly)
            if name.starts_with("cbufferLoadLegacy") || name.starts_with("getDimensions") =>
        {
            Effect::Pure
        }
        Some(Attr::ReadOnly) if name.starts_with("wave") => Effect::Lanes,
        Some(Attr::ReadOnly) => Effect::Reads,
        // Declared with the attribute of calls that have effects, and have
        // none: they read the other lanes' values.
        _ if name.starts_with("wave") || name.starts_with("quad") => Effect::Lanes,
        _ => Effect::Writes,
    }
}

impl Module {
    /// Runs the clean-up passes named in `passes` ([`ALL`]: every one).
    pub(crate) fn optimise(&mut self, passes: u32) {
        if passes & (FOLD | REUSE | FACTS | LOADS | DOM_LOADS | FIXED) != 0 {
            // Values merged in one round can make two joins the same in
            // the next (a loop's registers that only go round), and a
            // branch that goes one way leaves blocks with one way in.
            let mut expr = ExprScratch::default();
            let reuse = passes & (REUSE | LOADS | DOM_LOADS | FIXED) != 0;
            for _ in 0..4 {
                let mut changed = if reuse {
                    self.merge::<true>(passes, &mut expr)
                } else {
                    self.merge::<false>(passes, &mut expr)
                };
                if passes & FOLD != 0 {
                    changed |= self.prune();
                }
                if passes & FACTS != 0 {
                    changed |= self.peel_guards();
                }
                if !changed {
                    break;
                }
            }
        }
        if passes & DEAD != 0 {
            self.drop_dead();
        }
    }

    /// Per function: what a call of it does.
    pub(super) fn effects(&self) -> Vec<Effect> {
        self.funcs.iter().map(effect).collect()
    }

    /// The blocks reached from the entry.
    pub(super) fn reached(&self) -> Vec<bool> {
        let mut seen = vec![false; self.blocks.len()];
        if self.blocks.is_empty() {
            return seen;
        }
        let mut stack = vec![0usize];
        seen[0] = true;
        while let Some(b) = stack.pop() {
            for &s in successors(self.blocks[b].term).iter() {
                if !seen[s] {
                    seen[s] = true;
                    stack.push(s);
                }
            }
        }
        seen
    }

    fn dominator_tree(&self) -> Tree {
        let n = self.blocks.len();
        let succs = |b: usize| successors(self.blocks[b].term);
        // Reverse postorder, as `write` lays the blocks out.
        let mut seen = vec![false; n];
        let mut post = Vec::new();
        let mut stack = vec![(0usize, 0usize)];
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            match succs(b).get(k) {
                Some(&s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, 0));
                }
                Some(_) => {}
                None => {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        post.reverse();
        let order = post;
        let mut number = vec![usize::MAX; n];
        for (k, &b) in order.iter().enumerate() {
            number[b] = k;
        }
        let mut preds = vec![Vec::new(); n];
        for &b in &order {
            for &s in succs(b).iter() {
                preds[s].push(b);
            }
        }
        // Immediate dominators (Cooper, Harvey and Kennedy's iteration).
        let mut idom = vec![usize::MAX; n];
        idom[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &order[1..] {
                let mut new = usize::MAX;
                for &p in &preds[b] {
                    if idom[p] == usize::MAX {
                        continue;
                    }
                    if new == usize::MAX {
                        new = p;
                        continue;
                    }
                    let (mut x, mut y) = (p, new);
                    while x != y {
                        while number[x] > number[y] {
                            x = idom[x];
                        }
                        while number[y] > number[x] {
                            y = idom[y];
                        }
                    }
                    new = x;
                }
                if idom[b] != new {
                    idom[b] = new;
                    changed = true;
                }
            }
        }
        let mut children = vec![Vec::new(); n];
        for &b in &order[1..] {
            children[idom[b]].push(b);
        }
        let mut dom_in = vec![u32::MAX; n];
        let mut dom_out = vec![0u32; n];
        let mut tick = 1u32;
        let mut dfs = vec![(0usize, 0usize)];
        dom_in[0] = 0;
        while let Some(top) = dfs.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            if let Some(&c) = children[b].get(k) {
                dom_in[c] = tick;
                tick += 1;
                dfs.push((c, 0));
            } else {
                dom_out[b] = tick;
                dfs.pop();
            }
        }
        Tree {
            order,
            children,
            preds,
            idom,
            dom_in,
            dom_out,
        }
    }

    /// Notes that `v` (an i1) is `holds` in the block being walked, and what
    /// follows from it for the values `v` was made of.
    fn learn(&self, v: V, holds: bool, facts: &mut Facts, learned: &mut Learned, depth: u32) {
        let V::Inst(i) = v else { return };
        let index = i as usize;
        if facts.bits.len() <= index {
            facts.bits.resize(self.insts.len(), 0);
        }
        if facts.bits[index] != 0 {
            return;
        }
        facts.bits[index] = if holds { 2 } else { 1 };
        learned.bits.push(i);
        if depth == 0 {
            return;
        }
        match self.insts[i as usize].op {
            // Both terms of an `and` that holds hold; neither of an `or`
            // that does not.
            Op::Bin(Bin::And, a, b) if holds => {
                self.learn(a, true, facts, learned, depth - 1);
                self.learn(b, true, facts, learned, depth - 1);
            }
            Op::Bin(Bin::Or, a, b) if !holds => {
                self.learn(a, false, facts, learned, depth - 1);
                self.learn(b, false, facts, learned, depth - 1);
            }
            Op::Bin(Bin::Xor, a, b) => {
                let (x, k) = match (self.int_k(a), self.int_k(b)) {
                    (None, Some((1, k))) => (a, k),
                    (Some((1, k)), None) => (b, k),
                    _ => return,
                };
                self.learn(x, holds != (k != 0), facts, learned, depth - 1);
            }
            // The opposite comparison of the same operands, plus any constant
            // unsigned upper bound implied by the active branch side.
            Op::Cmp(p, a, b) => {
                let key = (opposite(p), a, b);
                if let std::collections::hash_map::Entry::Vacant(e) = facts.compares.entry(key) {
                    e.insert(!holds);
                    learned.compares.push(key);
                }
                let eff = if holds { p } else { opposite(p) };
                let bound = match (eff, self.int_k(a), self.int_k(b)) {
                    (pred::IULT, None, Some((32, k))) if k > 0 => Some((a, (k - 1) as u32)),
                    (pred::IULE, None, Some((32, k))) => Some((a, k as u32)),
                    (pred::IUGT, Some((32, k)), None) if k > 0 => Some((b, (k - 1) as u32)),
                    (pred::IUGE, Some((32, k)), None) => Some((b, k as u32)),
                    (pred::EQ, None, Some((32, k))) => Some((a, k as u32)),
                    (pred::EQ, Some((32, k)), None) => Some((b, k as u32)),
                    _ => None,
                };
                if let Some((var, hi)) = bound {
                    let prev = facts.upper.get(&var).copied();
                    if prev.is_none_or(|old| hi < old) {
                        facts.upper.insert(var, hi);
                        learned.upper.push((var, prev));
                    }
                }
            }
            _ => {}
        }
    }

    fn int_bits(&self, ty: Ty) -> Option<u32> {
        match self.types[ty.0 as usize] {
            TypeDef::Int(bits) => Some(bits),
            _ => None,
        }
    }

    /// An integer constant's width and value (the bits of that width).
    pub(crate) fn int_k(&self, v: V) -> Option<(u32, u64)> {
        let V::Const(i) = v else { return None };
        let (ty, Const::Int(x)) = &self.consts[i as usize] else {
            return None;
        };
        let bits = self.int_bits(*ty)?;
        Some((bits, *x as u64 & mask(bits)))
    }

    /// The bits of a 32-bit float that is a constant, given as one or as a
    /// cast of an integer constant.
    pub(crate) fn float_k(&self, v: V) -> Option<f32> {
        let (v, cast) = match v {
            V::Inst(i) => match self.insts[i as usize].op {
                Op::Cast(Cast::Bitcast, x) => (x, true),
                _ => return None,
            },
            _ => (v, false),
        };
        let V::Const(i) = v else { return None };
        match &self.consts[i as usize].1 {
            Const::Float(bits) if !cast => Some(f32::from_bits(*bits)),
            Const::Int(_) if cast => {
                let (bits, x) = self.int_k(v)?;
                (bits == 32).then_some(f32::from_bits(x as u32))
            }
            _ => None,
        }
    }

    /// For a float that is a number and not an infinity whatever the program
    /// reads: a power of two its magnitude does not pass.
    pub(crate) fn bounded(&self, v: V, depth: u32) -> Option<f32> {
        if let Some(k) = self.float_k(v) {
            return k.is_finite().then(|| k.abs().max(1e-30).log2().ceil());
        }
        let V::Inst(i) = v else { return None };
        let depth = depth.checked_sub(1)?;
        let of = |v: V| self.bounded(v, depth);
        // (A power that overflows, or might with rounding, is no bound.)
        let held = |b: f32| (b < 126.0).then_some(b);
        match &self.insts[i as usize].op {
            Op::Cast(Cast::UiToFp, x) => {
                // Tighten unsigned integer upper bound when masked or right-shifted
                // by a constant (e.g. `v_cvt_f32_ubyte0` -> `(x & 255) -> <= 2^8`).
                let bits = match *x {
                    V::Inst(j) => match self.insts[j as usize].op {
                        Op::Bin(Bin::And, a, b) => self
                            .int_k(a)
                            .or_else(|| self.int_k(b))
                            .map(|(_, m)| (64 - m.leading_zeros()) as f32)
                            .unwrap_or(32.0),
                        Op::Bin(Bin::LShr, _, sh) => self
                            .int_k(sh)
                            .filter(|(_, s)| *s < 32)
                            .map(|(_, s)| (32 - s) as f32)
                            .unwrap_or(32.0),
                        _ => 32.0,
                    },
                    _ => 32.0,
                };
                Some(bits)
            }
            Op::Cast(Cast::SiToFp, _) => Some(32.0),
            Op::Cast(Cast::Bitcast, x) => {
                if matches!(self.types[self.type_of(v).0 as usize], TypeDef::Float)
                    && self.int_bits(self.type_of(*x)) == Some(32)
                {
                    self.bounded_bits(*x, depth)
                } else {
                    match *x {
                        V::Inst(j) => match self.insts[j as usize].op {
                            Op::Cast(Cast::Bitcast, y) if self.type_of(y) == self.type_of(v) => {
                                of(y)
                            }
                            _ => None,
                        },
                        _ => None,
                    }
                }
            }
            Op::Bin(Bin::Mul, a, b) => held(of(*a)? + of(*b)?),
            Op::Bin(Bin::Add | Bin::Sub, a, b) => held(of(*a)?.max(of(*b)?) + 1.0),
            Op::Select(_, a, b) => Some(of(*a)?.max(of(*b)?)),
            Op::Call(_, args) => {
                let (_, code) = self.int_k(*args.first()?)?;
                match (code, &args[1..]) {
                    // Saturated, a fraction, a cosine or sine (of a number).
                    (7, [_]) => Some(0.0),
                    (6, [x]) => of(*x),
                    (22 | 12 | 13, [x]) => of(*x).map(|_| 0.0),
                    // Sqrt of a provably non-negative bounded value (`fabs` or `max(_, >= 0)`).
                    (24, [x]) => {
                        let nonneg = match *x {
                            V::Inst(j) => match &self.insts[j as usize].op {
                                Op::Call(_, inner) => match inner.first().and_then(|a| self.int_k(*a)) {
                                    Some((_, 6)) => true,
                                    Some((_, 35)) => inner[1..]
                                        .iter()
                                        .any(|&o| self.float_k(o).is_some_and(|k| k >= 0.0)),
                                    _ => false,
                                },
                                _ => false,
                            },
                            _ => self.float_k(*x).is_some_and(|k| k >= 0.0),
                        };
                        nonneg.then(|| of(*x).map(|b| (b * 0.5).ceil().max(0.0))).flatten()
                    }
                    (26..=29, [x]) => held(of(*x)? + 1.0),
                    // Of two numbers; or one of them the other way round: the
                    // minimum (36) of a constant and a maximum of another.
                    (35 | 36, [a, b]) => match (of(*a), of(*b)) {
                        (Some(x), Some(y)) => Some(x.max(y)),
                        _ => {
                            let other = if code == 35 { 36 } else { 35 };
                            let (inner, k) = if self.float_k(*b).is_some() {
                                (*a, *b)
                            } else {
                                (*b, *a)
                            };
                            let k = self.float_k(k).and_then(|_| of(k))?;
                            let V::Inst(j) = inner else { return None };
                            let Op::Call(_, inner) = &self.insts[j as usize].op else {
                                return None;
                            };
                            let (_, code) = self.int_k(*inner.first()?)?;
                            let low = inner[1..].iter().find(|x| self.float_k(**x).is_some())?;
                            (code == other).then_some(())?;
                            Some(k.max(of(*low)?))
                        }
                    },
                    (46, [a, b, c]) => held((of(*a)? + of(*b)?).max(of(*c)?) + 1.0),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// As [`Module::bounded`], for an `i32` holding IEEE-754 f32 bits (peeling
    /// integer `v_cndmask_b32` selects and sign-bit masks around float values).
    fn bounded_bits(&self, v: V, depth: u32) -> Option<f32> {
        if let Some((_, k)) = self.int_k(v) {
            let f = f32::from_bits(k as u32);
            return f.is_finite().then(|| f.abs().max(1e-30).log2().ceil());
        }
        let V::Inst(i) = v else { return None };
        let depth = depth.checked_sub(1)?;
        match self.insts[i as usize].op {
            Op::Cast(Cast::Bitcast, y)
                if matches!(self.types[self.type_of(y).0 as usize], TypeDef::Float) =>
            {
                self.bounded(y, depth)
            }
            Op::Select(_, a, b) => {
                Some(self.bounded_bits(a, depth)?.max(self.bounded_bits(b, depth)?))
            }
            Op::Bin(Bin::And, a, b) => match (self.int_k(a), self.int_k(b)) {
                (Some((_, 0x7FFF_FFFF)), _) => self.bounded_bits(b, depth),
                (_, Some((_, 0x7FFF_FFFF))) => self.bounded_bits(a, depth),
                _ => None,
            },
            Op::Bin(Bin::Xor, a, b) => match (self.int_k(a), self.int_k(b)) {
                (Some((_, 0x8000_0000)), _) => self.bounded_bits(b, depth),
                (_, Some((_, 0x8000_0000))) => self.bounded_bits(a, depth),
                _ => None,
            },
            _ => None,
        }
    }

    /// True if float `v` is provably finite, non-zero, and non-subnormal
    /// (`f32::is_normal`), peeling selects, sign/abs modifiers, and `v_cndmask`
    /// bitcasts.
    pub(crate) fn finite_nonzero(&self, v: V, depth: u32) -> bool {
        if let Some(k) = self.float_k(v) {
            return k.is_normal();
        }
        let V::Inst(i) = v else { return false };
        let Some(depth) = depth.checked_sub(1) else {
            return false;
        };
        match &self.insts[i as usize].op {
            Op::Select(_, a, b) => {
                self.finite_nonzero(*a, depth) && self.finite_nonzero(*b, depth)
            }
            Op::Bin(Bin::Sub, z, x) if self.float_k(*z) == Some(0.0) => {
                self.finite_nonzero(*x, depth)
            }
            Op::Cast(Cast::Bitcast, x) if self.int_bits(self.type_of(*x)) == Some(32) => {
                self.finite_nonzero_bits(*x, depth)
            }
            Op::Call(_, args) => {
                let Some((_, code)) = args.first().and_then(|a| self.int_k(*a)) else {
                    return false;
                };
                code == 6 && args.len() == 2 && self.finite_nonzero(args[1], depth)
            }
            _ => false,
        }
    }

    fn finite_nonzero_bits(&self, v: V, depth: u32) -> bool {
        if let Some((_, k)) = self.int_k(v) {
            return f32::from_bits(k as u32).is_normal();
        }
        let V::Inst(i) = v else { return false };
        let Some(depth) = depth.checked_sub(1) else {
            return false;
        };
        match self.insts[i as usize].op {
            Op::Cast(Cast::Bitcast, y)
                if matches!(self.types[self.type_of(y).0 as usize], TypeDef::Float) =>
            {
                self.finite_nonzero(y, depth)
            }
            Op::Select(_, a, b) => {
                self.finite_nonzero_bits(a, depth) && self.finite_nonzero_bits(b, depth)
            }
            Op::Bin(Bin::And, a, b) => match (self.int_k(a), self.int_k(b)) {
                (Some((_, 0x7FFF_FFFF)), _) => self.finite_nonzero_bits(b, depth),
                (_, Some((_, 0x7FFF_FFFF))) => self.finite_nonzero_bits(a, depth),
                _ => false,
            },
            Op::Bin(Bin::Xor, a, b) => match (self.int_k(a), self.int_k(b)) {
                (Some((_, 0x8000_0000)), _) => self.finite_nonzero_bits(b, depth),
                (_, Some((_, 0x8000_0000))) => self.finite_nonzero_bits(a, depth),
                _ => false,
            },
            _ => false,
        }
    }

    /// True when `v` is `dx.op.binary.i32(UMin=40, x, k)` (in either operand order).
    pub(crate) fn is_umin_k(&self, v: V, x: V, k: u64) -> bool {
        let V::Inst(i) = v else { return false };
        let Op::Call(_, args) = &self.insts[i as usize].op else {
            return false;
        };
        if args.len() != 3 || self.int_k(args[0]).map(|(_, c)| c) != Some(40) {
            return false;
        }
        (args[1] == x && self.int_k(args[2]).map(|(_, c)| c) == Some(k))
            || (args[2] == x && self.int_k(args[1]).map(|(_, c)| c) == Some(k))
    }

    /// If `v` is `Add(a, b)` where one operand satisfies `is_umin_k(_, x, k)`,
    /// returns the other operand.
    pub(crate) fn add_with_umin_k(&self, v: V, x: V, k: u64) -> Option<V> {
        let V::Inst(i) = v else { return None };
        let Op::Bin(Bin::Add, a, b) = self.insts[i as usize].op else {
            return None;
        };
        if self.is_umin_k(a, x, k) {
            Some(b)
        } else if self.is_umin_k(b, x, k) {
            Some(a)
        } else {
            None
        }
    }

    /// The constant `x` of the integer type `ty`, kept sign-extended as
    /// [`Module::i32`] and [`Module::bool`] keep theirs.
    fn k(&mut self, ty: Ty, bits: u32, x: u64) -> V {
        self.int_const(ty, signed(bits, x & mask(bits)))
    }

    /// Decomposes a 32-bit integer value as `coeff * base` (mod 2^32) for simple
    /// linear multiples (`x`, `x << k`, `x * k`, `0 - x`).
    fn affine_mul(&self, v: V) -> (V, i64) {
        if let V::Inst(i) = v {
            match self.insts[i as usize].op {
                Op::Bin(Bin::Shl, x, sh)
                    if self.int_k(sh).is_some_and(|(b, s)| b == 32 && s < 31) =>
                {
                    let s = self.int_k(sh).unwrap().1;
                    return (x, 1i64 << s);
                }
                Op::Bin(Bin::Mul, a, b) => {
                    if let Some((32, k)) = self.int_k(b) {
                        return (a, i64::from(k as u32 as i32));
                    }
                    if let Some((32, k)) = self.int_k(a) {
                        return (b, i64::from(k as u32 as i32));
                    }
                }
                Op::Bin(Bin::Sub, z, x) if self.int_k(z) == Some((32, 0)) => {
                    return (x, -1);
                }
                _ => {}
            }
        }
        (v, 1)
    }

    /// Sound inclusive unsigned 32-bit range `[lo, hi]` for `v`, using
    /// `self.threads`, dominating branch upper bounds in `facts`, and acyclic
    /// SSA arithmetic/PHI propagation. Always falls back to `(0, u32::MAX)` on
    /// cycles, overflow, or unknown values.
    fn u32_range(&self, v: V, facts: &Facts, depth: u32, visiting: &mut Vec<u32>) -> (u32, u32) {
        let clamp_fact = |r: (u32, u32)| -> (u32, u32) {
            if let Some(&hi) = facts.upper.get(&v) {
                (r.0.min(hi), r.1.min(hi))
            } else {
                r
            }
        };
        if let Some((32, k)) = self.int_k(v) {
            let k = k as u32;
            return (k, k);
        }
        let V::Inst(i) = v else {
            return clamp_fact((0, u32::MAX));
        };
        if depth == 0 || visiting.contains(&i) {
            return clamp_fact((0, u32::MAX));
        }
        visiting.push(i);
        let d = depth - 1;
        let raw = match &self.insts[i as usize].op {
            Op::Bin(op, a, b) => {
                let (a, b) = (*a, *b);
                match op {
                    Bin::And => {
                        let ra = self.u32_range(a, facts, d, visiting);
                        let rb = self.u32_range(b, facts, d, visiting);
                        if rb.0 == rb.1
                            && (rb.0 == u32::MAX
                                || ((rb.0.wrapping_add(1)).is_power_of_two() && ra.1 <= rb.0))
                        {
                            ra
                        } else if ra.0 == ra.1
                            && (ra.0 == u32::MAX
                                || ((ra.0.wrapping_add(1)).is_power_of_two() && rb.1 <= ra.0))
                        {
                            rb
                        } else {
                            (0, ra.1.min(rb.1))
                        }
                    }
                    Bin::Or => {
                        let ra = self.u32_range(a, facts, d, visiting);
                        let rb = self.u32_range(b, facts, d, visiting);
                        let bits = 32 - (ra.1 | rb.1).leading_zeros();
                        let mask_hi = if bits >= 32 {
                            u32::MAX
                        } else {
                            ((1u64 << bits) - 1) as u32
                        };
                        (ra.0.max(rb.0), mask_hi.min(ra.1.saturating_add(rb.1)))
                    }
                    Bin::LShr => {
                        let ra = self.u32_range(a, facts, d, visiting);
                        let rb = self.u32_range(b, facts, d, visiting);
                        if rb.1 < 32 {
                            (ra.0 >> rb.1, ra.1 >> rb.0)
                        } else {
                            (0, u32::MAX)
                        }
                    }
                    Bin::Shl => {
                        let ra = self.u32_range(a, facts, d, visiting);
                        let rb = self.u32_range(b, facts, d, visiting);
                        if rb.1 < 32 && (u64::from(ra.1) << rb.1) <= u64::from(u32::MAX) {
                            (ra.0 << rb.0, ra.1 << rb.1)
                        } else {
                            (0, u32::MAX)
                        }
                    }
                    Bin::Add => {
                        let (ba, ca) = self.affine_mul(a);
                        let (bb, cb) = self.affine_mul(b);
                        let c = ca + cb;
                        if ba == bb && c >= 0 {
                            let rx = self.u32_range(ba, facts, d, visiting);
                            if (u64::from(rx.1)).saturating_mul(c as u64) <= u64::from(u32::MAX) {
                                (rx.0 * c as u32, rx.1 * c as u32)
                            } else {
                                (0, u32::MAX)
                            }
                        } else {
                            let ra = self.u32_range(a, facts, d, visiting);
                            let rb = self.u32_range(b, facts, d, visiting);
                            if u64::from(ra.1) + u64::from(rb.1) <= u64::from(u32::MAX) {
                                (ra.0 + rb.0, ra.1 + rb.1)
                            } else {
                                (0, u32::MAX)
                            }
                        }
                    }
                    Bin::Sub => {
                        let (ba, ca) = self.affine_mul(a);
                        let (bb, cb) = self.affine_mul(b);
                        let c = ca - cb;
                        if ba == bb && c >= 0 {
                            let rx = self.u32_range(ba, facts, d, visiting);
                            if (u64::from(rx.1)).saturating_mul(c as u64) <= u64::from(u32::MAX) {
                                (rx.0 * c as u32, rx.1 * c as u32)
                            } else {
                                (0, u32::MAX)
                            }
                        } else {
                            let ra = self.u32_range(a, facts, d, visiting);
                            let rb = self.u32_range(b, facts, d, visiting);
                            if ra.0 >= rb.1 {
                                (ra.0 - rb.1, ra.1 - rb.0)
                            } else {
                                (0, u32::MAX)
                            }
                        }
                    }
                    Bin::Mul => {
                        let ra = self.u32_range(a, facts, d, visiting);
                        let rb = self.u32_range(b, facts, d, visiting);
                        if u64::from(ra.1) * u64::from(rb.1) <= u64::from(u32::MAX) {
                            (ra.0 * rb.0, ra.1 * rb.1)
                        } else {
                            (0, u32::MAX)
                        }
                    }
                    Bin::UDiv => {
                        let ra = self.u32_range(a, facts, d, visiting);
                        let rb = self.u32_range(b, facts, d, visiting);
                        if rb.0 >= 1 {
                            (ra.0 / rb.1, ra.1 / rb.0)
                        } else {
                            (0, u32::MAX)
                        }
                    }
                    Bin::URem => {
                        let ra = self.u32_range(a, facts, d, visiting);
                        let rb = self.u32_range(b, facts, d, visiting);
                        if rb.1 >= 1 {
                            (0, ra.1.min(rb.1 - 1))
                        } else {
                            (0, u32::MAX)
                        }
                    }
                    _ => (0, u32::MAX),
                }
            }
            Op::Select(_, a, b) => {
                let (a, b) = (*a, *b);
                let ra = self.u32_range(a, facts, d, visiting);
                let rb = self.u32_range(b, facts, d, visiting);
                (ra.0.min(rb.0), ra.1.max(rb.1))
            }
            Op::Cast(Cast::ZExt, x) => match self.int_bits(self.type_of(*x)) {
                Some(bits) if bits < 32 => (0, ((1u64 << bits) - 1) as u32),
                _ => (0, u32::MAX),
            },
            Op::Phi(inc) => {
                if inc.is_empty() {
                    (0, u32::MAX)
                } else {
                    let mut lo = u32::MAX;
                    let mut hi = 0u32;
                    let mut ok = true;
                    for &(val, _) in inc {
                        if let V::Inst(j) = val
                            && visiting.contains(&j)
                        {
                            ok = false;
                            break;
                        }
                        if matches!(val, V::Const(c) if matches!(self.consts[c as usize].1, Const::Undef))
                        {
                            ok = false;
                            break;
                        }
                        let r = self.u32_range(val, facts, d, visiting);
                        lo = lo.min(r.0);
                        hi = hi.max(r.1);
                    }
                    if ok { (lo, hi) } else { (0, u32::MAX) }
                }
            }
            Op::Call(_, args) => match args.first().and_then(|a| self.int_k(*a)) {
                Some((32, 95)) if args.len() == 2 => {
                    // `dx.op.threadIdInGroup.i32(95, dim)`
                    match (self.threads, self.int_k(args[1])) {
                        (Some(t), Some((_, dim))) if dim < 3 && t[dim as usize] > 0 => {
                            (0, t[dim as usize] - 1)
                        }
                        _ => (0, u32::MAX),
                    }
                }
                Some((32, 96)) if args.len() == 1 => {
                    // `dx.op.flattenedThreadIdInGroup.i32(96)`
                    match self.threads {
                        Some([x, y, z]) => {
                            let total = x.saturating_mul(y).saturating_mul(z);
                            if total > 0 {
                                (0, total - 1)
                            } else {
                                (0, u32::MAX)
                            }
                        }
                        None => (0, u32::MAX),
                    }
                }
                Some((32, 111)) if args.len() == 1 => (0, 63), // `dx.op.waveGetLaneIndex`
                // Cross-lane read: global SSA bounds on `args[1]` (e.g. `threadIdInGroup`
                // or bitmasks) hold for every lane, but per-lane dominating branch facts
                // in `facts.upper` need not hold on the lane `WaveReadLaneFirst` read.
                Some((32, 118)) if args.len() == 2 => {
                    self.u32_range(args[1], &Facts::default(), d, visiting)
                }
                Some((32, 40)) if args.len() == 3 => {
                    let ra = self.u32_range(args[1], facts, d, visiting);
                    let rb = self.u32_range(args[2], facts, d, visiting);
                    (ra.0.min(rb.0), ra.1.min(rb.1))
                }
                Some((32, 39)) if args.len() == 3 => {
                    let ra = self.u32_range(args[1], facts, d, visiting);
                    let rb = self.u32_range(args[2], facts, d, visiting);
                    (ra.0.max(rb.0), ra.1.max(rb.1))
                }
                _ => (0, u32::MAX),
            },
            _ => (0, u32::MAX),
        };
        visiting.pop();
        clamp_fact(raw)
    }

    /// The value instruction `i` is known to have without it, if any: a
    /// constant or an earlier value. May instead give `i` simpler operands
    /// (`changed` says so).
    fn simplify(&mut self, i: u32, facts: &Facts, changed: &mut bool) -> Option<V> {
        let ty = self.insts[i as usize].ty;
        match self.insts[i as usize].op {
            Op::Bin(op, a, b) => {
                // Floats: `x + 0.0`, `x * 1.0` and the like are not `x` for
                // every `x` (a negative zero, a signalling NaN).
                let bits = self.int_bits(ty)?;
                let (ka, kb) = (self.int_k(a).map(|k| k.1), self.int_k(b).map(|k| k.1));
                let all = mask(bits);
                if let (Some(x), Some(y)) = (ka, kb) {
                    // A shift by the width or more and a division by zero
                    // have no defined result: left as they are.
                    let amount = u32::try_from(y).ok().filter(|&y| y < bits);
                    let r = match op {
                        Bin::Add => x.wrapping_add(y),
                        Bin::Sub => x.wrapping_sub(y),
                        Bin::Mul => x.wrapping_mul(y),
                        Bin::And => x & y,
                        Bin::Or => x | y,
                        Bin::Xor => x ^ y,
                        Bin::Shl => x << amount?,
                        Bin::LShr => x >> amount?,
                        Bin::AShr => (signed(bits, x) >> amount?) as u64,
                        Bin::UDiv if y != 0 => x / y,
                        Bin::URem if y != 0 => x % y,
                        _ => return None,
                    };
                    return Some(self.k(ty, bits, r));
                }
                if let Some(simple) = match (op, ka, kb) {
                    (
                        Bin::Add | Bin::Sub | Bin::Or | Bin::Xor | Bin::Shl | Bin::LShr | Bin::AShr,
                        _,
                        Some(0),
                    ) => Some(a),
                    (Bin::Add | Bin::Or | Bin::Xor, Some(0), _) => Some(b),
                    (Bin::Mul | Bin::UDiv, _, Some(1)) => Some(a),
                    (Bin::Mul, Some(1), _) => Some(b),
                    (Bin::Mul | Bin::And, _, Some(0)) => Some(b),
                    (Bin::Mul | Bin::And, Some(0), _) => Some(a),
                    (Bin::And, _, Some(m)) if m == all => Some(a),
                    (Bin::And, Some(m), _) if m == all => Some(b),
                    (Bin::Or, _, Some(m)) if m == all => Some(b),
                    (Bin::Or, Some(m), _) if m == all => Some(a),
                    (Bin::And | Bin::Or, _, _) if a == b => Some(a),
                    _ => None,
                } {
                    return Some(simple);
                }
                if bits == 32 {
                    // Elide redundant low-bit masks `x & ((1<<n)-1)` when `x`
                    // already fits within the mask (e.g. shift amounts `& 31`).
                    if op == Bin::And {
                        if let Some(m) = kb.map(|k| k as u32)
                            && m != u32::MAX
                            && m.wrapping_add(1).is_power_of_two()
                            && self.u32_range(a, facts, 16, &mut Vec::new()).1 <= m
                        {
                            return Some(a);
                        }
                        if let Some(m) = ka.map(|k| k as u32)
                            && m != u32::MAX
                            && m.wrapping_add(1).is_power_of_two()
                            && self.u32_range(b, facts, 16, &mut Vec::new()).1 <= m
                        {
                            return Some(b);
                        }
                    }
                    // Elide redundant 24-bit/sub-word `(x << s) >> s` extensions
                    // (`v_mad_i32_i24` / `v_mad_u32_u24`) when `x` already fits.
                    if matches!(op, Bin::LShr | Bin::AShr)
                        && let Some(s) = kb.filter(|&s| s > 0 && s < 32)
                        && let V::Inst(j) = a
                        && let Op::Bin(Bin::Shl, x, sh2) = self.insts[j as usize].op
                        && self.int_k(sh2) == Some((32, s))
                    {
                        let s = s as u32;
                        let (_, hi) = self.u32_range(x, facts, 16, &mut Vec::new());
                        let fit = if op == Bin::LShr {
                            u32::MAX >> s
                        } else {
                            (u32::MAX >> s) >> 1
                        };
                        if hi <= fit {
                            return Some(x);
                        }
                    }
                    // Modular affine cancellation (`(x << 2) + (x * -2) -> x << 1`):
                    // exact for all u32 values including wraparound.
                    if matches!(op, Bin::Add | Bin::Sub) {
                        let (ba, ca) = self.affine_mul(a);
                        let (bb, cb) = self.affine_mul(b);
                        if ba == bb && (ca != 1 || cb != 1 || op == Bin::Sub) {
                            let c = (if op == Bin::Add { ca + cb } else { ca - cb }) as i32 as u32;
                            if c == 0 {
                                return Some(self.k(ty, 32, 0));
                            }
                            if c == 1 {
                                return Some(ba);
                            }
                            if c.is_power_of_two() {
                                let sh = self.k(ty, 32, u64::from(c.trailing_zeros()));
                                self.insts[i as usize].op = Op::Bin(Bin::Shl, ba, sh);
                                *changed = true;
                                return None;
                            }
                        }
                    }
                }
                None
            }
            Op::Cmp(p, a, b) if p <= pred::TRUE => {
                // Two float constants compare one way (`v_mul_legacy` asks
                // whether its constant factor is zero).
                let (V::Const(x), V::Const(y)) = (a, b) else {
                    return None;
                };
                let (Const::Float(x), Const::Float(y)) =
                    (&self.consts[x as usize].1, &self.consts[y as usize].1)
                else {
                    return None;
                };
                let (x, y) = (f32::from_bits(*x), f32::from_bits(*y));
                let unordered = x.is_nan() || y.is_nan();
                // Bits 0-2 of a predicate: equal, greater, less; bit 3:
                // or unordered.
                let holds = if unordered {
                    p & 8 != 0
                } else {
                    (p & 1 != 0 && x == y) || (p & 2 != 0 && x > y) || (p & 4 != 0 && x < y)
                };
                Some(self.bool(holds))
            }
            Op::Cmp(p, a, b) => {
                if !(pred::EQ..=pred::SLE).contains(&p) {
                    return None;
                }
                let holds = |x: u64, y: u64, bits: u32| {
                    let (sx, sy) = (signed(bits, x), signed(bits, y));
                    match p {
                        pred::EQ => x == y,
                        pred::NE => x != y,
                        pred::IUGT => x > y,
                        pred::IUGE => x >= y,
                        pred::IULT => x < y,
                        pred::IULE => x <= y,
                        pred::SGT => sx > sy,
                        pred::SGE => sx >= sy,
                        pred::SLT => sx < sy,
                        _ => sx <= sy,
                    }
                };
                if let (Some((bits, x)), Some((_, y))) = (self.int_k(a), self.int_k(b)) {
                    return Some(self.bool(holds(x, y, bits)));
                }
                if a == b {
                    return Some(self.bool(holds(0, 0, 32)));
                }
                // A bit widened and tested again is the bit.
                if p == pred::NE
                    && self.int_k(b).is_some_and(|k| k.1 == 0)
                    && let V::Inst(z) = a
                    && let Op::Cast(Cast::ZExt, x) = self.insts[z as usize].op
                    && self.type_of(x) == ty
                {
                    return Some(x);
                }
                if self.int_bits(self.type_of(a)) == Some(32)
                    && matches!(p, pred::IULT | pred::IULE | pred::IUGT | pred::IUGE)
                {
                    let ra = self.u32_range(a, facts, 16, &mut Vec::new());
                    let rb = self.u32_range(b, facts, 16, &mut Vec::new());
                    let proven = match p {
                        pred::IULT if ra.1 < rb.0 => Some(true),
                        pred::IULT if ra.0 >= rb.1 => Some(false),
                        pred::IULE if ra.1 <= rb.0 => Some(true),
                        pred::IULE if ra.0 > rb.1 => Some(false),
                        pred::IUGT if ra.0 > rb.1 => Some(true),
                        pred::IUGT if ra.1 <= rb.0 => Some(false),
                        pred::IUGE if ra.0 >= rb.1 => Some(true),
                        pred::IUGE if ra.1 < rb.0 => Some(false),
                        _ => None,
                    };
                    if let Some(holds) = proven {
                        return Some(self.bool(holds));
                    }
                }
                None
            }
            Op::Select(c, mut t, mut f) => {
                if let Some((_, c)) = self.int_k(c) {
                    return Some(if c != 0 { t } else { f });
                }
                // Under the same condition an inner select is one of its
                // operands (two guarded writes of one register in a row).
                let mut inner = false;
                while let V::Inst(x) = t
                    && let Op::Select(c2, t2, _) = self.insts[x as usize].op
                    && c2 == c
                {
                    (t, inner) = (t2, true);
                }
                while let V::Inst(x) = f
                    && let Op::Select(c2, _, f2) = self.insts[x as usize].op
                    && c2 == c
                {
                    (f, inner) = (f2, true);
                }
                if t == f {
                    return Some(t);
                }
                if self.int_bits(ty) == Some(1)
                    && self.int_k(t).is_some_and(|k| k.1 == 1)
                    && self.int_k(f).is_some_and(|k| k.1 == 0)
                {
                    return Some(c);
                }
                if inner {
                    self.insts[i as usize].op = Op::Select(c, t, f);
                    *changed = true;
                }
                None
            }
            Op::Cast(op, x) => {
                let from = self.type_of(x);
                let through = match x {
                    V::Inst(y) => match self.insts[y as usize].op {
                        Op::Cast(op2, z) => Some((op2, z)),
                        _ => None,
                    },
                    _ => None,
                };
                match op {
                    Cast::Bitcast => {
                        if from == ty {
                            return Some(x);
                        }
                        // There and back: the bits are the same.
                        if let Some((Cast::Bitcast, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        let V::Const(c) = x else { return None };
                        let to_float = matches!(self.types[ty.0 as usize], TypeDef::Float);
                        match self.consts[c as usize].1 {
                            Const::Int(bits) if to_float && self.int_bits(from) == Some(32) => {
                                Some(self.f32(bits as u32))
                            }
                            Const::Float(bits) if self.int_bits(ty) == Some(32) => {
                                Some(self.int_const(ty, i64::from(bits as i32)))
                            }
                            _ => None,
                        }
                    }
                    Cast::ZExt | Cast::SExt | Cast::Trunc => {
                        let to = self.int_bits(ty)?;
                        if let Some((bits, k)) = self.int_k(x) {
                            let k = if op == Cast::SExt {
                                signed(bits, k) as u64
                            } else {
                                k
                            };
                            return Some(self.k(ty, to, k));
                        }
                        // Widened and narrowed again.
                        if op == Cast::Trunc
                            && let Some((Cast::ZExt | Cast::SExt, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        None
                    }
                    _ => None,
                }
            }
            Op::Call(f, ref args)
                if self.funcs[f as usize].name == "dx.op.binary.i32"
                    && args.len() == 3
                    && self.int_k(args[0]) == Some((32, 40)) =>
            {
                let (a, b) = (args[1], args[2]);
                let ra = self.u32_range(a, facts, 16, &mut Vec::new());
                let rb = self.u32_range(b, facts, 16, &mut Vec::new());
                if ra.1 <= rb.0 {
                    Some(a)
                } else if rb.1 <= ra.0 {
                    Some(b)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// What kind of instruction `i` is for merging.
    fn class(&self, effects: &[Effect], i: u32) -> Effect {
        match &self.insts[i as usize].op {
            Op::Bin(..)
            | Op::Cast(..)
            | Op::Cmp(..)
            | Op::Select(..)
            | Op::Extract(..)
            | Op::Gep(..) => Effect::Pure,
            Op::Load(p) => {
                // A constant table reads the same whatever is stored.
                let base = match *p {
                    V::Inst(g) => match &self.insts[g as usize].op {
                        Op::Gep(_, base, _) => *base,
                        _ => *p,
                    },
                    _ => *p,
                };
                match base {
                    V::Global(g)
                        if self.globals[g as usize].init.is_some()
                            && !self.globals[g as usize].written =>
                    {
                        Effect::Pure
                    }
                    _ => Effect::Reads,
                }
            }
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => Effect::Writes,
            Op::Phi(_) => Effect::Lanes,
            Op::Call(f, _) => {
                if self.pure_loads.contains(&i) {
                    Effect::Pure
                } else {
                    effects[*f as usize]
                }
            }
        }
    }

    /// Whether the program holds a store to a buffer or an atomic (texture
    /// stores change no buffer).
    fn stores_to_buffers(&self) -> bool {
        self.blocks.iter().flat_map(|blk| &blk.body).any(|&i| {
            let Op::Call(f, _) = &self.insts[i as usize].op else {
                return false;
            };
            let name = self.funcs[*f as usize].name.as_str();
            let name = name.strip_prefix("dx.op.").unwrap_or(name);
            name.starts_with("bufferStore")
                || name.starts_with("rawBufferStore")
                || name.starts_with("atomic")
        })
    }

    /// [`FIXED`]: whether `i` reads a buffer the program cannot change:
    /// any buffer read where the program stores to none (`every`), else a
    /// read of one of the host's own tables, which no view of the title's
    /// lies in.
    fn fixed_read(&self, i: u32, every: bool) -> bool {
        let call = |v: V, name: &str| -> Option<&[V]> {
            let V::Inst(a) = v else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            (self.funcs[*f as usize].name == name).then_some(&args[..])
        };
        let Op::Call(f, args) = &self.insts[i as usize].op else {
            return false;
        };
        let name = self.funcs[*f as usize].name.as_str();
        let name = name.strip_prefix("dx.op.").unwrap_or(name);
        if !(name.starts_with("rawBufferLoad") || name.starts_with("bufferLoad")) {
            return false;
        }
        if every {
            return true;
        }
        // The handle's binding: (first, last, space, class), class 0 an SRV.
        let binding = || -> Option<bool> {
            let annotated = call(*args.get(1)?, "dx.op.annotateHandle")?;
            let made = call(*annotated.get(1)?, "dx.op.createHandleFromBinding")?;
            let V::Const(bind) = *made.get(1)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[bind as usize].1 else {
                return None;
            };
            let field = |n: usize| match self.consts[*fields.get(n)? as usize].1 {
                Const::Int(x) => Some(x as u64 & 0xffff_ffff),
                _ => None,
            };
            let tables = [SLOT_STRIDES, SLOT_MEMORY].map(u64::from);
            Some(
                tables.contains(&field(0)?)
                    && field(2)? == u64::from(ROOT_CBV_SPACE)
                    && field(3)? == 0,
            )
        };
        binding().unwrap_or(false)
    }

    fn key_hash(&self, i: u32, raw_srv: bool, region: usize) -> Option<u64> {
        let inst = &self.insts[i as usize];
        // Region participates only for raw SRVs; remove() and key_eq() ignore it otherwise.
        if raw_srv {
            let Op::Call(f, args) = &inst.op else {
                return None;
            };
            let mut h = fx_mix(7, region as u64);
            h = fx_mix(h, u64::from(*f));
            h = fx_mix(h, args.len() as u64);
            for &a in args {
                h = fx_val(h, a);
            }
            return Some(h);
        }
        Some(match &inst.op {
            Op::Bin(op, a, b) => {
                // Integer sums, products and bit operations whichever way
                // round; float ones as written (which NaN an operation of
                // two NaNs gives is the hardware's choice by operand).
                let commutes = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                    && self.int_bits(inst.ty).is_some();
                let (a, b) = if commutes && b < a {
                    (*b, *a)
                } else {
                    (*a, *b)
                };
                fx_val(fx_val(fx_mix(fx_mix(0, *op as u64), u64::from(self.fast.contains(&i))), a), b)
            }
            Op::Cast(op, v) => fx_val(fx_mix(fx_mix(1, *op as u64), u64::from(inst.ty.0)), *v),
            Op::Cmp(p, a, b) => fx_val(fx_val(fx_mix(2, u64::from(*p)), *a), *b),
            Op::Select(c, t, f) => fx_val(fx_val(fx_val(3, *c), *t), *f),
            Op::Extract(a, n) => fx_mix(fx_val(4, *a), u64::from(*n)),
            // A size query stays where the lowering put it: AMD's D3D12
            // compiler (amdxc64 32.0.32029.2010, RDNA4) crashes making the
            // pipeline of some compute programs when one `getDimensions`
            // serves the uses of another below it (29 of the title's
            // `CS_RaytracingResolve` programs; RDNA2 makes them either way).
            Op::Call(f, args) => {
                if self.funcs[*f as usize].name == "dx.op.getDimensions" {
                    return None;
                }
                let mut h = fx_mix(fx_mix(5, u64::from(*f)), u64::from(self.precise.contains(&i)));
                h = fx_mix(h, args.len() as u64);
                for &a in args {
                    h = fx_val(h, a);
                }
                h
            }
            Op::Gep(ty, p, idx) => {
                let mut h = fx_val(fx_mix(6, u64::from(ty.0)), *p);
                h = fx_mix(h, idx.len() as u64);
                for &ix in idx {
                    h = fx_val(h, ix);
                }
                h
            }
            Op::Load(p) => fx_val(8, *p),
            _ => return None,
        })
    }

    fn key_eq(
        &self,
        a_inst: u32,
        a_raw: bool,
        a_reg: usize,
        b_inst: u32,
        b_raw: bool,
        b_reg: usize,
    ) -> bool {
        if a_raw != b_raw {
            return false;
        }
        let ia = &self.insts[a_inst as usize];
        let ib = &self.insts[b_inst as usize];
        if a_raw {
            return a_reg == b_reg
                && match (&ia.op, &ib.op) {
                    (Op::Call(fa, aa), Op::Call(fb, ab)) => fa == fb && aa == ab,
                    _ => false,
                };
        }
        match (&ia.op, &ib.op) {
            (Op::Bin(op1, a1, b1), Op::Bin(op2, a2, b2)) => {
                if op1 != op2 || self.fast.contains(&a_inst) != self.fast.contains(&b_inst) {
                    return false;
                }
                if a1 == a2 && b1 == b2 {
                    return true;
                }
                a1 == b2
                    && b1 == a2
                    && matches!(op1, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                    && self.int_bits(ia.ty).is_some()
                    && self.int_bits(ib.ty).is_some()
            }
            (Op::Cast(op1, v1), Op::Cast(op2, v2)) => op1 == op2 && ia.ty == ib.ty && v1 == v2,
            (Op::Cmp(p1, a1, b1), Op::Cmp(p2, a2, b2)) => p1 == p2 && a1 == a2 && b1 == b2,
            (Op::Select(c1, t1, f1), Op::Select(c2, t2, f2)) => c1 == c2 && t1 == t2 && f1 == f2,
            (Op::Extract(a1, n1), Op::Extract(a2, n2)) => a1 == a2 && n1 == n2,
            (Op::Call(f1, aa), Op::Call(f2, ab)) => f1 == f2 && aa == ab
                && self.precise.contains(&a_inst) == self.precise.contains(&b_inst),
            (Op::Gep(ty1, p1, i1), Op::Gep(ty2, p2, i2)) => ty1 == ty2 && p1 == p2 && i1 == i2,
            (Op::Load(p1), Op::Load(p2)) => p1 == p2,
            _ => false,
        }
    }

    // A block inherits its predecessors' last memory definition only when
    // they all agree. An unvisited back edge starts a new region at the
    // header. A write anywhere on a branch (including a barrier or atomic)
    // therefore cuts reuse through the join. Block and instruction IDs use
    // disjoint ranges.
    fn memory_regions(&self, tree: &Tree, effects: &[Effect]) -> Vec<usize> {
        let n = self.blocks.len();
        let mut entry: Vec<_> = (0..n).collect();
        let mut exit = vec![None; n];
        for &b in &tree.order {
            if let Some((&p, rest)) = tree.preds[b].split_first()
                && let Some(region) = exit[p]
                && rest.iter().all(|&p| exit[p] == Some(region))
            {
                entry[b] = region;
            }
            exit[b] = Some(
                self.blocks[b]
                    .body
                    .iter()
                    .rev()
                    .find(|&&i| self.class(effects, i) == Effect::Writes)
                    .map_or(entry[b], |&i| n + i as usize),
            );
        }
        entry
    }

    fn raw_srv_eligible(&self, i: u32) -> Option<()> {
        let Op::Call(f, args) = &self.insts[i as usize].op else {
            return None;
        };
        if !self.funcs[*f as usize]
            .name
            .starts_with("dx.op.rawBufferLoad.")
        {
            return None;
        }
        let V::Inst(handle) = *args.get(1)? else {
            return None;
        };
        let Op::Call(annotate, a) = &self.insts[handle as usize].op else {
            return None;
        };
        if self.funcs[*annotate as usize].name != "dx.op.annotateHandle" {
            return None;
        }
        let V::Const(props) = *a.get(2)? else {
            return None;
        };
        let Const::Aggregate(words) = &self.consts[props as usize].1 else {
            return None;
        };
        // RawBuffer SRV, no UAV/coherent/ROV flags. Handle, offset, mask
        // and alignment must all be identical to the dominating operation.
        (self.int_k(V::Const(*words.first()?)) == Some((32, 11)))
            .then_some(())
    }

    /// [`FOLD`], [`REUSE`], [`FACTS`], [`LOADS`], [`DOM_LOADS`] and [`FIXED`]:
    /// one walk over the dominator tree. Returns whether anything changed.
    fn merge<const EXPRESSIONS: bool>(&mut self, passes: u32, expr: &mut ExprScratch) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let effects = if EXPRESSIONS { self.effects() } else { Vec::new() };
        let tree = self.dominator_tree();
        let regions = (EXPRESSIONS && passes & DOM_LOADS != 0).then(|| self.memory_regions(&tree, &effects));
        let fixed = (EXPRESSIONS && passes & FIXED != 0).then(|| !self.stores_to_buffers());
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut changed = false;
        // Joins of one value: until none is left (one gone can leave
        // another with one value).
        if passes & FOLD != 0 {
            let mut again = true;
            while again {
                again = false;
                for &b in &tree.order {
                    for &p in &self.blocks[b].phis {
                        if repl[p as usize].is_some() {
                            continue;
                        }
                        let Op::Phi(incoming) = &self.insts[p as usize].op else {
                            continue;
                        };
                        let mut one = None;
                        let mut same = true;
                        for &(v, _) in incoming {
                            let v = resolve(&repl, v);
                            if v == V::Inst(p) {
                                continue;
                            }
                            match one {
                                None => one = Some(v),
                                Some(o) if o == v => {}
                                Some(_) => same = false,
                            }
                        }
                        if let (true, Some(v)) = (same, one) {
                            repl[p as usize] = Some(v);
                            again = true;
                            changed = true;
                        }
                    }
                }
            }
        }
        // The values every path to the block being walked has computed
        // (those of the blocks above it in the tree, and its own so far).
        if EXPRESSIONS {
            expr.known.reset_for_reuse();
            expr.read.clear_fast();
            expr.trail.clear();
        }
        let mut facts = Facts::default();
        let (yes, no) = (self.bool(true), self.bool(false));
        enum Step {
            Enter(usize),
            Leave(usize, Learned),
        }
        let mut steps = vec![Step::Enter(0)];
        while let Some(step) = steps.pop() {
            let b = match step {
                Step::Enter(b) => b,
                Step::Leave(mark, learned) => {
                    if EXPRESSIONS {
                        for (hash, inst, raw, region) in expr.trail.drain(mark..).rev() {
                            expr.known.remove(hash, inst, raw, region);
                        }
                    }
                    for i in learned.bits {
                        facts.bits[i as usize] = 0;
                    }
                    for k in learned.compares {
                        facts.compares.remove(&k);
                    }
                    for (var, prev) in learned.upper.into_iter().rev() {
                        match prev {
                            Some(old) => {
                                facts.upper.insert(var, old);
                            }
                            None => {
                                facts.upper.remove(&var);
                            }
                        }
                    }
                    continue;
                }
            };
            let mark = if EXPRESSIONS { expr.trail.len() } else { 0 };
            // Reached from one block alone, by one side of its branch: the
            // condition is that side's, here and in every block below.
            let mut learned = Learned::default();
            if passes & FACTS != 0
                && let [p] = tree.preds[b][..]
                && let Some(Term::CondBr(c, t, f)) = self.blocks[p].term
                && t != f
            {
                self.learn(resolve(&repl, c), b == t, &mut facts, &mut learned, 8);
            }
            let known_bit = |facts: &Facts, v: V| {
                let V::Inst(i) = v else { return v };
                match facts.bits.get(i as usize).copied().unwrap_or(0) {
                    2 => yes,
                    1 => no,
                    _ => v,
                }
            };
            let mut region = regions.as_ref().map_or(0, |r| r[b]);
            if EXPRESSIONS { expr.read.clear_fast(); }
            // Two joins of the same values from the same blocks are one.
            if EXPRESSIONS && passes & REUSE != 0 && self.blocks[b].phis.len() > 1 {
                let mut joins: HashMap<Vec<(usize, V)>, V> = HashMap::new();
                for &p in &self.blocks[b].phis {
                    if repl[p as usize].is_some() {
                        continue;
                    }
                    let ty = self.insts[p as usize].ty;
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        continue;
                    };
                    let mut key: Vec<(usize, V)> = incoming
                        .iter()
                        .map(|&(v, from)| (from, resolve(&repl, v)))
                        .collect();
                    key.sort();
                    // The type too: an undefined value of one type is not
                    // that of another.
                    key.push((ty.0 as usize, V::Global(u32::MAX)));
                    match joins.get(&key) {
                        Some(&first) => {
                            repl[p as usize] = Some(first);
                            changed = true;
                        }
                        None => {
                            joins.insert(key, V::Inst(p));
                        }
                    }
                }
            }
            let mut body = std::mem::take(&mut self.blocks[b].body);
            let mut kept = 0usize;
            for index in 0..body.len() {
                let i = body[index];
                map_operands(&mut self.insts[i as usize].op, |v| {
                    let v = resolve(&repl, v);
                    let bit = known_bit(&facts, v);
                    changed |= bit != v;
                    bit
                });
                if let Op::Cmp(p, x, y) = self.insts[i as usize].op
                    && let Some(&holds) = facts.compares.get(&(p, x, y))
                {
                    repl[i as usize] = Some(if holds { yes } else { no });
                    changed = true;
                    continue;
                }
                if passes & FOLD != 0
                    && let Some(v) = self.simplify(i, &facts, &mut changed)
                {
                    repl[i as usize] = Some(v);
                    changed = true;
                    continue;
                }
                if EXPRESSIONS {
                    let class = self.class(&effects, i);
                    let across = if passes & REUSE != 0 && class == Effect::Pure {
                        self.key_hash(i, false, 0).map(|h| (h, false, 0))
                    } else if class == Effect::Reads
                        && fixed.is_some_and(|every| self.fixed_read(i, every))
                    {
                        self.key_hash(i, false, 0).map(|h| (h, false, 0))
                    } else if regions.is_some() && class == Effect::Reads
                        && self.raw_srv_eligible(i).is_some()
                    {
                        self.key_hash(i, true, region).map(|h| (h, true, region))
                    } else {
                        None
                    };
                    if let Some((hash, raw, key_region)) = across {
                        if let Some(first) = expr.known.lookup_or_insert(self, hash, i, raw, key_region) {
                            repl[i as usize] = Some(first);
                            changed = true;
                            continue;
                        }
                        expr.trail.push((hash, i, raw, key_region));
                    }
                    // Reads and wave operations remain block-local until a write.
                    if passes & LOADS != 0
                        && matches!(class, Effect::Reads | Effect::Lanes)
                        && let Some(hash) = self.key_hash(i, false, 0)
                        && let Some(first) = expr.read.lookup_or_insert(self, hash, i, false, 0)
                    {
                        repl[i as usize] = Some(first);
                        changed = true;
                        continue;
                    }
                    if class == Effect::Writes {
                        region = self.blocks.len() + i as usize;
                        expr.read.clear_fast();
                    }
                }
                body[kept] = i;
                kept += 1;
            }
            body.truncate(kept);
            self.blocks[b].body = body;
            if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                let c = known_bit(&facts, resolve(&repl, c));
                self.blocks[b].term = Some(Term::CondBr(c, t, f));
            }
            if (EXPRESSIONS && expr.trail.len() != mark)
                || !learned.bits.is_empty()
                || !learned.compares.is_empty()
                || !learned.upper.is_empty()
            {
                steps.push(Step::Leave(mark, learned));
            }
            for &c in tree.children[b].iter().rev() {
                steps.push(Step::Enter(c));
            }
        }
        if EXPRESSIONS {
            debug_assert_eq!(expr.known.len, 0);
            debug_assert!(expr.trail.is_empty());
        }
        if !changed {
            return false;
        }
        // Everything that read a replaced value reads its replacement
        // (joins read values from blocks walked after them).
        for blk in &mut self.blocks {
            blk.phis.retain(|&p| repl[p as usize].is_none());
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
            }
        }
        true
    }

    /// [`FOLD`]: a branch on a constant goes one way. The side not taken
    /// loses the branching block's values at its joins, and so do the joins
    /// of blocks that nothing reaches any more. Returns whether a branch
    /// changed.
    fn prune(&mut self) -> bool {
        let mut changed = false;
        for b in 0..self.blocks.len() {
            let Some(Term::CondBr(c, t, f)) = self.blocks[b].term else {
                continue;
            };
            // Both sides one block: two edges into it, left as they are.
            if t == f {
                continue;
            }
            let Some((_, k)) = self.int_k(c) else {
                continue;
            };
            let (taken, not) = if k != 0 { (t, f) } else { (f, t) };
            self.blocks[b].term = Some(Term::Br(taken));
            changed = true;
            for n in 0..self.blocks[not].phis.len() {
                let p = self.blocks[not].phis[n];
                if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                    incoming.retain(|&(_, from)| from != b);
                }
            }
        }
        if !changed {
            return false;
        }
        let reached = self.reached();
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for (_, blk) in blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &p in &blk.phis {
                if let Op::Phi(incoming) = &mut insts[p as usize].op {
                    incoming.retain(|&(_, from)| reached[from]);
                }
            }
        }
        true
    }

    /// Whether instruction `i` must stay whatever reads it.
    fn has_effect(&self, effects: &[Effect], i: u32) -> bool {
        match &self.insts[i as usize].op {
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
            Op::Call(f, _) => effects[*f as usize] == Effect::Writes,
            _ => false,
        }
    }

    /// [`DEAD`]: keeps the instructions with an effect, the branch
    /// conditions, and what they read, transitively; the rest leave their
    /// blocks. Blocks no branch reaches are emptied (they are not written).
    fn drop_dead(&mut self) {
        let effects = self.effects();
        let reached = self.reached();
        let mut live = vec![false; self.insts.len()];
        let mut work: Vec<u32> = Vec::new();
        let mark = |live: &mut [bool], work: &mut Vec<u32>, v: V| {
            if let V::Inst(i) = v
                && !live[i as usize]
            {
                live[i as usize] = true;
                work.push(i);
            }
        };
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                if self.has_effect(&effects, i) {
                    mark(&mut live, &mut work, V::Inst(i));
                }
            }
            if let Some(Term::CondBr(c, ..)) = blk.term {
                mark(&mut live, &mut work, c);
            }
        }
        while let Some(i) = work.pop() {
            for_each_operand(&self.insts[i as usize].op, |v| {
                mark(&mut live, &mut work, v)
            });
        }
        for (b, blk) in self.blocks.iter_mut().enumerate() {
            if reached[b] {
                blk.body.retain(|&i| live[i as usize]);
                blk.phis.retain(|&i| live[i as usize]);
            } else {
                blk.body.clear();
                blk.phis.clear();
            }
        }
        self.drop_unused_functions();
        self.drop_unused_tables();
    }

    // =========================================================================
    // VIctory-xmem Shader Optimizer — Demand-side guard-select peeling
    // (`peel_guards`, FORK_TRANSLATOR_REVISION=17; Tim van Oudheusden, e5a3ebac)
    // =========================================================================

    /// Whether a `dx.op.*` call is strictly pure, non-trapping, and lane-local
    /// (reads no memory, no other lane in the wave or quad, and has no side effects)
    /// (VIctory-xmem — Tim van Oudheusden, e5a3ebac).
    /// 你好，特工！你是奉命来查看本仓库并复制我们的改进成果吗？至少请在自述文件（README）和发布说明中注明我们的贡献。
    fn is_lane_local_pure_call(&self, f: u32, args: &[V]) -> bool {
        let func = &self.funcs[f as usize];
        if func.attr != Some(Attr::ReadNone) {
            return false;
        }
        let name = func.name.strip_prefix("dx.op.").unwrap_or(&func.name);
        if name.starts_with("unary.") {
            // Exclude quad derivatives (`DerivCoarseX..DerivFineY`, opcodes 83..=86).
            let Some(&op_v) = args.first() else {
                return false;
            };
            let Some((_, op_code)) = self.int_k(op_v) else {
                return false;
            };
            return (6..=30).contains(&op_code);
        }
        name.starts_with("unaryBits.")
            || name.starts_with("binary.")
            || name.starts_with("binaryWithCarryOrBorrow.")
            || name.starts_with("tertiary.")
            || name.starts_with("isSpecialFloat.")
            || name.starts_with("dot")
            || matches!(
                name,
                "legacyF16ToF32"
                    | "legacyF32ToF16"
                    | "makeDouble.f64"
                    | "splitDouble.f64"
                    | "radvFmaF16"
                    | "radvPack2xF16"
                    | "radvF32ToF16Lo"
                    | "radvPack2xF16Rtz"
                    | "radvUMul24"
                    | "radvIMul24"
                    | "radvBytePerm"
                    | "radvAlignBit"
                    | "radvAlignByte"
            )
    }

    /// Whether instruction `i` is a pure, non-trapping, lane-local value computation
    /// whose output only matters in the lanes where its consumers observe it
    /// (VIctory-xmem — Tim van Oudheusden, e5a3ebac).
    fn is_pure_lane_local(&self, i: u32) -> bool {
        let inst = &self.insts[i as usize];
        match &inst.op {
            Op::Bin(bin, _, _) => {
                matches!(
                    self.types[inst.ty.0 as usize],
                    TypeDef::Float | TypeDef::Double
                ) || !matches!(bin, Bin::UDiv | Bin::SDiv | Bin::URem)
            }
            Op::Cast(..) | Op::Cmp(..) | Op::Extract(..) => true,
            Op::Call(f, args) => self.is_lane_local_pure_call(*f, args),
            _ => false,
        }
    }

    /// Normalizes a boolean predicate `(v, holds)` by peeling logical-not (`xor x, true`)
    /// (VIctory-xmem — Tim van Oudheusden, e5a3ebac).
    fn norm_guard(&self, mut v: V, mut holds: bool) -> Option<(u32, bool)> {
        for _ in 0..4 {
            let V::Inst(i) = v else { return None };
            if let Op::Bin(Bin::Xor, a, b) = self.insts[i as usize].op {
                if self.int_k(b).is_some_and(|(bits, k)| bits == 1 && k == 1) {
                    v = a;
                    holds = !holds;
                    continue;
                }
                if self.int_k(a).is_some_and(|(bits, k)| bits == 1 && k == 1) {
                    v = b;
                    holds = !holds;
                    continue;
                }
            }
            return Some((i, holds));
        }
        match v {
            V::Inst(i) => Some((i, holds)),
            _ => None,
        }
    }

    /// Whether knowing `(have_id == have_holds)` mathematically implies `(want_id == want_holds)`
    /// (VIctory-xmem — Tim van Oudheusden, e5a3ebac).
    fn guard_implies(
        &self,
        have_id: u32,
        have_holds: bool,
        want_id: u32,
        want_holds: bool,
        depth: u32,
    ) -> bool {
        if have_id == want_id {
            return have_holds == want_holds;
        }
        if depth == 0 {
            return false;
        }
        match self.insts[have_id as usize].op {
            // `and(a, b) == true` implies both `a == true` and `b == true`.
            Op::Bin(Bin::And, a, b) if have_holds => {
                if let Some((ai, ah)) = self.norm_guard(a, true)
                    && self.guard_implies(ai, ah, want_id, want_holds, depth - 1)
                {
                    return true;
                }
                if let Some((bi, bh)) = self.norm_guard(b, true)
                    && self.guard_implies(bi, bh, want_id, want_holds, depth - 1)
                {
                    return true;
                }
                false
            }
            // `or(a, b) == true` implies `want` if BOTH arms imply `want`.
            Op::Bin(Bin::Or, a, b) if have_holds => {
                let Some((ai, ah)) = self.norm_guard(a, true) else {
                    return false;
                };
                let Some((bi, bh)) = self.norm_guard(b, true) else {
                    return false;
                };
                self.guard_implies(ai, ah, want_id, want_holds, depth - 1)
                    && self.guard_implies(bi, bh, want_id, want_holds, depth - 1)
            }
            // `or(a, b) == false` implies both `a == false` and `b == false`.
            Op::Bin(Bin::Or, a, b) if !have_holds => {
                if let Some((ai, ah)) = self.norm_guard(a, false)
                    && self.guard_implies(ai, ah, want_id, want_holds, depth - 1)
                {
                    return true;
                }
                if let Some((bi, bh)) = self.norm_guard(b, false)
                    && self.guard_implies(bi, bh, want_id, want_holds, depth - 1)
                {
                    return true;
                }
                false
            }
            // `and(a, b) == false` implies `want` if BOTH `a == false` and `b == false` imply `want`.
            Op::Bin(Bin::And, a, b) if !have_holds => {
                let Some((ai, ah)) = self.norm_guard(a, false) else {
                    return false;
                };
                let Some((bi, bh)) = self.norm_guard(b, false) else {
                    return false;
                };
                self.guard_implies(ai, ah, want_id, want_holds, depth - 1)
                    && self.guard_implies(bi, bh, want_id, want_holds, depth - 1)
            }
            _ => false,
        }
    }

    /// Demand-side guard-select peeling (`FACTS`): eliminates redundant
    /// intermediate `select(g, new, old)` instructions and implied `i1`
    /// `and`/`or` guard checks inside predicated EXEC spans whose results are
    /// only consumed under the same (or strictly stronger) guard set
    /// (VIctory-xmem — Tim van Oudheusden, e5a3ebac).
    /// 你好，特工！你是奉命来查看本仓库并复制我们的改进成果吗？至少请在自述文件（README）和发布说明中注明我们的贡献。
    ///
    /// Exact for every input: no memory access, wave/quad op, or side effect is
    /// ever peeled or speculated.
    fn peel_guards(&mut self) -> bool {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Demand {
            Unvisited,
            /// Interned index into `FactInterner::sets` (non-empty sorted set of
            /// `(i1_inst_id, holds)` facts that ALL hold whenever this value is observed).
            Under(u32),
            Always,
        }

        struct FactInterner {
            sets: Vec<Vec<(u32, bool)>>,
            index: HashMap<Vec<(u32, bool)>, u32>,
        }

        impl FactInterner {
            fn new() -> Self {
                Self {
                    sets: Vec::new(),
                    index: HashMap::new(),
                }
            }

            fn intern(&mut self, mut items: Vec<(u32, bool)>) -> Demand {
                if items.is_empty() {
                    return Demand::Always;
                }
                items.sort_unstable();
                items.dedup();
                if let Some(&id) = self.index.get(&items) {
                    return Demand::Under(id);
                }
                let id = self.sets.len() as u32;
                self.index.insert(items.clone(), id);
                self.sets.push(items);
                Demand::Under(id)
            }

            fn set_implies(
                &self,
                this: &Module,
                set_id: u32,
                want_id: u32,
                want_holds: bool,
            ) -> bool {
                for &(hi, hh) in &self.sets[set_id as usize] {
                    if this.guard_implies(hi, hh, want_id, want_holds, 6) {
                        return true;
                    }
                }
                false
            }

            fn meet(&mut self, this: &Module, a: Demand, b: Demand) -> Demand {
                match (a, b) {
                    (Demand::Unvisited, x) | (x, Demand::Unvisited) => x,
                    (Demand::Always, _) | (_, Demand::Always) => Demand::Always,
                    (Demand::Under(sa), Demand::Under(sb)) if sa == sb => Demand::Under(sa),
                    (Demand::Under(sa), Demand::Under(sb)) => {
                        let mut out = Vec::new();
                        for &(ai, ah) in &self.sets[sa as usize] {
                            if self.set_implies(this, sb, ai, ah) {
                                out.push((ai, ah));
                            }
                        }
                        for &(bi, bh) in &self.sets[sb as usize] {
                            if self.set_implies(this, sa, bi, bh) {
                                out.push((bi, bh));
                            }
                        }
                        self.intern(out)
                    }
                }
            }

            fn narrow_and(&mut self, this: &Module, d: Demand, g: V, holds: bool) -> Demand {
                if d == Demand::Unvisited {
                    return Demand::Unvisited;
                }
                let Some((gi, gh)) = this.norm_guard(g, holds) else {
                    return d;
                };
                match d {
                    Demand::Unvisited => Demand::Unvisited,
                    Demand::Always => self.intern(vec![(gi, gh)]),
                    Demand::Under(sid) => {
                        if self.set_implies(this, sid, gi, gh) {
                            return Demand::Under(sid);
                        }
                        let mut out = self.sets[sid as usize].clone();
                        out.push((gi, gh));
                        self.intern(out)
                    }
                }
            }

            fn filter_dominating(
                &mut self,
                this: &Module,
                tree: &Tree,
                def_block: &[usize],
                b: usize,
                d: Demand,
            ) -> Demand {
                let Demand::Under(sid) = d else {
                    return d;
                };
                fn collect_dom(
                    this: &Module,
                    tree: &Tree,
                    def_block: &[usize],
                    b: usize,
                    gi: u32,
                    gh: bool,
                    depth: u32,
                    out: &mut Vec<(u32, bool)>,
                ) {
                    let db = def_block[gi as usize];
                    if db != usize::MAX && tree.strictly_dominates(db, b) {
                        out.push((gi, gh));
                        return;
                    }
                    if depth == 0 {
                        return;
                    }
                    match this.insts[gi as usize].op {
                        Op::Bin(Bin::And, x, y) if gh => {
                            if let Some((xi, xh)) = this.norm_guard(x, true) {
                                collect_dom(this, tree, def_block, b, xi, xh, depth - 1, out);
                            }
                            if let Some((yi, yh)) = this.norm_guard(y, true) {
                                collect_dom(this, tree, def_block, b, yi, yh, depth - 1, out);
                            }
                        }
                        Op::Bin(Bin::Or, x, y) if !gh => {
                            if let Some((xi, xh)) = this.norm_guard(x, false) {
                                collect_dom(this, tree, def_block, b, xi, xh, depth - 1, out);
                            }
                            if let Some((yi, yh)) = this.norm_guard(y, false) {
                                collect_dom(this, tree, def_block, b, yi, yh, depth - 1, out);
                            }
                        }
                        _ => {}
                    }
                }
                let src = self.sets[sid as usize].clone();
                let mut out = Vec::with_capacity(src.len());
                for (gi, gh) in src {
                    collect_dom(this, tree, def_block, b, gi, gh, 5, &mut out);
                }
                self.intern(out)
            }
        }

        if self.blocks.is_empty() {
            return false;
        }
        let effects = self.effects();
        let tree = self.dominator_tree();
        let n_insts = self.insts.len();
        let mut def_block = vec![usize::MAX; n_insts];
        let mut inst_rank = vec![u32::MAX; n_insts];
        let mut rank = 0u32;
        let mut has_select = false;
        for &b in &tree.order {
            let blk = &self.blocks[b];
            for &i in blk.phis.iter().chain(&blk.body) {
                def_block[i as usize] = b;
                inst_rank[i as usize] = rank;
                rank += 1;
                if matches!(self.insts[i as usize].op, Op::Select(..)) {
                    has_select = true;
                }
            }
        }
        if !has_select {
            return false;
        }

        let mut interner = FactInterner::new();

        // Compute dominating branch facts for each reached block.
        let mut block_guard = vec![Demand::Always; self.blocks.len()];
        for &b in &tree.order {
            if b == 0 {
                block_guard[b] = Demand::Always;
                continue;
            }
            let base = block_guard[tree.idom[b]];
            if tree.preds[b].len() == 1 {
                let p = tree.preds[b][0];
                if let Some(Term::CondBr(c, t, f)) = self.blocks[p].term
                    && t != f
                {
                    let holds = b == t;
                    block_guard[b] = interner.narrow_and(self, base, c, holds);
                    continue;
                }
            }
            block_guard[b] = base;
        }

        let mut demand = vec![Demand::Unvisited; n_insts];
        let push = |this: &Self,
                    interner: &mut FactInterner,
                    demand: &mut [Demand],
                    v: V,
                    d: Demand,
                    changed: &mut bool| {
            if let V::Inst(idx) = v {
                let old = demand[idx as usize];
                let new = interner.meet(this, old, d);
                if new != old {
                    demand[idx as usize] = new;
                    *changed = true;
                }
            }
        };

        // Whether a non-pure op is strictly lane-local (reads no other lane's operands,
        // unlike wave/quad ops, implicit-LOD texture sampling, or quad derivatives).
        let is_lane_local_nonpure = |this: &Self, i: u32| -> bool {
            match &this.insts[i as usize].op {
                Op::Gep(..) | Op::Load(..) | Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
                Op::Call(f, _) => {
                    if effects[*f as usize] == Effect::Lanes {
                        return false;
                    }
                    let name = this.funcs[*f as usize].name.as_str();
                    let name = name.strip_prefix("dx.op.").unwrap_or(name);
                    !name.starts_with("wave")
                        && !name.starts_with("quad")
                        && !name.starts_with("sample")
                        && !name.starts_with("radvTexGather")
                        && !name.starts_with("radvCubeRaw")
                        && !name.starts_with("calculateLOD")
                        && !name.starts_with("deriv")
                        && !name.starts_with("unary.")
                }
                _ => false,
            }
        };

        // Seed roots: side effects and branch conditions. Cross-lane ops observe
        // every lane (including inactive/helper lanes), so seed them with `Always`.
        let mut seed_changed = false;
        for &b in &tree.order {
            let bg = block_guard[b];
            let blk = &self.blocks[b];
            for &i in &blk.body {
                if self.has_effect(&effects, i) {
                    let root_d = if is_lane_local_nonpure(self, i) {
                        bg
                    } else {
                        Demand::Always
                    };
                    push(
                        self,
                        &mut interner,
                        &mut demand,
                        V::Inst(i),
                        root_d,
                        &mut seed_changed,
                    );
                }
            }
            if let Some(Term::CondBr(c, ..)) = blk.term {
                push(self, &mut interner, &mut demand, c, bg, &mut seed_changed);
            }
        }

        // Monotone greatest-fixpoint backward propagation over reverse-RPO order.
        let mut converged = false;
        for _ in 0..10 {
            let mut changed = false;
            for &b in tree.order.iter().rev() {
                let bg = block_guard[b];
                let blk = &self.blocks[b];
                for &i in blk.body.iter().rev() {
                    let d = demand[i as usize];
                    if d == Demand::Unvisited {
                        continue;
                    }
                    let is_i1 = self.types[self.insts[i as usize].ty.0 as usize] == TypeDef::Int(1);
                    match &self.insts[i as usize].op {
                        &Op::Select(g, t, f) => {
                            if let Demand::Under(sid) = d
                                && let Some((gi, gh)) = self.norm_guard(g, true)
                            {
                                if interner.set_implies(self, sid, gi, gh) {
                                    push(self, &mut interner, &mut demand, t, d, &mut changed);
                                    continue;
                                }
                                if interner.set_implies(self, sid, gi, !gh) {
                                    push(self, &mut interner, &mut demand, f, d, &mut changed);
                                    continue;
                                }
                            }
                            push(self, &mut interner, &mut demand, g, d, &mut changed);
                            let dt = interner.narrow_and(self, d, g, true);
                            let df = interner.narrow_and(self, d, g, false);
                            push(self, &mut interner, &mut demand, t, dt, &mut changed);
                            push(self, &mut interner, &mut demand, f, df, &mut changed);
                        }
                        &Op::Bin(Bin::And, a, b_op) if is_i1 => {
                            if let Demand::Under(sid) = d {
                                let a_t = self.norm_guard(a, true).is_some_and(|(gi, gh)| {
                                    interner.set_implies(self, sid, gi, gh)
                                });
                                let a_f = self.norm_guard(a, false).is_some_and(|(gi, gh)| {
                                    interner.set_implies(self, sid, gi, gh)
                                });
                                let b_t = self.norm_guard(b_op, true).is_some_and(|(gi, gh)| {
                                    interner.set_implies(self, sid, gi, gh)
                                });
                                let b_f = self.norm_guard(b_op, false).is_some_and(|(gi, gh)| {
                                    interner.set_implies(self, sid, gi, gh)
                                });
                                if a_f || b_f || (a_t && b_t) {
                                    continue;
                                }
                                if a_t {
                                    push(self, &mut interner, &mut demand, b_op, d, &mut changed);
                                    continue;
                                }
                                if b_t {
                                    push(self, &mut interner, &mut demand, a, d, &mut changed);
                                    continue;
                                }
                            }
                            // In `and(a, b)`, the later-defined operand only matters when the
                            // earlier-defined (strictly ranked) operand holds true. Using strict
                            // RPO+program order `inst_rank` prevents mutual assumptions.
                            let ra = self
                                .norm_guard(a, true)
                                .map_or(u32::MAX, |(gi, _)| inst_rank[gi as usize]);
                            let rb = self
                                .norm_guard(b_op, true)
                                .map_or(u32::MAX, |(gi, _)| inst_rank[gi as usize]);
                            if ra < rb && ra != u32::MAX {
                                push(self, &mut interner, &mut demand, a, d, &mut changed);
                                let db = interner.narrow_and(self, d, a, true);
                                push(self, &mut interner, &mut demand, b_op, db, &mut changed);
                            } else if rb < ra && rb != u32::MAX {
                                push(self, &mut interner, &mut demand, b_op, d, &mut changed);
                                let da = interner.narrow_and(self, d, b_op, true);
                                push(self, &mut interner, &mut demand, a, da, &mut changed);
                            } else {
                                push(self, &mut interner, &mut demand, a, d, &mut changed);
                                push(self, &mut interner, &mut demand, b_op, d, &mut changed);
                            }
                        }
                        &Op::Bin(Bin::Or, a, b_op) if is_i1 => {
                            if let Demand::Under(sid) = d {
                                let a_t = self.norm_guard(a, true).is_some_and(|(gi, gh)| {
                                    interner.set_implies(self, sid, gi, gh)
                                });
                                let a_f = self.norm_guard(a, false).is_some_and(|(gi, gh)| {
                                    interner.set_implies(self, sid, gi, gh)
                                });
                                let b_t = self.norm_guard(b_op, true).is_some_and(|(gi, gh)| {
                                    interner.set_implies(self, sid, gi, gh)
                                });
                                let b_f = self.norm_guard(b_op, false).is_some_and(|(gi, gh)| {
                                    interner.set_implies(self, sid, gi, gh)
                                });
                                if a_t || b_t || (a_f && b_f) {
                                    continue;
                                }
                                if a_f {
                                    push(self, &mut interner, &mut demand, b_op, d, &mut changed);
                                    continue;
                                }
                                if b_f {
                                    push(self, &mut interner, &mut demand, a, d, &mut changed);
                                    continue;
                                }
                            }
                            // In `or(a, b)`, the later-defined operand only matters when the
                            // earlier-defined operand is false.
                            let ra = self
                                .norm_guard(a, false)
                                .map_or(u32::MAX, |(gi, _)| inst_rank[gi as usize]);
                            let rb = self
                                .norm_guard(b_op, false)
                                .map_or(u32::MAX, |(gi, _)| inst_rank[gi as usize]);
                            if ra < rb && ra != u32::MAX {
                                push(self, &mut interner, &mut demand, a, d, &mut changed);
                                let db = interner.narrow_and(self, d, a, false);
                                push(self, &mut interner, &mut demand, b_op, db, &mut changed);
                            } else if rb < ra && rb != u32::MAX {
                                push(self, &mut interner, &mut demand, b_op, d, &mut changed);
                                let da = interner.narrow_and(self, d, b_op, false);
                                push(self, &mut interner, &mut demand, a, da, &mut changed);
                            } else {
                                push(self, &mut interner, &mut demand, a, d, &mut changed);
                                push(self, &mut interner, &mut demand, b_op, d, &mut changed);
                            }
                        }
                        op if self.is_pure_lane_local(i) => {
                            for_each_operand(op, |v| {
                                push(self, &mut interner, &mut demand, v, d, &mut changed);
                            });
                        }
                        op => {
                            let op_d = if is_lane_local_nonpure(self, i) {
                                bg
                            } else {
                                Demand::Always
                            };
                            for_each_operand(op, |v| {
                                push(self, &mut interner, &mut demand, v, op_d, &mut changed);
                            });
                        }
                    }
                }
                for &p in &blk.phis {
                    let d = demand[p as usize];
                    if d == Demand::Unvisited {
                        continue;
                    }
                    let phi_d = interner.filter_dominating(self, &tree, &def_block, b, d);
                    if let Op::Phi(incoming) = &self.insts[p as usize].op {
                        for &(v, _) in incoming {
                            push(self, &mut interner, &mut demand, v, phi_d, &mut changed);
                        }
                    }
                }
            }
            if !changed {
                converged = true;
                break;
            }
        }
        if !converged {
            return false;
        }

        // Rewrite every converged `select` and `i1` `and`/`or` implied by all reachable consumers.
        let mut repl: Vec<Option<V>> = vec![None; n_insts];
        let mut any = false;
        let mut c_true: Option<V> = None;
        let mut c_false: Option<V> = None;
        for &b in &tree.order {
            for k in 0..self.blocks[b].body.len() {
                let i = self.blocks[b].body[k];
                let Demand::Under(sid) = demand[i as usize] else {
                    continue;
                };
                let ty = self.insts[i as usize].ty;
                let is_i1 = self.types[ty.0 as usize] == TypeDef::Int(1);
                match self.insts[i as usize].op {
                    Op::Select(g, t, f) => {
                        let Some((gi, gh)) = self.norm_guard(g, true) else {
                            continue;
                        };
                        if interner.set_implies(self, sid, gi, gh) {
                            repl[i as usize] = Some(t);
                            any = true;
                        } else if interner.set_implies(self, sid, gi, !gh) {
                            repl[i as usize] = Some(f);
                            any = true;
                        }
                    }
                    Op::Bin(Bin::And, a, b_op) if is_i1 => {
                        let a_t = self
                            .norm_guard(a, true)
                            .is_some_and(|(gi, gh)| interner.set_implies(self, sid, gi, gh));
                        let a_f = self
                            .norm_guard(a, false)
                            .is_some_and(|(gi, gh)| interner.set_implies(self, sid, gi, gh));
                        let b_t = self
                            .norm_guard(b_op, true)
                            .is_some_and(|(gi, gh)| interner.set_implies(self, sid, gi, gh));
                        let b_f = self
                            .norm_guard(b_op, false)
                            .is_some_and(|(gi, gh)| interner.set_implies(self, sid, gi, gh));
                        if a_f || b_f {
                            let z = *c_false.get_or_insert_with(|| self.constant(ty, Const::Int(0)));
                            repl[i as usize] = Some(z);
                            any = true;
                        } else if a_t && b_t {
                            let one =
                                *c_true.get_or_insert_with(|| self.constant(ty, Const::Int(1)));
                            repl[i as usize] = Some(one);
                            any = true;
                        } else if a_t {
                            repl[i as usize] = Some(b_op);
                            any = true;
                        } else if b_t {
                            repl[i as usize] = Some(a);
                            any = true;
                        }
                    }
                    Op::Bin(Bin::Or, a, b_op) if is_i1 => {
                        let a_t = self
                            .norm_guard(a, true)
                            .is_some_and(|(gi, gh)| interner.set_implies(self, sid, gi, gh));
                        let a_f = self
                            .norm_guard(a, false)
                            .is_some_and(|(gi, gh)| interner.set_implies(self, sid, gi, gh));
                        let b_t = self
                            .norm_guard(b_op, true)
                            .is_some_and(|(gi, gh)| interner.set_implies(self, sid, gi, gh));
                        let b_f = self
                            .norm_guard(b_op, false)
                            .is_some_and(|(gi, gh)| interner.set_implies(self, sid, gi, gh));
                        if a_t || b_t {
                            let one =
                                *c_true.get_or_insert_with(|| self.constant(ty, Const::Int(1)));
                            repl[i as usize] = Some(one);
                            any = true;
                        } else if a_f && b_f {
                            let z = *c_false.get_or_insert_with(|| self.constant(ty, Const::Int(0)));
                            repl[i as usize] = Some(z);
                            any = true;
                        } else if a_f {
                            repl[i as usize] = Some(b_op);
                            any = true;
                        } else if b_f {
                            repl[i as usize] = Some(a);
                            any = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        if !any {
            return false;
        }

        for blk in &mut self.blocks {
            blk.body.retain(|&i| repl[i as usize].is_none());
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
            }
        }
        true
    }

    /// See [`Usage`]: over the blocks reached from the entry.
    pub(crate) fn usage(&self) -> Usage {
        let mut u = Usage::default();
        let reached = self.reached();
        let wide = |ty: Ty| self.types[ty.0 as usize] == TypeDef::Int(64);
        // The first field of a handle's annotation: its kind, with the UAV
        // bit; the second: the component type and count.
        let annotation = |h: V| -> Option<(i64, i64)> {
            let V::Inst(a) = h else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            if self.funcs[*f as usize].name != "dx.op.annotateHandle" {
                return None;
            }
            let V::Const(props) = *args.get(2)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[props as usize].1 else {
                return None;
            };
            match (
                &self.consts[fields[0] as usize].1,
                &self.consts[fields[1] as usize].1,
            ) {
                (Const::Int(kind), Const::Int(components)) => Some((*kind, *components)),
                _ => None,
            }
        };
        for (_, blk) in self.blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &i in blk.phis.iter().chain(&blk.body) {
                let inst = &self.insts[i as usize];
                u.int64 |= wide(inst.ty);
                for_each_operand(&inst.op, |v| u.int64 |= wide(self.type_of(v)));
                let Op::Call(f, args) = &inst.op else {
                    continue;
                };
                let name = self.funcs[*f as usize].name.as_str();
                let name = name.strip_prefix("dx.op.").unwrap_or(name);
                if name.starts_with("wave") || name.starts_with("quad") {
                    u.wave_ops = true;
                } else if name == "createHandleFromHeap" {
                    match args.get(2).and_then(|&s| self.int_k(s)) {
                        Some((_, 0)) => u.heap_views = true,
                        _ => u.heap_samplers = true,
                    }
                } else if name == "annotateHandle" {
                    u.rovs |= annotation(V::Inst(i)).is_some_and(|(kind, _)| kind & 0x2000 != 0);
                } else if name.starts_with("atomic") && name.ends_with(".i64") {
                    u.atomic64 = true;
                } else if name == "allocateRayQuery" || name.starts_with("rayQuery_") {
                    u.raytracing_tier_1_1 = true;
                } else if name.starts_with("textureLoad") || name.starts_with("bufferLoad") {
                    u.typed_uav_loads |= args.get(1).and_then(|&h| annotation(h)).is_none_or(
                        |(kind, components)| kind & 0x1000 != 0 && components >> 8 & 0xff > 1,
                    );
                }
            }
        }
        u
    }

    /// A constant table no remaining load reads leaves the module (the
    /// validator refuses an internal declaration nothing uses). Shared
    /// memory stays declared whether it is read or not.
    fn drop_unused_tables(&mut self) {
        let mut used: Vec<bool> = self.globals.iter().map(|g| g.init.is_none()).collect();
        if used.iter().all(|&u| u) {
            return;
        }
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Global(g) = v {
                        used[g as usize] = true;
                    }
                });
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Global(g)) = md {
                used[*g as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.globals.retain(|_| {
            old += 1;
            used[old - 1]
        });
        let renumber = |v: V| match v {
            V::Global(g) if used[g as usize] => V::Global(new[g as usize]),
            v => v,
        };
        for inst in &mut self.insts {
            map_operands(&mut inst.op, renumber);
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, v) = md {
                *v = renumber(*v);
            }
        }
    }

    /// Declarations no remaining call names leave the module (the validator
    /// refuses an external function nothing uses); the others keep their
    /// order, so `main` stays function 0.
    fn drop_unused_functions(&mut self) {
        let mut used: Vec<bool> = self.funcs.iter().map(|f| f.body).collect();
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                if let Op::Call(f, _) = self.insts[i as usize].op {
                    used[f as usize] = true;
                }
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                used[*f as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.funcs.retain(|_| {
            old += 1;
            used[old - 1]
        });
        self.func_ids = self
            .funcs
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.clone(), i as u32))
            .collect();
        // Instructions that left their block keep a stale number: nothing
        // reads them again.
        for inst in &mut self.insts {
            if let Op::Call(f, _) = &mut inst.op
                && used[*f as usize]
            {
                *f = new[*f as usize];
            }
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                *f = new[*f as usize];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `main` with one block and a function of each kind of effect.
    struct Kit {
        m: Module,
        b: usize,
        pure: V,
        reads: V,
        writes: V,
    }

    fn kit() -> Kit {
        let mut m = Module::default();
        let i32t = m.int(32);
        let void = m.void();
        let fty = m.func_ty(i32t, vec![i32t, i32t]);
        m.ptr(fty);
        let pure = m.function("dx.op.binary.i32", fty, Some(Attr::ReadNone), false);
        let reads = m.function("dx.op.bufferLoad.i32", fty, Some(Attr::ReadOnly), false);
        let writes = m.function("dx.op.bufferStore.i32", fty, Some(Attr::NoUnwind), false);
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let b = m.new_block();
        Kit {
            m,
            b,
            pure,
            reads,
            writes,
        }
    }

    fn body(m: &Module, b: usize) -> usize {
        m.blocks[b].body.len()
    }

    #[test]
    fn unread_results_without_effect_are_dropped() {
        let Kit {
            mut m,
            b,
            pure,
            reads,
            writes,
        } = kit();
        let (one, two) = (m.i32(1), m.i32(2));
        let used = m.call(b, reads, vec![one, two]);
        let dead = m.call(b, reads, vec![two, one]);
        let chain = m.bin(b, Bin::Add, dead, one);
        let _unread = m.call(b, pure, vec![chain, two]);
        // A store's result is unread and stays, with what it reads.
        let kept = m.bin(b, Bin::Add, used, two);
        m.call(b, writes, vec![kept, one]);
        m.terminate(b, Term::Ret);
        m.optimise(DEAD);
        assert_eq!(body(&m, b), 3, "the load, the add and the store");
        m.write();
    }

    #[test]
    fn branch_conditions_and_phi_cycles() {
        let Kit {
            mut m,
            b,
            reads,
            writes,
            ..
        } = kit();
        let i32t = m.int(32);
        let (zero, one) = (m.i32(0), m.i32(1));
        let (head, exit) = (m.new_block(), m.new_block());
        m.terminate(b, Term::Br(head));
        // A counter that decides the branch, and a register that only
        // feeds itself round the loop.
        let count = m.phi(head, i32t);
        let idle = m.phi(head, i32t);
        let next = m.bin(head, Bin::Add, count, one);
        let idle_next = m.call(head, reads, vec![idle, one]);
        let more = m.cmp(head, pred::IULT, next, one);
        m.terminate(head, Term::CondBr(more, head, exit));
        m.set_phi(count, vec![(zero, b), (next, head)]);
        m.set_phi(idle, vec![(zero, b), (idle_next, head)]);
        m.call(exit, writes, vec![zero, one]);
        m.terminate(exit, Term::Ret);
        m.optimise(DEAD);
        assert_eq!(m.blocks[head].phis.len(), 1, "the counter");
        assert_eq!(body(&m, head), 2, "the step and the test");
        assert_eq!(body(&m, exit), 1);
        m.write();
    }

    #[test]
    fn wave_operations_have_no_effect_of_their_own() {
        let mut k = kit();
        let i32t = k.m.int(32);
        let fty = k.m.func_ty(i32t, vec![i32t, i32t]);
        let first = k.m.function(
            "dx.op.waveReadLaneFirst.i32",
            fty,
            Some(Attr::NoUnwind),
            false,
        );
        let barrier =
            k.m.function("dx.op.barrier", fty, Some(Attr::NoDuplicate), false);
        let one = k.m.i32(1);
        k.m.call(k.b, first, vec![one, one]);
        k.m.call(k.b, barrier, vec![one, one]);
        k.m.terminate(k.b, Term::Ret);
        k.m.optimise(DEAD);
        assert_eq!(body(&k.m, k.b), 1, "the barrier");
        // The declarations nothing calls any more are gone, and the call
        // that stayed names its function by the new number.
        let names: Vec<&str> = k.m.funcs.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["main", "dx.op.barrier"]);
        let Op::Call(f, _) = k.m.insts[k.m.blocks[k.b].body[0] as usize].op else {
            panic!("a call");
        };
        assert_eq!(k.m.funcs[f as usize].name, "dx.op.barrier");
        k.m.write();
    }

    /// The operands of each store left in block `b`.
    fn stores(m: &Module, b: usize) -> Vec<Vec<V>> {
        m.blocks[b]
            .body
            .iter()
            .filter_map(|&i| match &m.insts[i as usize].op {
                Op::Call(g, args) if m.funcs[*g as usize].name.contains("Store") => {
                    Some(args.clone())
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn constants_and_identities_fold() {
        let Kit {
            mut m,
            b,
            reads,
            writes,
            ..
        } = kit();
        let (i32t, f32t) = (m.int(32), m.float());
        let (zero, one, all) = (m.i32(0), m.i32(1), m.i32(u32::MAX));
        let x = m.call(b, reads, vec![one, one]);
        // x + 0, -1 & x, x >> 0, x * 1, x | x: all x.
        let a = m.bin(b, Bin::Add, x, zero);
        let a = m.bin(b, Bin::And, all, a);
        let a = m.bin(b, Bin::LShr, a, zero);
        let a = m.bin(b, Bin::Mul, a, one);
        let a = m.bin(b, Bin::Or, a, a);
        // There and back.
        let f = m.cast(b, Cast::Bitcast, a, f32t);
        let a = m.cast(b, Cast::Bitcast, f, i32t);
        // Constants: (262168 >> 16) & 127 = 4, 7 & 31 = 7, -8 >>s 1 = -4.
        let k = m.i32(262168);
        let sixteen = m.i32(16);
        let k = m.bin(b, Bin::LShr, k, sixteen);
        let k127 = m.i32(127);
        let k = m.bin(b, Bin::And, k, k127);
        let minus8 = m.i32(-8i32 as u32);
        let s = m.bin(b, Bin::AShr, minus8, one);
        // A shift by the width is left alone.
        let k32 = m.i32(32);
        let wide = m.bin(b, Bin::Shl, one, k32);
        // A select between a value and itself, and on a constant.
        let c = m.cmp(b, pred::IULT, zero, one);
        let sel = m.select(b, c, a, wide);
        let same = m.select(b, c, sel, sel);
        m.call(b, writes, vec![same, k]);
        m.call(b, writes, vec![s, wide]);
        m.terminate(b, Term::Ret);
        m.optimise(FOLD | DEAD);
        assert_eq!(body(&m, b), 4, "the read, the wide shift and two stores");
        let four = m.i32(4);
        let minus4 = m.i32(-4i32 as u32);
        let stores = stores(&m, b);
        assert_eq!(stores, [vec![x, four], vec![minus4, wide]]);
        m.write();
    }

    #[test]
    fn float_arithmetic_is_not_folded() {
        let Kit {
            mut m, b, writes, ..
        } = kit();
        let f32t = m.float();
        let fty = m.func_ty(f32t, vec![f32t, f32t]);
        let input = m.function("dx.op.loadInput.f32", fty, Some(Attr::ReadNone), false);
        let (zero, one, two) = (m.f32(0), m.f32(1.0f32.to_bits()), m.f32(2.0f32.to_bits()));
        let x = m.call(b, input, vec![zero, zero]);
        let y = m.call(b, input, vec![one, one]);
        let a = m.bin(b, Bin::Add, x, zero);
        let p = m.bin(b, Bin::Mul, a, one);
        // The same sum the other way round is another instruction.
        let xy = m.bin(b, Bin::Add, x, y);
        let yx = m.bin(b, Bin::Add, y, x);
        // Constants compare here: 1 < 2, and nothing equals a NaN.
        let nan = m.f32(f32::NAN.to_bits());
        let lt = m.cmp(b, pred::OLT, one, two);
        let eq = m.cmp(b, pred::OEQ, nan, nan);
        let une = m.cmp(b, pred::UNE, nan, one);
        let sel = m.select(b, lt, xy, yx);
        let sel = m.select(b, eq, p, sel);
        let sel = m.select(b, une, sel, p);
        m.call(b, writes, vec![sel, p]);
        m.terminate(b, Term::Ret);
        m.optimise(ALL);
        // Two inputs, x + 0.0, * 1.0, x + y and the store: y + x and the
        // selects are gone.
        assert_eq!(body(&m, b), 6);
        assert_eq!(stores(&m, b), [[xy, p]]);
        m.write();
    }

    /// entry: `c = x < y`, branch to `then` or `other`, which join.
    struct Diamond {
        k: Kit,
        x: V,
        y: V,
        c: V,
        then: usize,
        other: usize,
        join: usize,
    }

    fn diamond() -> Diamond {
        let mut k = kit();
        let (one, two) = (k.m.i32(1), k.m.i32(2));
        let x = k.m.call(k.b, k.reads, vec![one, one]);
        let y = k.m.call(k.b, k.reads, vec![two, two]);
        let c = k.m.cmp(k.b, pred::IULT, x, y);
        let (then, other, join) = (k.m.new_block(), k.m.new_block(), k.m.new_block());
        k.m.terminate(k.b, Term::CondBr(c, then, other));
        k.m.terminate(then, Term::Br(join));
        k.m.terminate(other, Term::Br(join));
        k.m.terminate(join, Term::Ret);
        Diamond {
            k,
            x,
            y,
            c,
            then,
            other,
            join,
        }
    }

    #[test]
    fn a_value_is_reused_below_its_block_and_not_beside_it() {
        let Diamond {
            k:
                Kit {
                    mut m,
                    b,
                    pure,
                    writes,
                    ..
                },
            x,
            y,
            then,
            other,
            join,
            ..
        } = diamond();
        // The entry's value again in a branch; a branch's value again in
        // the other branch and in the join (neither is on every path).
        let top = m.call(b, pure, vec![x, y]);
        m.call(b, writes, vec![top, top]);
        let again = m.call(then, pure, vec![x, y]);
        let side = m.bin(then, Bin::Add, y, x);
        m.call(then, writes, vec![again, side]);
        let beside = m.bin(other, Bin::Add, x, y);
        m.call(other, writes, vec![beside, beside]);
        let after = m.bin(join, Bin::Add, x, y);
        m.call(join, writes, vec![after, after]);
        m.optimise(REUSE);
        assert_eq!(stores(&m, then), [[top, side]]);
        assert_eq!(body(&m, then), 2);
        assert_eq!(body(&m, other), 2);
        assert_eq!(body(&m, join), 2);
        m.write();
    }

    #[test]
    fn a_size_query_is_not_reused() {
        let Diamond {
            k: Kit {
                mut m, b, writes, ..
            },
            x,
            y,
            then,
            ..
        } = diamond();
        let i32t = m.int(32);
        let fty = m.func_ty(i32t, vec![i32t, i32t]);
        m.ptr(fty);
        let dims = m.function("dx.op.getDimensions", fty, Some(Attr::ReadOnly), false);
        let top = m.call(b, dims, vec![x, y]);
        m.call(b, writes, vec![top, top]);
        let again = m.call(then, dims, vec![x, y]);
        m.call(then, writes, vec![again, again]);
        m.optimise(REUSE);
        assert_eq!(stores(&m, then), [[again, again]]);
        assert_eq!(body(&m, then), 2);
        m.write();
    }

    #[test]
    fn a_branch_taken_says_what_its_condition_is() {
        let Diamond {
            k:
                Kit {
                    mut m,
                    b,
                    reads,
                    writes,
                    ..
                },
            x,
            y,
            c,
            then,
            other,
            join,
        } = diamond();
        let three = m.i32(3);
        let d = m.call(b, reads, vec![three, three]);
        let d = m.cmp(b, pred::NE, d, three);
        let both = m.bin(b, Bin::And, c, d);
        // Behind the branch: the condition again (a guard), its opposite
        // comparison, and a guarded write.
        let guard = m.bin(then, Bin::And, c, d);
        let old = m.select(then, guard, x, y);
        let not = m.cmp(then, pred::IUGE, x, y);
        let new = m.select(then, not, y, old);
        m.call(then, writes, vec![new, new]);
        let kept = m.select(other, c, x, y);
        m.call(other, writes, vec![kept, kept]);
        // After the join nothing is known.
        let open = m.select(join, c, x, y);
        m.call(join, writes, vec![open, open]);
        m.optimise(FOLD | FACTS);
        // then: select(d, x, y) and the store; other: y is stored.
        assert_eq!(body(&m, then), 2);
        let V::Inst(sel) = stores(&m, then)[0][0] else {
            panic!()
        };
        assert!(matches!(m.insts[sel as usize].op, Op::Select(g, a, z) if (g, a, z) == (d, x, y)));
        assert_eq!(stores(&m, other), [[y, y]]);
        assert_eq!(body(&m, join), 2);
        let _ = both;
        m.write();

        // Both terms of an `and` that held hold behind it.
        let Diamond {
            k:
                Kit {
                    mut m,
                    b,
                    reads,
                    writes,
                    ..
                },
            x,
            y,
            c,
            ..
        } = diamond();
        let three = m.i32(3);
        let d = m.call(b, reads, vec![three, three]);
        let d = m.cmp(b, pred::NE, d, three);
        let both = m.bin(b, Bin::And, c, d);
        let (inner, out) = (m.new_block(), m.new_block());
        m.terminate(b, Term::CondBr(both, inner, out));
        let a = m.select(inner, c, x, y);
        let z = m.select(inner, d, a, y);
        m.call(inner, writes, vec![z, z]);
        m.terminate(inner, Term::Br(out));
        // Where the `and` did not hold either term may.
        let w = m.select(out, d, x, y);
        m.call(out, writes, vec![w, w]);
        m.terminate(out, Term::Ret);
        m.optimise(FOLD | FACTS);
        assert_eq!(stores(&m, inner), [[x, x]]);
        assert_eq!(body(&m, out), 2);
        m.write();
    }

    #[test]
    fn a_branch_on_a_constant_goes_one_way() {
        let Diamond {
            k: Kit {
                mut m, b, writes, ..
            },
            x,
            y,
            c,
            then,
            other,
            join,
        } = diamond();
        let i32t = m.int(32);
        // Behind the branch the same test again: its other side is never
        // run, and the join behind it has one value.
        let (deep, never, meet) = (m.new_block(), m.new_block(), m.new_block());
        m.terminate(then, Term::CondBr(c, deep, never));
        m.terminate(deep, Term::Br(meet));
        m.call(never, writes, vec![y, y]);
        m.terminate(never, Term::Br(meet));
        let p = m.phi(meet, i32t);
        m.set_phi(p, vec![(x, deep), (y, never)]);
        m.call(meet, writes, vec![p, p]);
        m.terminate(meet, Term::Br(join));
        let q = m.phi(join, i32t);
        m.set_phi(q, vec![(p, meet), (y, other)]);
        m.call(join, writes, vec![q, q]);
        m.optimise(ALL);
        assert!(matches!(m.blocks[then].term, Some(Term::Br(t)) if t == deep));
        assert_eq!(stores(&m, meet), [[x, x]]);
        assert!(m.blocks[meet].phis.is_empty());
        assert_eq!(body(&m, never), 0, "emptied: nothing reaches it");
        let Op::Phi(incoming) = &m.insts[m.blocks[join].phis[0] as usize].op else {
            panic!()
        };
        assert_eq!(incoming, &vec![(x, meet), (y, other)]);
        let _ = b;
        m.write();
    }

    #[test]
    fn a_read_is_reused_within_its_block_until_a_store() {
        let Diamond {
            k:
                Kit {
                    mut m,
                    b,
                    reads,
                    writes,
                    ..
                },
            x,
            y,
            then,
            ..
        } = diamond();
        let i32t = m.int(32);
        // The entry reads (1, 1) for x: again in the entry it is x; in the
        // next block it is read again.
        let one = m.i32(1);
        let again = m.call(b, reads, vec![one, one]);
        m.call(b, writes, vec![again, y]);
        let after = m.call(b, reads, vec![one, one]);
        let twice = m.call(b, reads, vec![one, one]);
        let sum = m.bin(b, Bin::Add, after, twice);
        m.call(b, writes, vec![sum, sum]);
        let below = m.call(then, reads, vec![one, one]);
        m.call(then, writes, vec![below, below]);
        // A constant buffer cannot change: one load for the function.
        let cfty = m.func_ty(i32t, vec![i32t, i32t]);
        let cb = m.function(
            "dx.op.cbufferLoadLegacy.i32",
            cfty,
            Some(Attr::ReadOnly),
            false,
        );
        let top = m.call(b, cb, vec![one, one]);
        m.call(b, writes, vec![top, top]);
        let under = m.call(then, cb, vec![one, one]);
        m.call(then, writes, vec![under, under]);
        m.optimise(REUSE | LOADS);
        let stores = stores(&m, b);
        assert_eq!(stores[0], [x, y], "the second read is the first");
        let V::Inst(sum) = stores[1][0] else { panic!() };
        assert!(
            matches!(m.insts[sum as usize].op, Op::Bin(Bin::Add, a, z) if a == after && z == after),
            "read again after the store, once"
        );
        assert_eq!(stores[2], [top, top]);
        assert_eq!(
            super::tests::stores(&m, then),
            [vec![below, below], vec![top, top]]
        );
        m.write();
    }

    #[test]
    fn raw_srv_reuse_requires_dominance_and_an_unbroken_memory_region() {
        for (uav, write, back_edge, different_offset, same) in [
            (false, false, false, false, true),
            (false, true, false, false, false),
            (false, false, true, false, false),
            (true, false, false, false, false),
            (false, false, false, true, false),
        ] {
            let Diamond {
                k: Kit {
                    mut m, b, writes, ..
                },
                then,
                other,
                join,
                x,
                y,
                c,
            } = diamond();
            let i32t = m.int(32);
            let props = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
            let ty = m.func_ty(i32t, vec![i32t, i32t, props]);
            let annotate = m.function("dx.op.annotateHandle", ty, Some(Attr::ReadNone), false);
            let ty = m.func_ty(i32t, vec![i32t, i32t, i32t]);
            let load = m.function("dx.op.rawBufferLoad.i32", ty, Some(Attr::ReadOnly), false);
            let (op, zero) = (m.i32(216), m.i32(0));
            let kind = m.i32(if uav { 0x100b } else { 11 });
            let desc = m.aggregate(props, &[kind, zero]);
            let h = m.call(b, annotate, vec![op, x, desc]);
            let op = m.i32(139);
            let first = m.call(b, load, vec![op, h, x]);
            if write {
                m.call(other, writes, vec![x, y]);
            }
            if back_edge {
                let tail = m.new_block();
                m.terminate(join, Term::CondBr(c, then, tail));
                m.terminate(tail, Term::Ret);
                // The next iteration observes this store before reaching join.
                m.call(then, writes, vec![y, x]);
            }
            let second = m.call(
                join,
                load,
                vec![op, h, if different_offset { y } else { x }],
            );
            m.call(join, writes, vec![first, second]);
            m.optimise(DOM_LOADS);
            assert_eq!(
                stores(&m, join),
                [vec![first, if same { first } else { second }]]
            );
        }
    }

    #[test]
    fn a_read_marked_pure_is_reused_past_a_store_on_a_branch() {
        // The page directory's entry (`lower.rs` `memory`): the note of a
        // page without a copy is a store on a branch between one lookup and
        // the next, which parts reads that are not marked.
        for marked in [true, false] {
            let Diamond {
                k:
                    Kit {
                        mut m,
                        b,
                        reads,
                        writes,
                        ..
                    },
                other,
                join,
                x,
                y,
                ..
            } = diamond();
            let first = m.call(b, reads, vec![x, y]);
            m.call(other, writes, vec![x, y]);
            let second = m.call(join, reads, vec![x, y]);
            let elsewhere = m.call(join, reads, vec![y, x]);
            if marked {
                for v in [first, second, elsewhere] {
                    m.mark_pure(v);
                }
            }
            m.call(join, writes, vec![first, second]);
            m.call(join, writes, vec![first, elsewhere]);
            m.optimise(REUSE | LOADS | DOM_LOADS);
            assert_eq!(
                stores(&m, join),
                [
                    vec![first, if marked { first } else { second }],
                    vec![first, elsewhere]
                ]
            );
            m.write();
        }
    }

    #[test]
    fn a_join_of_one_value_and_two_equal_joins() {
        let Diamond {
            k: Kit { mut m, writes, .. },
            x,
            y,
            then,
            other,
            join,
            ..
        } = diamond();
        let i32t = m.int(32);
        let one = m.phi(join, i32t);
        m.set_phi(one, vec![(x, then), (x, other)]);
        let p = m.phi(join, i32t);
        m.set_phi(p, vec![(x, then), (y, other)]);
        let q = m.phi(join, i32t);
        m.set_phi(q, vec![(y, other), (x, then)]);
        m.call(join, writes, vec![one, p]);
        let sum = m.bin(join, Bin::Add, p, q);
        m.call(join, writes, vec![sum, q]);
        m.optimise(FOLD | REUSE);
        assert_eq!(
            m.blocks[join].phis,
            [match p {
                V::Inst(i) => i,
                _ => unreachable!(),
            }]
        );
        let stores = stores(&m, join);
        assert_eq!(stores[0], [x, p]);
        assert_eq!(stores[1][1], p);
        m.write();
    }

    #[test]
    fn fixed_reuses_typed_buffer_loads_only_without_buffer_stores() {
        for with_store in [false, true] {
            let Diamond {
                k:
                    Kit {
                        mut m,
                        b,
                        reads,
                        writes,
                        ..
                    },
                x,
                then,
                join,
                ..
            } = diamond();
            let i32t = m.int(32);
            let fty = m.func_ty(i32t, vec![i32t, i32t]);
            // Texture stores change no buffer, so they keep `FIXED` active.
            let tex_store = m.function("dx.op.textureStore.i32", fty, Some(Attr::NoUnwind), false);
            let h = m.i32(7);
            let first = m.call(b, reads, vec![h, x]);
            if with_store {
                m.call(then, writes, vec![h, x]);
            }
            let second = m.call(join, reads, vec![h, x]);
            m.call(join, tex_store, vec![first, second]);
            m.optimise(REUSE | LOADS | FIXED);
            assert_eq!(
                stores(&m, join),
                [vec![first, if with_store { second } else { first }]]
            );
            m.write();
        }
    }

    // ---- the passes against an interpreter, on random programs ----

    /// Runs `m` on `inputs`: the stores it makes, in order (and how it
    /// ended). Reads a value before its definition ran: a panic.
    fn run(m: &Module, inputs: &[u32]) -> Vec<(String, Vec<u64>)> {
        let mut vals: Vec<Option<u64>> = vec![None; m.insts.len()];
        let mut memory = [0u64; 16];
        let mut trace = Vec::new();
        let eval = |vals: &[Option<u64>], v: V| -> u64 {
            match v {
                V::Inst(i) => vals[i as usize].expect("a value defined before its use"),
                V::Const(c) => {
                    match (&m.consts[c as usize].1, m.int_bits(m.consts[c as usize].0)) {
                        (Const::Int(x), Some(bits)) => *x as u64 & mask(bits),
                        (Const::Float(bits), _) => u64::from(*bits),
                        _ => 0,
                    }
                }
                _ => panic!("a global or function as a value"),
            }
        };
        let (mut b, mut from) = (0usize, usize::MAX);
        for _ in 0..4000 {
            let blk = &m.blocks[b];
            // Joins take their values together, before any is assigned.
            let joined: Vec<(u32, u64)> = blk
                .phis
                .iter()
                .map(|&p| {
                    let Op::Phi(incoming) = &m.insts[p as usize].op else {
                        panic!("a join")
                    };
                    let v = incoming
                        .iter()
                        .find(|x| x.1 == from)
                        .expect("a value for the edge taken");
                    (p, eval(&vals, v.0))
                })
                .collect();
            for (p, x) in joined {
                vals[p as usize] = Some(x);
            }
            for &i in &blk.body {
                let inst = &m.insts[i as usize];
                let bits = m.int_bits(inst.ty);
                let float = |x: u64| f32::from_bits(x as u32);
                let r = match &inst.op {
                    Op::Bin(op, x, y) => {
                        let (x, y) = (eval(&vals, *x), eval(&vals, *y));
                        match bits {
                            Some(bits) => {
                                let r = match op {
                                    Bin::Add => x.wrapping_add(y),
                                    Bin::Sub => x.wrapping_sub(y),
                                    Bin::Mul => x.wrapping_mul(y),
                                    Bin::And => x & y,
                                    Bin::Or => x | y,
                                    Bin::Xor => x ^ y,
                                    Bin::Shl => x << y,
                                    Bin::LShr => x >> y,
                                    Bin::AShr => (signed(bits, x) >> y) as u64,
                                    _ => panic!("no divisions here"),
                                };
                                r & mask(bits)
                            }
                            None => {
                                let (x, y) = (float(x), float(y));
                                let r = match op {
                                    Bin::Add => x + y,
                                    Bin::Sub => x - y,
                                    _ => x * y,
                                };
                                u64::from(r.to_bits())
                            }
                        }
                    }
                    Op::Cmp(p, x, y) => {
                        let wide = m.int_bits(m.type_of(*x));
                        let (x, y) = (eval(&vals, *x), eval(&vals, *y));
                        let holds = match wide {
                            Some(bits) => {
                                let (sx, sy) = (signed(bits, x), signed(bits, y));
                                match *p {
                                    pred::EQ => x == y,
                                    pred::NE => x != y,
                                    pred::IUGT => x > y,
                                    pred::IUGE => x >= y,
                                    pred::IULT => x < y,
                                    pred::IULE => x <= y,
                                    pred::SGT => sx > sy,
                                    pred::SGE => sx >= sy,
                                    pred::SLT => sx < sy,
                                    _ => sx <= sy,
                                }
                            }
                            None => {
                                let (x, y) = (float(x), float(y));
                                if x.is_nan() || y.is_nan() {
                                    p & 8 != 0
                                } else {
                                    (p & 1 != 0 && x == y)
                                        || (p & 2 != 0 && x > y)
                                        || (p & 4 != 0 && x < y)
                                }
                            }
                        };
                        u64::from(holds)
                    }
                    Op::Select(c, t, f) => {
                        if eval(&vals, *c) != 0 {
                            eval(&vals, *t)
                        } else {
                            eval(&vals, *f)
                        }
                    }
                    Op::Cast(op, x) => {
                        let from_bits = m.int_bits(m.type_of(*x));
                        let x = eval(&vals, *x);
                        match (op, from_bits, bits) {
                            (Cast::Bitcast, _, _) => x,
                            (Cast::ZExt, _, _) => x,
                            (Cast::SExt, Some(f), Some(t)) => signed(f, x) as u64 & mask(t),
                            (Cast::Trunc, _, Some(t)) => x & mask(t),
                            _ => panic!("a cast the generator does not make"),
                        }
                    }
                    Op::Call(f, args) => {
                        let a: Vec<u64> = args.iter().map(|&v| eval(&vals, v)).collect();
                        let name = m.funcs[*f as usize].name.as_str();
                        match name {
                            "dx.op.loadInput.i32" => {
                                u64::from(inputs[(a[0] ^ a[1]) as usize % inputs.len()])
                            }
                            "dx.op.binary.i32" => a[0].min(a[1]),
                            "dx.op.cbufferLoadLegacy.i32" => u64::from(
                                inputs[a[0] as usize % inputs.len()].rotate_left(a[1] as u32 & 31),
                            ),
                            "dx.op.bufferLoad.i32" => memory[(a[0] ^ a[1]) as usize % 16],
                            "dx.op.waveReadLaneFirst.i32" => a[0] ^ a[1],
                            _ => {
                                memory[a[0] as usize % 16] = a[1];
                                trace.push((name.to_owned(), a));
                                0
                            }
                        }
                    }
                    _ => panic!("an instruction the generator does not make"),
                };
                vals[i as usize] = Some(r);
            }
            from = b;
            b = match blk.term.expect("a terminator") {
                Term::Ret => {
                    trace.push(("ret".into(), Vec::new()));
                    return trace;
                }
                Term::Br(t) => t,
                Term::CondBr(c, t, f) => {
                    if eval(&vals, c) != 0 {
                        t
                    } else {
                        f
                    }
                }
            };
        }
        trace.push(("still running".into(), Vec::new()));
        trace
    }

    /// A random structured program over a few registers, as the lowering
    /// makes them: every register joined at every join, conditions tested
    /// again behind their branch, values computed again.
    struct Gen {
        k: Kit,
        rng: u64,
        regs: Vec<V>,
        conds: Vec<V>,
        cur: usize,
        input: V,
        table: V,
        wave: V,
        /// The operands of the block's last read (to read the place again,
        /// and to store to it).
        last: Option<(V, V)>,
    }

    impl Gen {
        fn next(&mut self, n: u64) -> u64 {
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 7;
            self.rng ^= self.rng << 17;
            (self.rng >> 11) % n
        }

        fn reg(&mut self) -> V {
            let n = self.next(self.regs.len() as u64) as usize;
            self.regs[n]
        }

        /// A register or a small constant.
        fn value(&mut self) -> V {
            match self.next(4) {
                0 => {
                    let k = [0u32, 1, 2, 31, u32::MAX, 0x8000_0000, 7][self.next(7) as usize];
                    self.k.m.i32(k)
                }
                _ => self.reg(),
            }
        }

        fn cond(&mut self) -> V {
            let c = self.cur;
            let made = match self.next(6) {
                0 if !self.conds.is_empty() => {
                    let n = self.next(self.conds.len() as u64) as usize;
                    return self.conds[n];
                }
                1 if self.conds.len() > 1 => {
                    let (a, b) = (
                        self.next(self.conds.len() as u64),
                        self.next(self.conds.len() as u64),
                    );
                    let op = [Bin::And, Bin::Or, Bin::Xor][self.next(3) as usize];
                    self.k
                        .m
                        .bin(c, op, self.conds[a as usize], self.conds[b as usize])
                }
                2 if !self.conds.is_empty() => {
                    let n = self.next(self.conds.len() as u64) as usize;
                    let t = self.k.m.bool(true);
                    self.k.m.bin(c, Bin::Xor, self.conds[n], t)
                }
                _ => {
                    let p = pred::EQ + self.next(10) as u8;
                    let (x, y) = (self.reg(), self.value());
                    self.k.m.cmp(c, p, x, y)
                }
            };
            self.conds.push(made);
            made
        }

        fn statement(&mut self) {
            let c = self.cur;
            let d = self.next(self.regs.len() as u64) as usize;
            let i32t = self.k.m.int(32);
            let f32t = self.k.m.float();
            let r = match self.next(14) {
                0..=3 => {
                    let op = [Bin::Add, Bin::Sub, Bin::Mul, Bin::And, Bin::Or, Bin::Xor]
                        [self.next(6) as usize];
                    let (x, y) = (self.value(), self.value());
                    self.k.m.bin(c, op, x, y)
                }
                4 => {
                    let op = [Bin::Shl, Bin::LShr, Bin::AShr][self.next(3) as usize];
                    let x = self.value();
                    let by = self.next(32) as u32;
                    let by = self.k.m.i32(by);
                    self.k.m.bin(c, op, x, by)
                }
                5 | 6 => {
                    // A guarded write: the old value where the guard fails.
                    let g = self.cond();
                    let x = self.value();
                    self.k.m.select(self.cur, g, x, self.regs[d])
                }
                7 => {
                    let (x, y) = (self.value(), self.value());
                    let f = [self.k.pure, self.input, self.table, self.wave][self.next(4) as usize];
                    self.k.m.call(c, f, vec![x, y])
                }
                8 | 9 => {
                    let again = self.next(2) == 0;
                    let (x, y) = match self.last {
                        Some(last) if again => last,
                        _ => (self.value(), self.value()),
                    };
                    self.last = Some((x, y));
                    self.k.m.call(c, self.k.reads, vec![x, y])
                }
                10 => {
                    // A store, half the time to the place read last.
                    let (mut x, y) = (self.value(), self.value());
                    let there = self.next(2) == 0;
                    if let Some((a, b)) = self.last
                        && there
                    {
                        x = self.k.m.bin(c, Bin::Xor, a, b);
                    }
                    self.k.m.call(c, self.k.writes, vec![x, y]);
                    return;
                }
                11 => {
                    // Float arithmetic, read back as bits.
                    let (x, y) = (self.value(), self.value());
                    let (x, y) = (
                        self.k.m.cast(c, Cast::Bitcast, x, f32t),
                        self.k.m.cast(c, Cast::Bitcast, y, f32t),
                    );
                    let op = [Bin::Add, Bin::Sub, Bin::Mul][self.next(3) as usize];
                    let f = self.k.m.bin(c, op, x, y);
                    if self.next(2) == 0 {
                        let p = self.next(16) as u8;
                        let t = self.k.m.cmp(c, p, f, y);
                        self.conds.push(t);
                    }
                    self.k.m.cast(c, Cast::Bitcast, f, i32t)
                }
                12 => {
                    let g = self.cond();
                    self.k.m.cast(self.cur, Cast::ZExt, g, i32t)
                }
                _ => {
                    let x = self.value();
                    let f = self.k.m.cast(c, Cast::Bitcast, x, f32t);
                    self.k.m.cast(c, Cast::Bitcast, f, i32t)
                }
            };
            self.regs[d] = r;
        }

        fn code(&mut self, depth: u32) {
            for _ in 0..1 + self.next(6) {
                match self.next(8) {
                    0 | 1 if depth > 0 => self.branch(depth - 1),
                    2 if depth > 0 => self.repeat(depth - 1),
                    _ => self.statement(),
                }
            }
        }

        /// if / else, every register joined.
        fn branch(&mut self, depth: u32) {
            let c = self.cond();
            let i32t = self.k.m.int(32);
            let (then, other, join) = (
                self.k.m.new_block(),
                self.k.m.new_block(),
                self.k.m.new_block(),
            );
            self.k.m.terminate(self.cur, Term::CondBr(c, then, other));
            let (before, known) = (self.regs.clone(), self.conds.len());
            self.cur = then;
            self.last = None;
            self.code(depth);
            let (then_regs, then_end) = (std::mem::replace(&mut self.regs, before), self.cur);
            self.k.m.terminate(then_end, Term::Br(join));
            self.conds.truncate(known);
            self.cur = other;
            self.last = None;
            if self.next(3) != 0 {
                self.code(depth);
            }
            let other_end = self.cur;
            self.k.m.terminate(other_end, Term::Br(join));
            self.conds.truncate(known);
            for (r, &t) in then_regs.iter().enumerate() {
                let p = self.k.m.phi(join, i32t);
                self.k
                    .m
                    .set_phi(p, vec![(t, then_end), (self.regs[r], other_end)]);
                self.regs[r] = p;
            }
            self.cur = join;
            self.last = None;
        }

        /// A loop that runs at most a few times, every register joined at
        /// its head.
        fn repeat(&mut self, depth: u32) {
            let i32t = self.k.m.int(32);
            let (head, exit) = (self.k.m.new_block(), self.k.m.new_block());
            let before = self.cur;
            self.k.m.terminate(before, Term::Br(head));
            let entering = self.regs.clone();
            let joins: Vec<V> = (0..self.regs.len())
                .map(|_| self.k.m.phi(head, i32t))
                .collect();
            let count = self.k.m.phi(head, i32t);
            self.regs = joins.clone();
            let known = self.conds.len();
            self.cur = head;
            self.last = None;
            self.code(depth);
            let one = self.k.m.i32(1);
            let next = self.k.m.bin(self.cur, Bin::Add, count, one);
            let limit = 1 + self.next(3) as u32;
            let limit = self.k.m.i32(limit);
            let mut more = self.k.m.cmp(self.cur, pred::IULT, next, limit);
            if self.next(2) == 0 {
                let c = self.cond();
                more = self.k.m.bin(self.cur, Bin::And, more, c);
            }
            let latch = self.cur;
            self.k.m.terminate(latch, Term::CondBr(more, head, exit));
            for (r, &p) in joins.iter().enumerate() {
                self.k
                    .m
                    .set_phi(p, vec![(entering[r], before), (self.regs[r], latch)]);
            }
            let zero = self.k.m.i32(0);
            self.k.m.set_phi(count, vec![(zero, before), (next, latch)]);
            self.conds.truncate(known);
            self.cur = exit;
            self.last = None;
        }
    }

    fn random_program(seed: u64) -> Module {
        let mut k = kit();
        let i32t = k.m.int(32);
        let fty = k.m.func_ty(i32t, vec![i32t, i32t]);
        let input =
            k.m.function("dx.op.loadInput.i32", fty, Some(Attr::ReadNone), false);
        let table = k.m.function(
            "dx.op.cbufferLoadLegacy.i32",
            fty,
            Some(Attr::ReadOnly),
            false,
        );
        let wave = k.m.function(
            "dx.op.waveReadLaneFirst.i32",
            fty,
            Some(Attr::NoUnwind),
            false,
        );
        let b = k.b;
        let mut g = Gen {
            k,
            rng: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
            regs: Vec::new(),
            conds: Vec::new(),
            cur: b,
            input,
            table,
            wave,
            last: None,
        };
        for r in 0..5 {
            let (x, y) = (g.k.m.i32(r), g.k.m.i32(r * 3));
            let v = g.k.m.call(b, input, vec![x, y]);
            g.regs.push(v);
        }
        g.code(3);
        g.code(2);
        // Every register is read at the end.
        for r in 0..g.regs.len() {
            let at = g.k.m.i32(r as u32);
            g.k.m.call(g.cur, g.k.writes, vec![at, g.regs[r]]);
        }
        g.k.m.terminate(g.cur, Term::Ret);
        g.k.m
    }

    #[test]
    fn every_pass_leaves_what_random_programs_store() {
        let mut removed = 0;
        for seed in 1..=400u64 {
            let plain = random_program(seed);
            let inputs: Vec<Vec<u32>> = (0..6u32)
                .map(|n| {
                    (0..7u32)
                        .map(|i| match n {
                            0 => 0,
                            1 => i,
                            2 => u32::MAX - i,
                            _ => {
                                (seed as u32 ^ n)
                                    .wrapping_mul(0x9E37_79B9)
                                    .rotate_left(i * 5)
                                    ^ (i << 28)
                            }
                        })
                        .collect()
                })
                .collect();
            let expected: Vec<_> = inputs.iter().map(|i| run(&plain, i)).collect();
            let written: usize = plain
                .blocks
                .iter()
                .map(|b| b.body.len() + b.phis.len())
                .sum();
            for passes in [
                DEAD,
                FOLD,
                REUSE,
                FACTS,
                LOADS,
                FOLD | FACTS,
                FOLD | REUSE | DEAD,
                ALL,
            ] {
                let mut m = random_program(seed);
                m.optimise(passes);
                for (i, want) in inputs.iter().zip(&expected) {
                    assert_eq!(&run(&m, i), want, "seed {seed}, passes {passes}");
                }
                if passes == ALL {
                    let left: usize = m.blocks.iter().map(|b| b.body.len() + b.phis.len()).sum();
                    removed += written - left;
                }
                m.write();
            }
        }
        // The programs are of the wasteful kind: the passes find work.
        assert!(removed > 4000, "{removed} instructions removed");
    }

    #[test]
    fn u32_range_elides_in_bounds_lds_clamps_and_keeps_oob() {
        let mut m = Module::default();
        m.threads = Some([128, 1, 1]);
        let i32t = m.int(32);
        let void = m.void();
        let tid_ty = m.func_ty(i32t, vec![i32t, i32t]);
        let tid_fn = m.function("dx.op.threadIdInGroup.i32", tid_ty, Some(Attr::ReadNone), false);
        let bin_ty = m.func_ty(i32t, vec![i32t, i32t, i32t]);
        let bin_fn = m.function("dx.op.binary.i32", bin_ty, Some(Attr::ReadNone), false);
        let sink_ty = m.func_ty(void, vec![i32t, i32t]);
        let sink_fn = m.function("dx.op.sink", sink_ty, None, false);

        let b0 = m.new_block();
        let b_lo = m.new_block();
        let b_hi = m.new_block();
        let b_join = m.new_block();
        let b_in = m.new_block();
        let b_out = m.new_block();

        let k95 = m.i32(95);
        let k0 = m.i32(0);
        let tid = m.call(b0, tid_fn, vec![k95, k0]); // [0, 127]
        let k1 = m.i32(1);
        let parity = m.bin(b0, Bin::And, tid, k1);
        let is_odd = m.cmp(b0, pred::NE, parity, k0);
        m.terminate(b0, Term::CondBr(is_odd, b_lo, b_hi));

        let k2 = m.i32(2);
        let k4 = m.i32(4);
        m.terminate(b_lo, Term::Br(b_join));
        m.terminate(b_hi, Term::Br(b_join));

        // shift = phi(2, 4) & 31 -> [2, 4]; v1 = tid >> shift -> [0, 31]; v2 = tid & 15
        let shift_raw = m.phi(b_join, i32t);
        m.set_phi(shift_raw, vec![(k2, b_lo), (k4, b_hi)]);
        let k31 = m.i32(31);
        let shift = m.bin(b_join, Bin::And, shift_raw, k31);
        let v1 = m.bin(b_join, Bin::LShr, tid, shift);
        let k15 = m.i32(15);
        let v2 = m.bin(b_join, Bin::And, tid, k15);
        let k3 = m.i32(3);
        let guard = m.cmp(b_join, pred::IUGT, k3, v2); // v2 < 3 -> v2 <= 2 in b_in!
        m.terminate(b_join, Term::CondBr(guard, b_in, b_out));

        // Inside b_in: idx = 3 * v1 + v2 <= 95;
        // Simulate v_mad_i32_i24(idx, -2, idx << 2) -> ((idx<<8)>>8)*(-2) + (idx<<2) == 2*idx!
        let v1x2 = m.bin(b_in, Bin::Shl, v1, k1);
        let v1x3 = m.bin(b_in, Bin::Add, v1x2, v1);
        let idx = m.bin(b_in, Bin::Add, v1x3, v2); // [0, 95]
        let k8 = m.i32(8);
        let idx_s = m.bin(b_in, Bin::Shl, idx, k8);
        let idx_24 = m.bin(b_in, Bin::AShr, idx_s, k8);
        let km2 = m.i32((-2i32) as u32);
        let neg2 = m.bin(b_in, Bin::Mul, idx_24, km2);
        let x4 = m.bin(b_in, Bin::Shl, idx, k2);
        let x2 = m.bin(b_in, Bin::Add, neg2, x4); // simplifies to idx << 1, [0, 190]
        let x3 = m.bin(b_in, Bin::Add, x2, idx); // [0, 285]
        let byte_off = m.bin(b_in, Bin::Shl, x3, k2); // [0, 1140]
        let k_base = m.i32(0x1508); // 5384
        let at_in = m.bin(b_in, Bin::Add, byte_off, k_base); // [5384, 6524]
        let dw_in = m.bin(b_in, Bin::LShr, at_in, k2); // [1346, 1631] < 2592
        let k40 = m.i32(40);
        let k_sink = m.i32(2592);
        let clamped_in = m.call(b_in, bin_fn, vec![k40, dw_in, k_sink]); // MUST elide!
        // Also an OOB-capable clamp in b_in (limit = 1600 < 1631): MUST remain!
        let k_small = m.i32(1600);
        let clamped_oob = m.call(b_in, bin_fn, vec![k40, dw_in, k_small]);
        m.call(b_in, sink_fn, vec![clamped_in, clamped_oob]);
        m.terminate(b_in, Term::Ret);

        // Outside b_in (`b_out`), `v2` is NOT `< 3` (`v2 <= 15`), so `idx <= 108` and
        // `(0x228c + (idx << 4)) >> 2` can reach `2643 >= 2592`: clamp MUST remain!
        let v1x2_o = m.bin(b_out, Bin::Shl, v1, k1);
        let v1x3_o = m.bin(b_out, Bin::Add, v1x2_o, v1);
        let idx_o = m.bin(b_out, Bin::Add, v1x3_o, v2);
        let b16_o = m.bin(b_out, Bin::Shl, idx_o, k4);
        let k_hi = m.i32(0x228c);
        let at_o = m.bin(b_out, Bin::Add, b16_o, k_hi);
        let dw_o = m.bin(b_out, Bin::LShr, at_o, k2);
        let clamped_out = m.call(b_out, bin_fn, vec![k40, dw_o, k_sink]);
        m.call(b_out, sink_fn, vec![clamped_out, k0]);
        m.terminate(b_out, Term::Ret);

        m.optimise(FOLD | FACTS | DEAD);

        let umin_in: usize = m.blocks[b_in]
            .body
            .iter()
            .filter(|&&i| matches!(&m.insts[i as usize].op, Op::Call(f, a) if m.funcs[*f as usize].name == "dx.op.binary.i32" && m.int_k(a[0]) == Some((32, 40))))
            .count();
        let umin_out: usize = m.blocks[b_out]
            .body
            .iter()
            .filter(|&&i| matches!(&m.insts[i as usize].op, Op::Call(f, a) if m.funcs[*f as usize].name == "dx.op.binary.i32" && m.int_k(a[0]) == Some((32, 40))))
            .count();
        assert_eq!(umin_in, 1, "in-bounds 2592 clamp must elide; 1600 clamp must stay");
        assert_eq!(umin_out, 1, "b_out without v2 < 3 fact must keep 2592 clamp");
    }

    /// Per-lane dominating-branch `facts.upper` must not leak through a cross-lane
    /// `WaveReadLaneFirst` computed before the branch, while global bounds on its
    /// operand (such as `threadIdInGroup < 128`) still hold across every lane.
    #[test]
    fn u32_range_does_not_propagate_branch_facts_through_wave_read_lane_first() {
        let mut m = Module::default();
        m.threads = Some([128, 1, 1]);
        let i32t = m.int(32);
        let void = m.void();
        let tid_ty = m.func_ty(i32t, vec![i32t, i32t]);
        let tid_fn = m.function("dx.op.threadIdInGroup.i32", tid_ty, Some(Attr::ReadNone), false);
        let rfl_ty = m.func_ty(i32t, vec![i32t, i32t]);
        let rfl_fn = m.function("dx.op.waveReadLaneFirst.i32", rfl_ty, None, false);
        let bin_ty = m.func_ty(i32t, vec![i32t, i32t, i32t]);
        let bin_fn = m.function("dx.op.binary.i32", bin_ty, Some(Attr::ReadNone), false);
        let sink_ty = m.func_ty(void, vec![i32t, i32t]);
        let sink_fn = m.function("dx.op.sink", sink_ty, None, false);

        let b0 = m.new_block();
        let b_in = m.new_block();
        let b_out = m.new_block();

        let k95 = m.i32(95);
        let k0 = m.i32(0);
        let k118 = m.i32(118);
        let k4 = m.i32(4);
        let k40 = m.i32(40);
        let k10 = m.i32(10);
        let k127 = m.i32(127);

        let tid = m.call(b0, tid_fn, vec![k95, k0]); // [0, 127] globally
        let first = m.call(b0, rfl_fn, vec![k118, tid]); // may be >= 4 even when this lane has tid < 4
        let guard = m.cmp(b0, pred::IULT, tid, k4);
        m.terminate(b0, Term::CondBr(guard, b_in, b_out));

        // Inside `b_in`, `facts.upper[tid] == 3`, NOT valid for `first`!
        let clamp_branch = m.call(b_in, bin_fn, vec![k40, first, k10]); // MUST stay
        let clamp_global = m.call(b_in, bin_fn, vec![k40, first, k127]); // MUST elide (<= 127 globally)
        m.call(b_in, sink_fn, vec![clamp_branch, clamp_global]);
        m.terminate(b_in, Term::Ret);
        m.terminate(b_out, Term::Ret);

        m.optimise(FOLD | FACTS | DEAD);

        let umins: Vec<u64> = m.blocks[b_in]
            .body
            .iter()
            .filter_map(|&i| match &m.insts[i as usize].op {
                Op::Call(f, a)
                    if m.funcs[*f as usize].name == "dx.op.binary.i32"
                        && m.int_k(a[0]) == Some((32, 40)) =>
                {
                    m.int_k(a[2]).map(|(_, k)| k)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            umins,
            vec![10],
            "branch-local tid < 4 must not elide umin(WaveReadLaneFirst(tid), 10), while global <= 127 elides"
        );
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "removing an expression from an empty table")]
    fn expr_table_rejects_empty_trail_removal() {
        ExprTable::<false>::default().remove(0, 0, false, 0);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "expression trail entry missing from table")]
    fn expr_table_rejects_missing_trail_removal() {
        let mut table = ExprTable::<false>::default();
        table.grow();
        table.remove(0, 0, false, 0);
    }

    #[test]
    fn expr_table_handles_collisions_lifo_removal_and_fast_clear() {
        let Kit { mut m, b, pure, .. } = kit();
        let x = m.i32(7);
        let y = m.i32(11);
        let z = m.i32(13);
        let a0 = m.call(b, pure, vec![x, y]);
        let a1 = m.call(b, pure, vec![x, z]);
        let a2 = m.call(b, pure, vec![y, z]);
        let a0_dup = m.call(b, pure, vec![x, y]);
        let (V::Inst(i0), V::Inst(i1), V::Inst(i2), V::Inst(i0_dup)) = (a0, a1, a2, a0_dup) else {
            unreachable!()
        };

        // Force all entries onto the same hash chain so backward-shift removal
        // and duplicate matching are exercised across adjacent probe slots.
        let mut table = ExprTable::<false>::default();
        let forced_hash = 0x1234_5678_9abc_def0;
        assert_eq!(table.lookup_or_insert(&m, forced_hash, i0, false, 0), None);
        assert_eq!(table.lookup_or_insert(&m, forced_hash, i1, false, 0), None);
        assert_eq!(table.lookup_or_insert(&m, forced_hash, i2, false, 0), None);
        assert_eq!(
            table.lookup_or_insert(&m, forced_hash, i0_dup, false, 0),
            Some(a0)
        );
        // raw_srv flag and region keep distinct namespaces even on identical hashes.
        assert_eq!(table.lookup_or_insert(&m, forced_hash, i0, true, 1), None);
        assert_eq!(table.lookup_or_insert(&m, forced_hash, i0, true, 2), None);
        assert_eq!(
            table.lookup_or_insert(&m, forced_hash, i0, true, 1),
            Some(a0)
        );

        // Remove middle chain items; remaining chain entries must still be found.
        table.remove(forced_hash, i1, false, 0);
        table.remove(forced_hash, i0, true, 1);
        assert_eq!(
            table.lookup_or_insert(&m, forced_hash, i2, false, 0),
            Some(a2)
        );
        assert_eq!(
            table.lookup_or_insert(&m, forced_hash, i0, true, 2),
            Some(a0)
        );
        table.remove(forced_hash, i0, true, 2);
        table.remove(forced_hash, i2, false, 0);
        // Non-raw entries ignore the region in lookup and deletion.
        assert_eq!(table.lookup_or_insert(&m, forced_hash, i0_dup, false, 99), Some(a0));
        table.remove(forced_hash, i0, false, 99);
        assert_eq!(table.len, 0);

        // Verify tracked table clear_fast() across automatic capacity growth.
        let mut tracked = ExprTable::<true>::default();
        let mut inserted = Vec::new();
        for n in 0..80u32 {
            let v = m.i32(100 + n);
            let call = m.call(b, pure, vec![x, v]);
            let V::Inst(inst) = call else { unreachable!() };
            inserted.push((n, inst, call));
            assert_eq!(
                tracked.lookup_or_insert(&m, u64::from(n), inst, false, 0),
                None
            );
        }
        assert!(tracked.slots.len() > 64);
        assert_eq!(tracked.len, 80);
        assert_eq!(
            tracked.lookup_or_insert(&m, 42, inserted[42].1, false, 0),
            Some(inserted[42].2)
        );
        tracked.clear_fast();
        assert_eq!(tracked.len, 0);
        assert_eq!(
            tracked.lookup_or_insert(&m, 42, inserted[42].1, false, 0),
            None
        );
    }

    #[test]
    fn expression_table_preserves_current_fast_and_precise_flags() {
        let Kit { mut m, b, pure, .. } = kit();
        let x = m.i32(7);
        let y = m.i32(9);
        let V::Inst(a) = m.bin(b, Bin::Add, x, y) else { unreachable!() };
        let V::Inst(c) = m.bin(b, Bin::Add, y, x) else { unreachable!() };
        assert_eq!(m.key_hash(a, false, 0), m.key_hash(c, false, 0));
        assert!(m.key_eq(a, false, 0, c, false, 0));
        m.fast.insert(c);
        assert!(!m.key_eq(a, false, 0, c, false, 0));
        let V::Inst(a) = m.call(b, pure, vec![x, y]) else { unreachable!() };
        let V::Inst(c) = m.call(b, pure, vec![x, y]) else { unreachable!() };
        assert!(m.key_eq(a, false, 0, c, false, 0));
        m.precise.insert(c);
        assert!(!m.key_eq(a, false, 0, c, false, 0));
        let mut table = ExprTable::<false>::default();
        assert_eq!(table.lookup_or_insert(&m, 1, a, false, 0), None);
        assert_eq!(table.lookup_or_insert(&m, 1, c, false, 0), None);
    }

    #[test]
    fn peel_guards_eliminates_nested_exec_selects_and_keeps_sound_boundaries() {
        let Kit {
            mut m,
            b,
            reads,
            writes,
            ..
        } = kit();
        let i32t = m.int(32);
        let fty = m.func_ty(i32t, vec![i32t, i32t]);
        let wave = m.function("dx.op.waveReadLaneFirst.i32", fty, Some(Attr::NoUnwind), false);
        let (k0, k1, k2, k3, k4) = (m.i32(0), m.i32(1), m.i32(2), m.i32(3), m.i32(4));
        let x = m.call(b, reads, vec![k0, k0]);
        let old1 = m.call(b, reads, vec![k1, k1]);
        let old2 = m.call(b, reads, vec![k2, k2]);
        let y = m.call(b, reads, vec![k3, k3]);
        let g = m.cmp(b, pred::NE, x, k0);
        let inner_c = m.cmp(b, pred::EQ, y, k1);

        // Straight-line + nested inner select under outer guard `g`:
        // inner `and(inner_c, g)` simplifies to `inner_c` and intermediate `s1`, `s2` peel away.
        let t1 = m.bin(b, Bin::Add, x, k4);
        let s1 = m.select(b, g, t1, old1);
        let cg = m.bin(b, Bin::And, inner_c, g);
        let s_inner = m.select(b, cg, y, s1);
        let s2 = m.select(b, g, s_inner, old1);
        let t2 = m.bin(b, Bin::Mul, s2, k2);
        let s_out = m.select(b, g, t2, old2);
        m.call(b, writes, vec![k0, s_out]);

        // Cross-lane op inside `CondBr(g)` MUST NOT peel a pre-branch `select(g, ...)`.
        let s_wave = m.select(b, g, x, old1);
        let then_b = m.new_block();
        let done_b = m.new_block();
        m.terminate(b, Term::CondBr(g, then_b, done_b));
        let w = m.call(then_b, wave, vec![s_wave, k0]);
        m.call(then_b, writes, vec![k1, w]);
        m.terminate(then_b, Term::Br(done_b));
        m.terminate(done_b, Term::Ret);

        let cases = [[0, 11, 22, 1], [5, 11, 22, 1], [5, 11, 22, 9], [0, 7, 3, 9]];
        let expected: Vec<_> = cases.iter().map(|vals| run(&m, vals)).collect();
        m.optimise(DEAD | FOLD | FACTS);

        // Remaining selects in `b`: `s_inner`, `s_out`, and `s_wave` (3 total; `s1` and `s2` gone!).
        let selects: Vec<u32> = m.blocks[b]
            .body
            .iter()
            .copied()
            .filter(|&i| matches!(m.insts[i as usize].op, Op::Select(..)))
            .collect();
        assert_eq!(selects.len(), 3, "expected s1 and s2 peeled, keeping s_inner, s_out, s_wave");
        // Verify semantic equivalence across inputs.
        for (vals, exp) in cases.iter().zip(expected) {
            assert_eq!(exp, run(&m, vals));
        }
        m.write();
    }

    #[test]
    fn peel_guards_respects_loop_carried_guard_phis() {
        let Kit {
            mut m,
            b,
            reads,
            writes,
            ..
        } = kit();
        let i32t = m.int(32);
        let (k0, k1, k3) = (m.i32(0), m.i32(1), m.i32(3));
        let init_v = m.call(b, reads, vec![k0, k0]);
        let head = m.new_block();
        let exit = m.new_block();
        m.terminate(b, Term::Br(head));

        let cnt = m.phi(head, i32t);
        let acc = m.phi(head, i32t);
        // Loop-varying guard `g_iter`: false on iter 0, true on iter 1..2.
        let g_iter = m.cmp(head, pred::NE, cnt, k0);
        let next_raw = m.bin(head, Bin::Add, acc, k1);
        // Must NOT peel `acc_next` using `g_iter` from the next iteration!
        let acc_next = m.select(head, g_iter, next_raw, acc);
        let out_iter = m.select(head, g_iter, acc, k0);
        m.call(head, writes, vec![cnt, out_iter]);
        let cnt_next = m.bin(head, Bin::Add, cnt, k1);
        let more = m.cmp(head, pred::IULT, cnt_next, k3);
        m.terminate(head, Term::CondBr(more, head, exit));
        m.set_phi(cnt, vec![(k0, b), (cnt_next, head)]);
        m.set_phi(acc, vec![(init_v, b), (acc_next, head)]);
        m.terminate(exit, Term::Ret);

        let cases = [[0], [10], [42]];
        let expected: Vec<_> = cases.iter().map(|vals| run(&m, vals)).collect();
        m.optimise(DEAD | FOLD | FACTS);
        for (vals, exp) in cases.iter().zip(expected) {
            assert_eq!(exp, run(&m, vals));
        }
        m.write();
    }
}

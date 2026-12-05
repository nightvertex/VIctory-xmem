//! Control-flow structurisation (decision 0003): the program as one lane
//! runs it, without EXEC.
//!
//! Lane masks (EXEC, compare and carry results, the SGPRs they are saved
//! in) become per-lane booleans ([`Bools`]). A branch on a wave-wide test of
//! a mask (`s_cbranch_execz`, `vccz`, SCC of a mask operation) becomes a
//! branch on the lane's own bit: compiled code only skips work that lanes
//! outside the mask would not change, or tests a value that is the same in
//! every lane, so either way each lane can decide alone. A path-sensitive
//! pass then proves, for each vector instruction, that EXEC holds in every
//! lane that reaches it; what it cannot prove stays as the instruction's
//! guard, a per-lane `if` around it.
//!
//! The control-flow graph keeps its shape and must be reducible (DXIL's
//! only requirement). Helper lanes of a pixel shader count as live: on PC
//! their side effects are dropped too, and what they compute is only read
//! through derivatives.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

use crate::ShaderError;
use crate::gfx10::{Fields, NULL, Operand};
use crate::ir::{EXEC, Exit, Inst, Program, Reg, VCC, Value};

/// A per-lane boolean: a node of [`Bools`]. Equal functions are equal nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Bool(u32);

impl Bool {
    pub(crate) const FALSE: Bool = Bool(0);
    pub(crate) const TRUE: Bool = Bool(1);
}

/// What a variable of [`Bools`] stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Atom {
    /// The lane's bit of the compare or carry result in this VALU-written
    /// value, before EXEC masking.
    Lane(Value),
    /// An SCC value, the same in every lane.
    Uniform(Value),
    /// A lane mask joined at a block entry, by its low dword's phi.
    Phi(Value),
    /// `s_wqm` result: some lane of the quad is in the source mask.
    Quad(Value),
    /// A mask the pass cannot see into (loaded, built from scalars, an
    /// EXEC write it does not follow): the lane's bit of the register pair
    /// `(low, high)` (both equal in wave32).
    Opaque(Value, Value),
    /// A constant mask other than all lanes or none.
    Constant(u64),
}

/// Something known about an atom, for [`Bools::sat_with`]: true of every lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Fact {
    /// The atom holds exactly where this condition does.
    Equals(Bool),
    /// Where the atom holds, at least one of these does (where it doesn't,
    /// nothing is known). Empty: the atom never holds.
    WithinAny(Vec<Bool>),
}

/// Reduced ordered binary decision diagrams over [`Atom`]s.
#[derive(Debug, Clone)]
pub struct Bools {
    /// (variable, low, high); nodes 0 and 1 are the constants.
    nodes: Vec<(u32, Bool, Bool)>,
    unique: Map<(u32, Bool, Bool), Bool>,
    memo: Map<(Bool, Bool, Bool), Bool>,
    atoms: Vec<Atom>,
    /// Reverse-postorder index of the block that defines each atom.
    born: Vec<usize>,
    ids: Map<Atom, u32>,
    gc_at: usize,
    overflow: bool,
}

/// The tables below have small integer keys; SipHash dominated run time.
type Map<K, V> = HashMap<K, V, BuildHasherDefault<Fx>>;
type Set<T> = HashSet<T, BuildHasherDefault<Fx>>;

/// FxHash's multiply-rotate step.
#[derive(Default)]
struct Fx(u64);

impl Hasher for Fx {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(u64::from(b));
        }
    }

    fn write_u32(&mut self, n: u32) {
        self.write_u64(u64::from(n));
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

const TERMINAL: u32 = u32::MAX;
const MAX_NODES: usize = 1 << 21;
/// Case splits [`Bools::meet`] makes before it gives up.
const MAX_MEET: usize = 1 << 16;
/// Conditions [`Meets`] keeps; past that, they are searched anew.
const MAX_MEETS: usize = 1 << 18;

/// What [`Bools::meet`] found out about one [`Bools`], for its later calls:
/// the conditions no lane satisfies, and the case splits it took to find
/// that out of each.
#[derive(Debug, Default)]
pub(crate) struct Meets {
    none: Map<Box<[u32]>, usize>,
}

impl Bools {
    fn new() -> Self {
        Bools {
            nodes: vec![
                (TERMINAL, Bool::FALSE, Bool::FALSE),
                (TERMINAL, Bool::TRUE, Bool::TRUE),
            ],
            unique: Map::default(),
            memo: Map::default(),
            atoms: Vec::new(),
            born: Vec::new(),
            ids: Map::default(),
            gc_at: MAX_NODES / 2,
            overflow: false,
        }
    }

    /// An empty table with a variable for each atom of `self`, in the reverse
    /// order (later atoms nearer the root) so nested guards share their parent.
    fn reversed(&self) -> Self {
        let mut b = Bools::new();
        b.atoms = self.atoms.iter().rev().copied().collect();
        b.born = self.born.iter().rev().copied().collect();
        b.ids = b
            .atoms
            .iter()
            .enumerate()
            .map(|(v, &a)| (a, v as u32))
            .collect();
        b
    }

    /// A table with the nodes and variables of `self`, without its memo.
    #[cfg(feature = "diagnostics")]
    fn same_nodes(&self) -> Self {
        Bools {
            nodes: self.nodes.clone(),
            unique: self.unique.clone(),
            memo: Map::default(),
            atoms: self.atoms.clone(),
            born: self.born.clone(),
            ids: self.ids.clone(),
            gc_at: self.gc_at,
            overflow: self.overflow,
        }
    }

    /// `x`, a node of `other`, rebuilt in this table's variable order.
    fn import(&mut self, other: &Bools, x: Bool, memo: &mut Map<Bool, Bool>) -> Bool {
        if x == Bool::TRUE || x == Bool::FALSE {
            return x;
        }
        if let Some(&r) = memo.get(&x) {
            return r;
        }
        let (v, lo, hi) = other.nodes[x.0 as usize];
        let lo = self.import(other, lo, memo);
        let hi = self.import(other, hi, memo);
        if self.overflow {
            return Bool::FALSE;
        }
        let var = self.ids[&other.atoms[v as usize]];
        let var = self.mk(var, Bool::FALSE, Bool::TRUE);
        let r = self.ite(var, hi, lo);
        if !self.overflow {
            memo.insert(x, r);
        }
        r
    }

    pub(crate) fn overflowed(&self) -> bool {
        self.overflow
    }

    fn should_gc(&self) -> bool {
        !self.overflow && self.nodes.len() >= self.gc_at
    }

    /// Rebuilds the node table keeping only nodes reachable from `live`,
    /// preserving all atom ids and returning the old-to-new [`Bool`] map.
    fn gc_remap(&mut self, live: &[Bool]) -> Vec<Bool> {
        let len = self.nodes.len();
        let mut keep = vec![false; len];
        keep[0] = true;
        keep[1] = true;
        let mut stack = Vec::with_capacity(live.len());
        for &b in live {
            let idx = b.0 as usize;
            if idx < len && !keep[idx] {
                keep[idx] = true;
                stack.push(idx);
            }
        }
        while let Some(idx) = stack.pop() {
            let (v, lo, hi) = self.nodes[idx];
            if v == TERMINAL {
                continue;
            }
            for child in [lo.0 as usize, hi.0 as usize] {
                if !keep[child] {
                    keep[child] = true;
                    stack.push(child);
                }
            }
        }
        let mut remap = vec![Bool::FALSE; len];
        remap[0] = Bool::FALSE;
        remap[1] = Bool::TRUE;
        let mut new_nodes = Vec::with_capacity(len.min(self.gc_at));
        new_nodes.push(self.nodes[0]);
        new_nodes.push(self.nodes[1]);
        let mut new_unique = Map::default();
        for i in 2..len {
            if !keep[i] {
                continue;
            }
            let (v, lo, hi) = self.nodes[i];
            let lo = remap[lo.0 as usize];
            let hi = remap[hi.0 as usize];
            let nb = Bool(new_nodes.len() as u32);
            new_nodes.push((v, lo, hi));
            new_unique.insert((v, lo, hi), nb);
            remap[i] = nb;
        }
        self.nodes = new_nodes;
        self.unique = new_unique;
        self.memo.clear();
        self.gc_at = if self.nodes.len() >= MAX_NODES * 7 / 8 {
            usize::MAX
        } else {
            (self.nodes.len() * 2)
                .max(MAX_NODES / 4)
                .min(MAX_NODES - 65_536)
        };
        remap
    }

    /// The atom tested at the top of `b` and the results when it is false
    /// and true; `None` for the constants.
    pub fn node(&self, b: Bool) -> Option<(Atom, Bool, Bool)> {
        let (v, lo, hi) = self.nodes[b.0 as usize];
        (v != TERMINAL).then(|| (self.atoms[v as usize], lo, hi))
    }

    /// The atoms `b` depends on, in variable order.
    pub fn support(&self, b: Bool) -> Vec<Atom> {
        let mut vars = self.vars(b);
        vars.sort_unstable();
        vars.into_iter().map(|v| self.atoms[v as usize]).collect()
    }

    fn vars(&self, b: Bool) -> Vec<u32> {
        let mut seen: Map<Bool, ()> = Map::default();
        let mut has: Map<u32, ()> = Map::default();
        let mut vars = Vec::new();
        let mut stack = vec![b];
        while let Some(b) = stack.pop() {
            let (v, lo, hi) = self.nodes[b.0 as usize];
            if v == TERMINAL || seen.insert(b, ()).is_some() {
                continue;
            }
            if has.insert(v, ()).is_none() {
                vars.push(v);
            }
            stack.extend([lo, hi]);
        }
        vars
    }

    fn atom(&mut self, atom: Atom, born: usize) -> Bool {
        let v = *self.ids.entry(atom).or_insert_with(|| {
            self.atoms.push(atom);
            self.born.push(born);
            (self.atoms.len() - 1) as u32
        });
        self.mk(v, Bool::FALSE, Bool::TRUE)
    }

    fn mk(&mut self, v: u32, lo: Bool, hi: Bool) -> Bool {
        if lo == hi {
            return lo;
        }
        if let Some(&b) = self.unique.get(&(v, lo, hi)) {
            return b;
        }
        if self.nodes.len() >= MAX_NODES {
            // The caller fails once it sees `overflow`.
            self.overflow = true;
            return Bool::FALSE;
        }
        let b = Bool(self.nodes.len() as u32);
        self.nodes.push((v, lo, hi));
        self.unique.insert((v, lo, hi), b);
        b
    }

    /// Cofactors of `b` for `v`, which is `b`'s top variable or above it.
    fn split(&self, b: Bool, v: u32) -> (Bool, Bool) {
        match self.nodes[b.0 as usize] {
            (bv, lo, hi) if bv == v => (lo, hi),
            _ => (b, b),
        }
    }

    fn ite(&mut self, f: Bool, g: Bool, h: Bool) -> Bool {
        if self.overflow {
            return Bool::FALSE;
        }
        if f == Bool::TRUE || g == h {
            return g;
        }
        if f == Bool::FALSE {
            return h;
        }
        if (g, h) == (Bool::TRUE, Bool::FALSE) {
            return f;
        }
        if let Some(&r) = self.memo.get(&(f, g, h)) {
            return r;
        }
        let top = |b: Bool| self.nodes[b.0 as usize].0;
        let v = top(f).min(top(g)).min(top(h));
        let ((f0, f1), (g0, g1), (h0, h1)) = (self.split(f, v), self.split(g, v), self.split(h, v));
        let lo = self.ite(f0, g0, h0);
        let hi = self.ite(f1, g1, h1);
        let r = self.mk(v, lo, hi);
        if !self.overflow {
            self.memo.insert((f, g, h), r);
        }
        r
    }

    fn and(&mut self, a: Bool, b: Bool) -> Bool {
        self.ite(a, b, Bool::FALSE)
    }

    fn or(&mut self, a: Bool, b: Bool) -> Bool {
        self.ite(a, Bool::TRUE, b)
    }

    fn not(&mut self, a: Bool) -> Bool {
        self.ite(a, Bool::FALSE, Bool::TRUE)
    }

    fn andn2(&mut self, a: Bool, b: Bool) -> Bool {
        self.ite(b, Bool::FALSE, a)
    }

    fn andn1(&mut self, a: Bool, b: Bool) -> Bool {
        self.ite(a, Bool::FALSE, b)
    }

    fn orn2(&mut self, a: Bool, b: Bool) -> Bool {
        self.ite(b, a, Bool::TRUE)
    }

    fn orn1(&mut self, a: Bool, b: Bool) -> Bool {
        self.ite(a, b, Bool::TRUE)
    }

    fn nand(&mut self, a: Bool, b: Bool) -> Bool {
        let nb = self.not(b);
        self.ite(a, nb, Bool::TRUE)
    }

    fn nor(&mut self, a: Bool, b: Bool) -> Bool {
        let nb = self.not(b);
        self.ite(a, Bool::FALSE, nb)
    }

    fn xor(&mut self, a: Bool, b: Bool) -> Bool {
        let nb = self.not(b);
        self.ite(a, nb, b)
    }

    fn xnor(&mut self, a: Bool, b: Bool) -> Bool {
        let nb = self.not(b);
        self.ite(a, b, nb)
    }

    /// Whether some lane can satisfy every `(b, holds)` of `all` at once:
    /// `b` where `holds`, its negation where not. Yes when the search grows
    /// too large to finish.
    pub fn meet(&self, all: &[(Bool, bool)]) -> bool {
        self.meet_seen(all, &mut Meets::default())
    }

    /// [`Self::meet`], which looks up in `seen` what earlier calls on these
    /// `Bools` found out and adds what it finds. Checks late-variable subsets
    /// first so local contradictions (such as waterfall loop masks) settle
    /// without splitting on an early block-reachability BDD, and falls back to
    /// bounded exact pairwise checks only if the full search exhausts `MAX_MEET`.
    pub(crate) fn meet_seen(&self, all: &[(Bool, bool)], seen: &mut Meets) -> bool {
        let mut terms: Vec<(Bool, bool)> = Vec::with_capacity(all.len());
        for &(b, holds) in all {
            if b == Bool::FALSE || b == Bool::TRUE {
                if (b == Bool::TRUE) != holds {
                    return false;
                }
            } else {
                terms.push((b, holds));
            }
        }
        if terms.is_empty() {
            return true;
        }
        let top = |b: Bool| self.nodes[b.0 as usize].0;
        // If any strictly later-variable subset alone is unsatisfiable, the
        // full conjunction is too. Test from the highest variable cluster
        // down with a modest budget so local contradictions settle before
        // splitting on a deep block-reachability BDD.
        if terms.len() >= 3 {
            let mut late = terms.clone();
            late.sort_unstable_by(|&(a, ha), &(b, hb)| {
                top(b).cmp(&top(a)).then_with(|| (a, ha).cmp(&(b, hb)))
            });
            late.dedup();
            // Collect strictly increasing cut points (excluding the earliest
            // top variable) and test the tightest subsets first.
            let mut cuts: Vec<u32> = late.iter().map(|&(b, _)| top(b)).collect();
            cuts.dedup();
            for &min_keep in &cuts[..cuts.len().saturating_sub(1)] {
                let prefix_len = late.partition_point(|&(b, _)| top(b) >= min_keep);
                if prefix_len >= 2 && !self.meet_within(&late[..prefix_len], 4096, seen) {
                    return false;
                }
            }
        }
        let mut work: Vec<u32> = terms
            .iter()
            .map(|&(b, holds)| b.0 << 1 | u32::from(holds))
            .collect();
        let mut budget = MAX_MEET;
        if !self.meet_in(0, &mut work, &mut budget, seen) {
            return false;
        }
        // Only when the full search ran out of budget: try bounded exact
        // pairwise BDD checks (memoized on both branches) in case two terms
        // share the same early top variable.
        if budget == 0 && terms.len() >= 2 {
            terms.sort_unstable_by(|&(a, ha), &(b, hb)| {
                top(b).cmp(&top(a)).then_with(|| (a, ha).cmp(&(b, hb)))
            });
            terms.dedup();
            for i in 0..terms.len() {
                let (a, ha) = terms[i];
                for &(b, hb) in &terms[i + 1..] {
                    let mut cap = 8192;
                    let unsat = match (ha, hb) {
                        (true, true) => self.disjoint_capped(a, b, &mut cap),
                        (true, false) => self.implies_capped(a, b, &mut cap),
                        (false, true) => self.implies_capped(b, a, &mut cap),
                        (false, false) => self.covers_capped(a, b, &mut cap),
                    };
                    if unsat {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Exact O(|BDD|) satisfiability: whether `(root == want)` holds for some
    /// lane when every `(atom, val)` in `fixed` is held to `val`. Unlike
    /// [`Self::meet_seen`] (a tree search that gives up at `MAX_MEET` on deep
    /// diagrams with many diamonds, answering "maybe"), each node is visited
    /// once. (dakisback2/VIctory-Nvidia-Linux 5485daf7)
    pub fn sat_under_atoms(&self, root: Bool, want: bool, fixed: &HashMap<Atom, bool>) -> bool {
        if root == Bool::FALSE {
            return !want;
        }
        if root == Bool::TRUE {
            return want;
        }
        let mut fixed_vars: Map<u32, bool> = Map::default();
        let mut max_v = 0u32;
        for (&atom, &val) in fixed {
            if let Some(&v) = self.ids.get(&atom) {
                fixed_vars.insert(v, val);
                max_v = max_v.max(v);
            }
        }
        if fixed_vars.is_empty() {
            // Reduced diagram: every non-constant node reaches both constants.
            return true;
        }
        fn go(
            bools: &Bools,
            b: Bool,
            want: bool,
            fixed_vars: &Map<u32, bool>,
            max_v: u32,
            memo: &mut Map<Bool, bool>,
        ) -> bool {
            if b == Bool::FALSE {
                return !want;
            }
            if b == Bool::TRUE {
                return want;
            }
            let (v, lo, hi) = bools.nodes[b.0 as usize];
            if v > max_v {
                // No fixed variable below (variables grow toward the leaves).
                return true;
            }
            if let Some(&r) = memo.get(&b) {
                return r;
            }
            let r = if let Some(&val) = fixed_vars.get(&v) {
                go(bools, if val { hi } else { lo }, want, fixed_vars, max_v, memo)
            } else {
                go(bools, lo, want, fixed_vars, max_v, memo)
                    || go(bools, hi, want, fixed_vars, max_v, memo)
            };
            memo.insert(b, r);
            r
        }
        let mut memo = Map::default();
        go(self, root, want, &fixed_vars, max_v, &mut memo)
    }

    /// Exact O(|BDD|): whether every lane satisfying `b` has `atom ==
    /// expected` (vacuously for `b == FALSE`). (5485daf7)
    pub fn implies_atom(&self, b: Bool, atom: Atom, expected: bool) -> bool {
        if b == Bool::FALSE {
            return true;
        }
        if b == Bool::TRUE {
            return false;
        }
        let Some(&target_v) = self.ids.get(&atom) else {
            return false;
        };
        fn sat_forbidden(
            bools: &Bools,
            b: Bool,
            target_v: u32,
            forbid_val: bool,
            memo: &mut Map<Bool, bool>,
        ) -> bool {
            if b == Bool::FALSE {
                return false;
            }
            if b == Bool::TRUE {
                return true;
            }
            let (v, lo, hi) = bools.nodes[b.0 as usize];
            if v > target_v {
                return true;
            }
            if v == target_v {
                return (if forbid_val { hi } else { lo }) != Bool::FALSE;
            }
            if let Some(&r) = memo.get(&b) {
                return r;
            }
            let r = sat_forbidden(bools, lo, target_v, forbid_val, memo)
                || sat_forbidden(bools, hi, target_v, forbid_val, memo);
            memo.insert(b, r);
            r
        }
        let mut memo = Map::default();
        !sat_forbidden(self, b, target_v, !expected, &mut memo)
    }

    /// [`Self::meet_seen`] with `budget` case splits.
    fn meet_within(&self, all: &[(Bool, bool)], mut budget: usize, seen: &mut Meets) -> bool {
        let mut work = all
            .iter()
            .map(|&(b, holds)| b.0 << 1 | u32::from(holds))
            .collect();
        self.meet_in(0, &mut work, &mut budget, seen)
    }

    /// The search of [`Self::meet`] for the conditions `work[at..]` (a node
    /// doubled, plus one where it must hold), which it takes off `work`.
    ///
    /// The search is a case split on the top variable, and the cofactors of
    /// a few large functions come down to the same conditions over and over
    /// (a block's reach under a mask and under its negation share most of
    /// their nodes), so splitting each anew is exponential where the
    /// distinct conditions are few. `seen` keeps the conditions that no lane
    /// satisfies with the case splits it took to find that out: meeting
    /// them again takes those splits off the budget at once. A search
    /// therefore gives up exactly where one that split everything anew
    /// would (nothing below such conditions ends it early, so it either
    /// makes all those splits or runs out among them), and gives the same
    /// answer.
    fn meet_in(
        &self,
        at: usize,
        work: &mut Vec<u32>,
        budget: &mut usize,
        seen: &mut Meets,
    ) -> bool {
        // Constants either fail or say nothing.
        let mut kept = at;
        for i in at..work.len() {
            let (b, holds) = (work[i] >> 1, work[i] & 1 != 0);
            if b > Bool::TRUE.0 {
                work[kept] = work[i];
                kept += 1;
            } else if (b == Bool::TRUE.0) != holds {
                work.truncate(at);
                return false;
            }
        }
        work.truncate(kept);
        if kept == at || *budget == 0 {
            work.truncate(at);
            return true;
        }
        // As a set: neither order nor repeats change the search.
        work[at..].sort_unstable();
        let mut end = at + 1;
        for i in at + 1..kept {
            if work[i] != work[end - 1] {
                work[end] = work[i];
                end += 1;
            }
        }
        work.truncate(end);
        if let Some(&splits) = seen.none.get(&work[at..]) {
            let within = splits <= *budget;
            *budget = budget.saturating_sub(splits);
            work.truncate(at);
            return !within;
        }
        let before = *budget;
        *budget -= 1;
        let top = |code: u32| self.nodes[(code >> 1) as usize].0;
        let v = work[at..].iter().map(|&c| top(c)).min().expect("not empty");
        let mut found = false;
        for value in [false, true] {
            for i in at..end {
                let (lo, hi) = self.split(Bool(work[i] >> 1), v);
                work.push((if value { hi } else { lo }).0 << 1 | work[i] & 1);
            }
            if self.meet_in(end, work, budget, seen) {
                found = true;
                break;
            }
        }
        if !found && seen.none.len() < MAX_MEETS {
            seen.none.insert(work[at..end].into(), before - *budget);
        }
        work.truncate(at);
        found
    }

    /// Whether `a => b` for every variable assignment, allocating no nodes.
    fn implies(&self, a: Bool, b: Bool) -> bool {
        self.implies_in(a, b, &mut Map::default())
    }

    fn implies_in(&self, a: Bool, b: Bool, memo: &mut Map<(Bool, Bool), bool>) -> bool {
        if a == Bool::FALSE || b == Bool::TRUE || a == b {
            return true;
        }
        if a == Bool::TRUE || b == Bool::FALSE {
            return false;
        }
        if let Some(&r) = memo.get(&(a, b)) {
            return r;
        }
        let v = self.nodes[a.0 as usize].0.min(self.nodes[b.0 as usize].0);
        let (a0, a1) = self.split(a, v);
        let (b0, b1) = self.split(b, v);
        let r = self.implies_in(a0, b0, memo) && self.implies_in(a1, b1, memo);
        memo.insert((a, b), r);
        r
    }

    /// Whether `a & b == FALSE` (equivalently `a => !b`), allocating no nodes.
    fn disjoint(&self, a: Bool, b: Bool) -> bool {
        self.disjoint_in(a, b, &mut Map::default())
    }

    fn disjoint_in(&self, a: Bool, b: Bool, memo: &mut Map<(Bool, Bool), bool>) -> bool {
        if a == Bool::FALSE || b == Bool::FALSE {
            return true;
        }
        if a == Bool::TRUE || b == Bool::TRUE || a == b {
            return false;
        }
        let key = if a.0 <= b.0 { (a, b) } else { (b, a) };
        if let Some(&r) = memo.get(&key) {
            return r;
        }
        let v = self.nodes[a.0 as usize].0.min(self.nodes[b.0 as usize].0);
        let (a0, a1) = self.split(a, v);
        let (b0, b1) = self.split(b, v);
        let r = self.disjoint_in(a0, b0, memo) && self.disjoint_in(a1, b1, memo);
        memo.insert(key, r);
        r
    }

    /// Whether `a => b` for every variable assignment, bounded to `cap` visits.
    fn implies_capped(&self, a: Bool, b: Bool, cap: &mut usize) -> bool {
        self.implies_capped_in(a, b, cap, &mut Map::default())
    }

    fn implies_capped_in(
        &self,
        a: Bool,
        b: Bool,
        cap: &mut usize,
        memo: &mut Map<(Bool, Bool), bool>,
    ) -> bool {
        if a == Bool::FALSE || b == Bool::TRUE || a == b {
            return true;
        }
        if a == Bool::TRUE || b == Bool::FALSE || *cap == 0 {
            return false;
        }
        if let Some(&r) = memo.get(&(a, b)) {
            return r;
        }
        *cap -= 1;
        let v = self.nodes[a.0 as usize].0.min(self.nodes[b.0 as usize].0);
        let (a0, a1) = self.split(a, v);
        let (b0, b1) = self.split(b, v);
        let r =
            self.implies_capped_in(a0, b0, cap, memo) && self.implies_capped_in(a1, b1, cap, memo);
        memo.insert((a, b), r);
        r
    }

    /// Whether some lane can satisfy every `(b, holds)` of `terms` (`b` where
    /// `holds`, its negation where not) given `facts`, which must be true of
    /// every lane. `Some(false)`: no lane can (a proof, as far as the facts
    /// are true); `Some(true)`: the facts don't rule it out; `None` when
    /// `budget` case splits did not settle it. Never a guess either way.
    pub(crate) fn sat_with(
        &self,
        terms: &[(Bool, bool)],
        facts: &HashMap<Atom, Fact>,
        budget: usize,
    ) -> Option<bool> {
        let mut by_var: Map<u32, &Fact> = Map::default();
        for (atom, fact) in facts {
            // An atom no condition was ever built on can't occur in `terms`.
            if let Some(&v) = self.ids.get(atom) {
                by_var.insert(v, fact);
            }
        }
        let mut left = budget;
        self.sat_with_in(terms.to_vec(), &by_var, &mut Map::default(), &mut left)
    }

    /// [`Self::sat_with`]'s search: case splits on the smallest top variable
    /// of the open terms; splitting an atom with a fact adds what the fact
    /// says for that value (an equality's condition with the same value; one
    /// branch per disjunct of an implication when it holds). `assign` holds
    /// the splits taken; terms are followed down through assigned variables
    /// lazily, so no node is built (`&self`).
    fn sat_with_in(
        &self,
        terms: Vec<(Bool, bool)>,
        facts: &Map<u32, &Fact>,
        assign: &mut Map<u32, bool>,
        left: &mut usize,
    ) -> Option<bool> {
        let mut open = Vec::with_capacity(terms.len());
        for (mut b, holds) in terms {
            loop {
                let (v, lo, hi) = self.nodes[b.0 as usize];
                match (v != TERMINAL).then(|| assign.get(&v)).flatten() {
                    Some(&x) => b = if x { hi } else { lo },
                    None => break,
                }
            }
            if b == Bool::TRUE || b == Bool::FALSE {
                if (b == Bool::TRUE) != holds {
                    return Some(false);
                }
                continue;
            }
            open.push((b, holds));
        }
        let Some(v) = open.iter().map(|&(b, _)| self.nodes[b.0 as usize].0).min() else {
            return Some(true);
        };
        if *left == 0 {
            return None;
        }
        *left -= 1;
        let mut undecided = false;
        for x in [false, true] {
            // What the fact on `v` adds when `v` is `x`: alternatives, each a
            // term to add (`None`: nothing to add).
            let alternatives: Vec<Option<(Bool, bool)>> = match facts.get(&v) {
                Some(Fact::Equals(m)) => vec![Some((*m, x))],
                Some(Fact::WithinAny(es)) if x => es.iter().map(|&e| Some((e, true))).collect(),
                _ => vec![None],
            };
            assign.insert(v, x);
            for add in alternatives {
                let mut next = open.clone();
                next.extend(add);
                let r = self.sat_with_in(next, facts, assign, left);
                match r {
                    Some(true) => {
                        assign.remove(&v);
                        return Some(true);
                    }
                    Some(false) => {}
                    None => undecided = true,
                }
            }
            assign.remove(&v);
        }
        if undecided { None } else { Some(false) }
    }

    /// Whether `a & b == FALSE`, bounded to `cap` visits.
    fn disjoint_capped(&self, a: Bool, b: Bool, cap: &mut usize) -> bool {
        self.disjoint_capped_in(a, b, cap, &mut Map::default())
    }

    fn disjoint_capped_in(
        &self,
        a: Bool,
        b: Bool,
        cap: &mut usize,
        memo: &mut Map<(Bool, Bool), bool>,
    ) -> bool {
        if a == Bool::FALSE || b == Bool::FALSE {
            return true;
        }
        if a == Bool::TRUE || b == Bool::TRUE || a == b || *cap == 0 {
            return false;
        }
        let key = if a.0 <= b.0 { (a, b) } else { (b, a) };
        if let Some(&r) = memo.get(&key) {
            return r;
        }
        *cap -= 1;
        let v = self.nodes[a.0 as usize].0.min(self.nodes[b.0 as usize].0);
        let (a0, a1) = self.split(a, v);
        let (b0, b1) = self.split(b, v);
        let r = self.disjoint_capped_in(a0, b0, cap, memo)
            && self.disjoint_capped_in(a1, b1, cap, memo);
        memo.insert(key, r);
        r
    }

    /// Whether `a | b == TRUE` (equivalently `!a & !b == FALSE`), bounded to `cap` visits.
    fn covers_capped(&self, a: Bool, b: Bool, cap: &mut usize) -> bool {
        self.covers_capped_in(a, b, cap, &mut Map::default())
    }

    fn covers_capped_in(
        &self,
        a: Bool,
        b: Bool,
        cap: &mut usize,
        memo: &mut Map<(Bool, Bool), bool>,
    ) -> bool {
        if a == Bool::TRUE || b == Bool::TRUE {
            return true;
        }
        if a == Bool::FALSE || b == Bool::FALSE || a == b || *cap == 0 {
            return false;
        }
        let key = if a.0 <= b.0 { (a, b) } else { (b, a) };
        if let Some(&r) = memo.get(&key) {
            return r;
        }
        *cap -= 1;
        let v = self.nodes[a.0 as usize].0.min(self.nodes[b.0 as usize].0);
        let (a0, a1) = self.split(a, v);
        let (b0, b1) = self.split(b, v);
        let r =
            self.covers_capped_in(a0, b0, cap, memo) && self.covers_capped_in(a1, b1, cap, memo);
        memo.insert(key, r);
        r
    }

    /// Whether some satisfying assignment of `known` sets variable `v` to `val`.
    fn can_be(&self, known: Bool, v: u32, val: bool) -> bool {
        self.can_be_in(known, v, val, &mut Map::default())
    }

    fn can_be_in(&self, node: Bool, v: u32, val: bool, seen: &mut Map<Bool, ()>) -> bool {
        if node == Bool::FALSE {
            return false;
        }
        if node == Bool::TRUE {
            return true;
        }
        let (nv, lo, hi) = self.nodes[node.0 as usize];
        if nv > v {
            return true;
        }
        if nv == v {
            return (if val { hi } else { lo }) != Bool::FALSE;
        }
        if seen.insert(node, ()).is_some() {
            return false;
        }
        self.can_be_in(lo, v, val, seen) || self.can_be_in(hi, v, val, seen)
    }

    /// `b` with every atom born at reverse-postorder index `from` or later
    /// existentially quantified: what still holds once those are redefined.
    fn forget(&mut self, b: Bool, from: usize, memo: &mut Map<Bool, Bool>) -> Bool {
        if self.overflow {
            return Bool::FALSE;
        }
        let (v, lo, hi) = self.nodes[b.0 as usize];
        if v == TERMINAL {
            return b;
        }
        if let Some(&r) = memo.get(&b) {
            return r;
        }
        let lo = self.forget(lo, from, memo);
        let hi = self.forget(hi, from, memo);
        let r = if self.born[v as usize] >= from {
            self.or(lo, hi)
        } else {
            self.mk(v, lo, hi)
        };
        if !self.overflow {
            memo.insert(b, r);
        }
        r
    }

    fn restrict_many(
        &mut self,
        b: Bool,
        assign: &Map<u32, bool>,
        max_var: u32,
        memo: &mut Map<Bool, Bool>,
    ) -> Bool {
        if self.overflow {
            return Bool::FALSE;
        }
        let (bv, lo, hi) = self.nodes[b.0 as usize];
        if bv == TERMINAL || bv > max_var {
            return b;
        }
        if let Some(&r) = memo.get(&b) {
            return r;
        }
        let r = if let Some(&value) = assign.get(&bv) {
            let branch = if value { hi } else { lo };
            self.restrict_many(branch, assign, max_var, memo)
        } else {
            let l = self.restrict_many(lo, assign, max_var, memo);
            let h = self.restrict_many(hi, assign, max_var, memo);
            self.mk(bv, l, h)
        };
        if !self.overflow {
            memo.insert(b, r);
        }
        r
    }

    fn alone(&mut self, b: Bool) -> Bool {
        let mut assign = Map::default();
        let mut max_var = 0;
        for v in self.vars(b) {
            if matches!(self.atoms[v as usize], Atom::Quad(_)) {
                assign.insert(v, false);
                max_var = max_var.max(v);
            }
        }
        if assign.is_empty() {
            return b;
        }
        self.restrict_many(b, &assign, max_var, &mut Map::default())
    }

    /// `b` simplified under `known`: returns constants immediately when
    /// `known => b` or `known => !b`, otherwise substitutes every atom
    /// forced by `known` in one pass.
    fn given(&mut self, b: Bool, known: Bool) -> Bool {
        if b == Bool::FALSE || b == Bool::TRUE || known == Bool::TRUE {
            return b;
        }
        if self.implies(known, b) {
            return Bool::TRUE;
        }
        if self.disjoint(known, b) {
            return Bool::FALSE;
        }
        let mut assign = Map::default();
        let mut max_var = 0;
        for v in self.vars(b) {
            if !self.can_be(known, v, false) {
                assign.insert(v, true);
                max_var = max_var.max(v);
            } else if !self.can_be(known, v, true) {
                assign.insert(v, false);
                max_var = max_var.max(v);
            }
        }
        if assign.is_empty() {
            return b;
        }
        self.restrict_many(b, &assign, max_var, &mut Map::default())
    }
}

/// Lane booleans of a [`Bools`] rebuilt in reversed variable order (latest atom
/// at the root) for lowering so nested guards share their parent guard node.
pub(crate) struct Reordered {
    b: Bools,
    from: Map<Bool, Bool>,
    #[cfg(feature = "diagnostics")]
    back: Option<(Bools, Map<Bool, Bool>)>,
}

impl Reordered {
    pub(crate) fn new(of: &Bools) -> Self {
        Reordered {
            b: of.reversed(),
            from: Map::default(),
            #[cfg(feature = "diagnostics")]
            back: None,
        }
    }

    pub(crate) fn already(&self, x: Bool) -> Option<Bool> {
        if x == Bool::TRUE || x == Bool::FALSE {
            return Some(x);
        }
        (!self.b.overflowed()).then(|| self.from.get(&x).copied()).flatten()
    }

    pub(crate) fn import(&mut self, of: &Bools, x: Bool) -> Option<Bool> {
        if self.b.overflowed() {
            return None;
        }
        let r = self.b.import(of, x, &mut self.from);
        if self.b.overflowed() {
            return None;
        }
        #[cfg(feature = "diagnostics")]
        {
            let (back, memo) = self
                .back
                .get_or_insert_with(|| (of.same_nodes(), Map::default()));
            let again = back.import(&self.b, r, memo);
            assert!(
                back.overflowed() || again == x,
                "a lane boolean reordered for lowering is another function"
            );
        }
        Some(r)
    }

    pub(crate) fn node(&self, b: Bool) -> Option<(Atom, Bool, Bool)> {
        self.b.node(b)
    }

    pub(crate) fn meet(&self, all: &[(Bool, bool)]) -> bool {
        self.b.meet(all)
    }
}

/// How a lane leaves a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneExit {
    Jump(usize),
    /// To `taken` in lanes where `when` holds. A condition over
    /// [`Atom::Uniform`]s only is a uniform branch.
    Branch {
        when: Bool,
        taken: usize,
        not_taken: usize,
    },
    End,
    Indirect,
}

/// A [`Program`] as one lane runs it: same blocks, per-lane branches.
#[derive(Debug, Clone)]
pub struct Structured {
    pub bools: Bools,
    /// Per block.
    pub exits: Vec<LaneExit>,
    /// Per block and instruction: the condition, beyond reaching it, under
    /// which a lane runs a vector instruction; `None` when reaching it is
    /// enough (lanes outside EXEC then never get there, so a VGPR write
    /// needs no old value). Always `None` for scalar instructions.
    pub guards: Vec<Vec<Option<Bool>>>,
    /// Per block: what holds in every lane that enters it (over forward
    /// edges; a loop header forgets what its loop redefines).
    pub reach: Vec<Bool>,
    /// The lane's bit of each lane-mask value, by its low dword's value.
    pub masks: HashMap<Value, Bool>,
    /// Exact Wave64 pairs for checking masks at their uses.
    paired_masks: Map<Key, Bool>,
    /// Wave64 masks: low dword's value by the high dword's.
    pub highs: HashMap<Value, Value>,
    /// Masks (low dwords) set only in lanes whose EXEC bit is set where
    /// they are written: every such lane reaches the writing block, so a
    /// ballot there gives the mask as data. No split low dword, as in
    /// `masks`.
    pub active: HashSet<Value>,
    /// Incoming lane boolean per predecessor edge (in block predecessor order)
    /// for each [`Atom::Phi`] id.
    pub phi_masks: HashMap<Value, Vec<Bool>>,
    /// Blocks whose closing branch the whole wave takes together ([`structure_wide`]): its
    /// `when` is still the lane's own bit; the wave goes by all of them.
    pub wide: HashSet<usize>,
    pub helped: HashSet<usize>,
    /// Per block closed by a branch on a lane mask: whether the console takes it when some
    /// lane's `when` holds (`true`) or when every lane's does (`false`).
    pub wave_any: Vec<Option<bool>>,
    /// SCC values a mask operation sets when some lane's bit of its result is set, with that
    /// lane bit: as data such an SCC is "some lane of the wave has it".
    pub scc_some: HashMap<Value, Bool>,
    /// Natural loop bodies containing a divergent branch whose region reaches
    /// the loop header (empty if the CFG has an indirect exit).
    pub(crate) div_loops: Vec<Vec<bool>>,
}

impl Structured {
    pub(crate) fn mask_bits(&self, low: Value, high: Option<Value>) -> Option<Bool> {
        match high {
            Some(high) => self.paired_masks.get(&(low, high)),
            None => self.masks.get(&low),
        }
        .copied()
    }
}

/// Builds the per-lane form of `program`.
pub fn structure(program: &Program) -> Result<Structured, ShaderError> {
    structure_wide(program, &HashSet::new())
}

/// [`structure`], with the branches that close the blocks of `wide` kept as the console has
/// them: one decision for the whole wave (`s_cbranch_execz` and `vccz`: taken when no lane's
/// bit is set; `execnz` and `vccnz`: when some lane's is; SCC of a mask operation likewise,
/// [`Structured::wave_any`]), which every lane follows. A lane
/// then learns nothing about its own bit from the way it went, so past such a branch EXEC
/// stays a guard on every vector instruction, as it is on the console. For a console wave
/// run as two host waves, which exchange that decision and can then meet (a group barrier)
/// inside the branch.
pub(crate) fn structure_wide(
    program: &Program,
    wide: &HashSet<usize>,
) -> Result<Structured, ShaderError> {
    let mut l = Lanes::new(program)?;
    let needs_wqm_check = wide.is_empty()
        && program.blocks.iter().flat_map(|b| &b.insts).any(|i| {
            matches!(i.name(), "s_wqm_b32" | "s_wqm_b64")
                && matches!(&i.fields, Fields::Sop { src, .. }
                    if !matches!(src.first(), Some(&Operand::Scalar { code, .. }) if code == EXEC))
        });
    if needs_wqm_check {
        loop {
            let mut execs = l.masks_in_order();
            let cond = l.paths(&mut execs)?;
            let (wrong, new_derived) = l.check_joins(&cond);
            if l.b.overflow {
                return Err(TOO_LARGE);
            }
            let found = if wrong.is_empty() && new_derived.is_empty() {
                l.helped_now()
            } else {
                Vec::new()
            };
            if wrong.is_empty() && new_derived.is_empty() && found.is_empty() {
                let helped: Vec<_> = l.helped.iter().copied().collect();

                l = Lanes::new(program)?;
                l.add_helped(&helped);
                l.whole = !helped.is_empty();

                break;
            }
            l.unresolved.extend(wrong);
            l.derived_phis.extend(new_derived);
            l.add_helped(&found);
            l.reset();
        }
    } else {
        l.set_wide(wide);
    }
    loop {
        let mut execs = l.masks_in_order();
        let mut cond = l.paths(&mut execs)?;
        let (wrong, new_derived) = l.check_joins(&cond);
        if l.b.overflow {
            return Err(TOO_LARGE);
        }
        if wrong.is_empty() && new_derived.is_empty() {
            if l.b.should_gc() {
                l.gc(&mut execs, &mut cond);
            }
            return l.finish(&execs, &cond);
        }
        l.unresolved.extend(wrong);
        l.derived_phis.extend(new_derived);
        l.reset();
    }
}

/// A lane mask by the values of its low and high dword (both the low one in
/// wave32).
type Key = (Value, Value);

/// One 32-bit term in a scalar XOR cancellation tree (`s_xor_b32` / `s_xor_b64`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum HalfTerm {
    Value(Value),
    Const(u32),
}

#[derive(Clone, Copy)]
enum DefLoc {
    None,
    Inst(u32, u32),
    Phi(u32, u32),
}

// Dead blocks may retain stale SSA values. Preserve the original separate
// definition and phi namespaces for these exceptional programs.
enum DefTables {
    Dense(Vec<DefLoc>),
    Sparse {
        defs: Map<Value, (usize, usize)>,
        phis: Map<Value, (usize, usize)>,
    },
}

struct Lanes<'a> {
    p: &'a Program,
    within: Set<Key>,
    order: Vec<usize>,
    /// Reverse-postorder index per block.
    index: Vec<usize>,
    /// Immediate dominator per reachable block (`idom[entry] == entry`, unreachable `usize::MAX`).
    idom: Vec<usize>,
    /// Per block, in predecessor order: (block, over its taken edge).
    incoming: Vec<Vec<(usize, bool)>>,
    /// Direct-indexed definition location (instruction or phi) per SSA `Value`.
    locs: DefTables,
    /// Mask joins found wrong when resolved to a constant: atoms instead.
    unresolved: Set<Value>,
    /// Phi ids whose joins depend on EXEC or VALU results (including along
    /// back edges), carried across resets so their joins stay in `masks`.
    derived_phis: Set<Value>,
    b: Bools,
    /// Masks derived from EXEC and VALU results.
    masks: Map<Key, Bool>,
    /// Other values read as masks: constants, uniform selects, opaque ones.
    other: Map<Key, Bool>,
    /// Pairs read as masks that `mask` does not see: carry-ins, and pairs
    /// joins take over back edges.
    seen: Vec<Key>,
    /// Keys currently being expanded in `mask` (guards split-half recursion).
    visiting: Vec<Key>,
    /// For branches: SCC of a mask operation ("some lane is set") as the
    /// lane's own bit.
    scc_lane: Map<Value, Bool>,
    /// Joins resolved to a constant, to check once all edges are known.
    joins: Vec<Join>,
    /// [`Atom::Phi`] joins created in the current pass, resolved in
    /// `check_joins` and exported in `finish`.
    phi_joins: Vec<PhiJoin>,
    phi_join_ids: Set<Value>,
    /// Partner `Key` associated with each `Atom::Phi(id)` so two pairs sharing
    /// one phi dword with different partners never alias the same atom.
    phi_join_keys: Map<Value, Key>,
    /// Per block: what a lane knows on entry, over forward edges only.
    first: Vec<Bool>,
    /// Per block ending in a branch: when a lane takes it.
    when: Vec<Option<Bool>>,
    /// See [`Structured::wide`].
    wide: HashSet<usize>,
    helped: HashSet<usize>,
    wide_flags: Vec<bool>,
    helped_flags: Vec<bool>,
    whole: bool,
    runs: Vec<Vec<Bool>>,
    /// SCC values of [`Self::scc_lane`] that are set when EVERY lane's bit is (`s_cmp_eq` of
    /// two masks: "no lane differs"); the others are set when some lane's is.
    scc_every: Set<Value>,
    /// See [`Structured::wave_any`].
    wave_any: Vec<Option<bool>>,
}

/// A mask join taken as `value` in every lane that reaches `block`: each
/// incoming mask held (or failed) on its edge.
struct Join {
    block: usize,
    /// The phi value naming the join.
    id: Value,
    value: bool,
    derived: bool,
    args: Vec<Key>,
}

/// A mask join represented as [`Atom::Phi`], whose incoming edge masks are
/// resolved once every block (including loop back edges) has been visited.
struct PhiJoin {
    block: usize,
    id: Value,
    derived: bool,
    args: Vec<Key>,
}

struct SopMasks {
    dst: Option<(Key, Bool)>,
    exec: Option<(Key, Bool)>,
    /// Some operand derives from EXEC or a VALU result.
    derived: bool,
    /// For branches: SCC ("result is not zero") per lane.
    scc: Option<Bool>,
}

const MAX_ROUNDS: usize = 256;

impl<'a> Lanes<'a> {
    fn new(p: &'a Program) -> Result<Self, ShaderError> {
        let blocks = &p.blocks;
        let order = crate::ir::reverse_postorder(blocks);
        let mut index = vec![usize::MAX; blocks.len()];
        for (i, &b) in order.iter().enumerate() {
            index[b] = i;
        }
        let idom = crate::ir::idoms(blocks, &order, &index);
        if let Some(&entry) = order.first() {
            for &b in &order {
                for s in blocks[b].exit.successors() {
                    if index[s] > index[b] {
                        continue;
                    }
                    let mut d = b;
                    while d != s && d != entry {
                        d = idom[d];
                    }
                    if d != s {
                        return Err(ShaderError::Unsupported {
                            offset: blocks[b].offset,
                            what: "irreducible control flow",
                        });
                    }
                }
            }
        }
        let mut incoming = vec![Vec::new(); blocks.len()];
        let mut max_val = 0usize;
        let mut sparse = order.len() != blocks.len();
        // Live-ins belong to the value domain. Never size a dense table from NONE.
        for value in p.inputs.iter().map(|&(_, v)| v).chain(
            blocks.iter().flat_map(|block| {
                block.phis.iter().map(|phi| phi.value).chain(
                    block.insts.iter().flat_map(|inst| inst.writes.iter().map(|&(_, v)| v)),
                )
            }),
        ) {
            if value.0 == u32::MAX {
                sparse = true;
            } else {
                max_val = max_val.max(value.0 as usize + 1);
            }
        }
        let mut locs = if sparse {
            DefTables::Sparse {
                defs: Map::default(),
                phis: Map::default(),
            }
        } else {
            DefTables::Dense(vec![DefLoc::None; max_val])
        };
        for (b, block) in blocks.iter().enumerate() {
            for (k, s) in block.exit.successors().into_iter().enumerate() {
                incoming[s].push((b, k == 0));
            }
            for (i, phi) in block.phis.iter().enumerate() {
                match &mut locs {
                    DefTables::Dense(slots) => {
                        slots[phi.value.0 as usize] = DefLoc::Phi(b as u32, i as u32);
                    }
                    DefTables::Sparse { phis, .. } => {
                        phis.insert(phi.value, (b, i));
                    }
                }
            }
            for (i, inst) in block.insts.iter().enumerate() {
                for &(_, v) in &inst.writes {
                    match &mut locs {
                        DefTables::Dense(slots) => {
                            slots[v.0 as usize] = DefLoc::Inst(b as u32, i as u32);
                        }
                        DefTables::Sparse { defs, .. } => {
                            defs.insert(v, (b, i));
                        }
                    }
                }
            }
        }
        Ok(Lanes {
            p,
            order,
            index,
            idom,
            incoming,
            locs,
            unresolved: Set::default(),
            derived_phis: Set::default(),
            b: Bools::new(),
            masks: Map::default(),
            other: Map::default(),
            seen: Vec::new(),
            visiting: Vec::new(),
            scc_lane: Map::default(),
            joins: Vec::new(),
            phi_joins: Vec::new(),
            phi_join_ids: Set::default(),
            phi_join_keys: Map::default(),
            first: vec![Bool::FALSE; blocks.len()],
            when: vec![None; blocks.len()],
            wide: HashSet::new(),
            helped: HashSet::new(),
            wide_flags: vec![false; blocks.len()],
            helped_flags: vec![false; blocks.len()],
            whole: false,
            runs: vec![Vec::new(); blocks.len()],
            scc_every: Set::default(),
            wave_any: vec![None; blocks.len()],
            within: Set::default(),
        })
    }

    #[inline]
    fn set_wide(&mut self, wide: &HashSet<usize>) {
        self.wide = wide.clone();
        self.wide_flags.fill(false);
        for &b in &self.wide {
            if let Some(slot) = self.wide_flags.get_mut(b) {
                *slot = true;
            }
        }
    }

    #[inline]
    fn add_helped(&mut self, found: &[usize]) {
        for &b in found {
            self.helped.insert(b);
            if let Some(slot) = self.helped_flags.get_mut(b) {
                *slot = true;
            }
        }
    }

    #[inline]
    fn def_of(&self, v: Value) -> Option<(usize, usize)> {
        match &self.locs {
            DefTables::Dense(slots) => match slots.get(v.0 as usize).copied() {
                Some(DefLoc::Inst(b, i)) => Some((b as usize, i as usize)),
                _ => None,
            },
            DefTables::Sparse { defs, .. } => defs.get(&v).copied(),
        }
    }

    #[inline]
    fn phi_of(&self, v: Value) -> Option<(usize, usize)> {
        match &self.locs {
            DefTables::Dense(slots) => match slots.get(v.0 as usize).copied() {
                Some(DefLoc::Phi(b, i)) => Some((b as usize, i as usize)),
                _ => None,
            },
            DefTables::Sparse { phis, .. } => phis.get(&v).copied(),
        }
    }

    #[inline]
    fn def_block(&self, v: Value) -> Option<usize> {
        match &self.locs {
            DefTables::Dense(slots) => match slots.get(v.0 as usize).copied() {
                Some(DefLoc::Inst(b, _) | DefLoc::Phi(b, _)) => Some(b as usize),
                _ => None,
            },
            DefTables::Sparse { defs, phis } => {
                defs.get(&v).or_else(|| phis.get(&v)).map(|&(b, _)| b)
            }
        }
    }

    #[inline]
    fn has_phi(&self, v: Value) -> bool {
        self.phi_of(v).is_some()
    }

    fn reset(&mut self) {
        self.b = Bools::new();
        self.masks.clear();
        self.other.clear();
        self.seen.clear();
        self.visiting.clear();
        self.scc_lane.clear();
        self.scc_every.clear();
        self.wave_any.fill(None);
        self.runs.iter_mut().for_each(Vec::clear);
        self.joins.clear();
        self.phi_joins.clear();
        self.phi_join_ids.clear();
        self.phi_join_keys.clear();
        self.first.fill(Bool::FALSE);
        self.when.fill(None);
        self.within.clear();
    }

    fn dominates(&self, a: usize, mut b: usize) -> bool {
        loop {
            if b == a {
                return true;
            }
            let p = self.idom[b];
            if p == usize::MAX || p == b {
                return false;
            }
            b = p;
        }
    }

    fn lca_idom(&self, mut a: usize, mut b: usize) -> usize {
        while a != b {
            while self.index[a] > self.index[b] {
                a = self.idom[a];
                debug_assert_ne!(a, usize::MAX, "reachable dominator");
            }
            while self.index[b] > self.index[a] {
                b = self.idom[b];
                debug_assert_ne!(b, usize::MAX, "reachable dominator");
            }
        }
        a
    }

    fn gc(&mut self, execs: &mut [Vec<Option<Bool>>], cond: &mut [Bool]) {
        let mut live = Vec::with_capacity(
            self.masks.len()
                + self.other.len()
                + self.scc_lane.len()
                + self.first.len()
                + self.when.len()
                + cond.len(),
        );
        live.extend(self.masks.values().copied());
        live.extend(self.other.values().copied());
        live.extend(self.scc_lane.values().copied());
        live.extend(self.first.iter().copied());
        live.extend(self.when.iter().flatten().copied());
        live.extend(execs.iter().flatten().flatten().copied());
        live.extend(cond.iter().copied());
        let remap = self.b.gc_remap(&live);
        let map = |b: &mut Bool| *b = remap[b.0 as usize];
        for v in self.masks.values_mut() {
            map(v);
        }
        for v in self.other.values_mut() {
            map(v);
        }
        for v in self.scc_lane.values_mut() {
            map(v);
        }
        for v in &mut self.first {
            map(v);
        }
        for v in self.when.iter_mut().flatten() {
            map(v);
        }
        for v in execs.iter_mut().flatten().flatten() {
            map(v);
        }
        for v in cond.iter_mut() {
            map(v);
        }
    }

    /// Lane masks, branch conditions and forward-edge knowledge, block by
    /// block in reverse postorder; returns EXEC at each instruction reading it.
    fn masks_in_order(&mut self) -> Vec<Vec<Option<Bool>>> {
        let p = self.p;
        let input = |reg| p.inputs.iter().find(|i| i.0 == reg).map(|i| i.1);
        if let Some(lo) = input(Reg::S(EXEC)) {
            let hi = if p.wave64 {
                input(Reg::S(EXEC + 1)).unwrap_or(lo)
            } else {
                lo
            };
            self.masks.insert((lo, hi), Bool::TRUE);
        }
        let mut execs: Vec<Vec<Option<Bool>>> =
            p.blocks.iter().map(|b| vec![None; b.insts.len()]).collect();
        for n in 0..self.order.len() {
            let b = self.order[n];
            let mut c = if n == 0 { Bool::TRUE } else { Bool::FALSE };
            for k in 0..self.incoming[b].len() {
                let (q, taken) = self.incoming[b][k];
                if self.index[q] < n {
                    let e = self.edge(self.first[q], q, taken);
                    c = self.b.or(c, e);
                }
            }
            self.first[b] = c;
            // EXEC where known in this block (read or written so far).
            let mut now = None;
            for (i, inst) in p.blocks[b].insts.iter().enumerate() {
                if inst.read(Reg::S(EXEC)).is_some() {
                    let e = self.exec(inst);
                    execs[b][i] = Some(e);
                    now = Some(e);
                    self.runs[b].push(e);
                }
                self.step(inst, now);
                if let Some(k) = self.key(|r| inst.write(r), EXEC) {
                    now = self.masks.get(&k).or(self.other.get(&k)).copied();
                    self.runs[b].extend(now);
                }
            }
            if let Exit::Branch { .. } = p.blocks[b].exit
                && let Some(last) = p.blocks[b].insts.last()
            {
                self.when[b] = Some(self.branch(last));
                self.wave_any[b] = self.wave_kind(last);
            }
            if self.b.should_gc() {
                self.gc(&mut execs, &mut []);
            }
        }
        execs
    }

    /// `c` narrowed by the branch at the end of `q` towards one successor.
    fn edge(&mut self, c: Bool, q: usize, taken: bool) -> Bool {
        if self.wide_flags[q] {
            // the wave's decision: it says nothing about this lane's own bit
            return c;
        }
        if self.helped_flags[q] {
            return match (self.when[q], self.wave_any[q]) {
                (Some(w), Some(false)) if taken => self.b.and(c, w),
                (Some(w), Some(true)) if !taken => {
                    let nw = self.b.not(w);
                    self.b.and(c, nw)
                }
                _ => c,
            };
        }
        match self.when[q] {
            Some(w) if taken => self.b.and(c, w),
            Some(w) => self.b.andn2(c, w),
            None => c,
        }
    }

    fn helped_now(&mut self) -> Vec<usize> {
        let mut found = Vec::new();
        for b in 0..self.p.blocks.len() {
            if self.helped_flags[b] {
                continue;
            }
            let (Some(when), Some(any)) = (self.when[b], self.wave_any[b]) else {
                continue;
            };
            let Exit::Branch { taken, not_taken } = self.p.blocks[b].exit else {
                continue;
            };
            let (along, apart) = if any {
                (taken, self.b.not(when))
            } else {
                (not_taken, when)
            };
            if self.index[along] <= self.index[b] {
                continue;
            }
            let mut kept = false;
            for idx in 0..self.runs[along].len() {
                let e = self.runs[along][idx];
                let alone = self.b.alone(e);
                if self.b.and(e, apart) != Bool::FALSE && self.b.and(alone, apart) == Bool::FALSE {
                    kept = true;
                    break;
                }
            }
            if kept {
                found.push(b);
            }
        }
        found
    }

    /// Joins whose constant fails on some edge, and joins that need another
    /// pass because a later edge turned out to derive from EXEC or VALU.
    fn check_joins(&mut self, cond: &[Bool]) -> (Vec<Value>, Vec<Value>) {
        let mut wrong = Vec::new();
        let mut new_derived = Vec::new();
        let mut seen_derived: Set<Value> = Set::default();
        let mut j = 0;
        let mut p = 0;
        // Checking an argument can resolve another join; it is checked too.
        while j < self.joins.len() || p < self.phi_joins.len() {
            while j < self.joins.len() {
                let (block, id, value, was_derived, args_len) = (
                    self.joins[j].block,
                    self.joins[j].id,
                    self.joins[j].value,
                    self.joins[j].derived,
                    self.joins[j].args.len(),
                );
                let mut failed = false;
                for n in 0..args_len {
                    let a = self.joins[j].args[n];
                    let (q, taken) = self.incoming[block][n];
                    let e = self.edge(cond[q], q, taken);
                    let (m, d) = self.mask(a);
                    if !was_derived
                        && d
                        && !self.derived_phis.contains(&id)
                        && seen_derived.insert(id)
                    {
                        new_derived.push(id);
                    }
                    let holds = if value {
                        self.b.implies(e, m)
                    } else {
                        self.b.disjoint(e, m)
                    };
                    if !failed && !holds {
                        wrong.push(id);
                        failed = true;
                    }
                }
                j += 1;
            }
            while p < self.phi_joins.len() {
                let (id, was_derived, args_len) = (
                    self.phi_joins[p].id,
                    self.phi_joins[p].derived,
                    self.phi_joins[p].args.len(),
                );
                for n in 0..args_len {
                    let a = self.phi_joins[p].args[n];
                    let (_, d) = self.mask(a);
                    if !was_derived
                        && d
                        && !self.derived_phis.contains(&id)
                        && seen_derived.insert(id)
                    {
                        new_derived.push(id);
                    }
                }
                p += 1;
            }
        }
        (wrong, new_derived)
    }

    fn finish(
        mut self,
        execs: &[Vec<Option<Bool>>],
        cond: &[Bool],
    ) -> Result<Structured, ShaderError> {
        let phi_joins = std::mem::take(&mut self.phi_joins);
        let mut phi_masks = HashMap::with_capacity(phi_joins.len());
        for pj in phi_joins {
            let incoming: Vec<Bool> = pj
                .args
                .into_iter()
                .enumerate()
                .map(|(n, a)| {
                    let (q, taken) = self.incoming[pj.block][n];
                    let e = self.edge(cond[q], q, taken);
                    let m = self.mask(a).0;
                    self.b.given(m, e)
                })
                .collect();
            phi_masks.insert(pj.id, incoming);
        }
        let blocks = &self.p.blocks;
        let b = &mut self.b;
        let guards = blocks
            .iter()
            .enumerate()
            .map(|(n, block)| {
                // Reachability is fixed within the block. Vector instructions
                // with the same EXEC therefore need the same guard.
                let mut last_guard = None;
                block
                    .insts
                    .iter()
                    .zip(&execs[n])
                    .map(|(inst, exec)| match (exec, &inst.fields) {
                        (None, _)
                        | (_, Fields::Sop { .. } | Fields::Sopp { .. } | Fields::Smem { .. }) => {
                            None
                        }
                        (&Some(e), _) => {
                            if let Some((prev, guard)) = last_guard
                                && prev == e
                            {
                                return guard;
                            }
                            let guard = (!b.implies(cond[n], e)).then(|| b.given(e, cond[n]));
                            last_guard = Some((e, guard));
                            guard
                        }
                    })
                    .collect()
            })
            .collect();
        let exits: Vec<LaneExit> = blocks
            .iter()
            .enumerate()
            .map(|(n, block)| match block.exit {
                Exit::Jump(t) => LaneExit::Jump(t),
                Exit::End => LaneExit::End,
                Exit::Indirect => LaneExit::Indirect,
                Exit::Branch { taken, not_taken } => LaneExit::Branch {
                    when: b.given(self.when[n].unwrap_or(Bool::FALSE), cond[n]),
                    taken,
                    not_taken,
                },
            })
            .collect();
        if self.b.overflow {
            return Err(TOO_LARGE);
        }
        let (mut active, div_loops) = self.compute_active(&exits);
        let looped = |l: &Self, v: Value| {
            l.def_block(v)
                .is_none_or(|at| div_loops.iter().any(|body| body[at]))
        };
        for &k in &self.within {
            if let Some(&m) = self.masks.get(&k)
                && !looped(&self, k.0)
                && self.b.support(m).iter().all(|a| match *a {
                    Atom::Lane(v) | Atom::Phi(v) | Atom::Quad(v) => !looped(&self, v),
                    Atom::Uniform(_) => true,
                    _ => false,
                })
            {
                active.insert(k.0);
            }
        }
        // Exports go by low dword. A low dword read with two high dwords
        // (one rewritten alone) names no one mask: it is left out of `masks`,
        // so single-dword lowering refuses what reads it instead of taking the
        // other pair's lanes 32-63. `paired_masks` keeps exact `(lo, hi)` pairs
        // so pair-aware readers (`mask_bits`) still get each pair's exact bits.
        let (mut high, mut split) = (Map::default(), Set::default());
        let keys = self.masks.keys().chain(self.other.keys());
        for &(lo, hi) in keys.chain(&self.seen) {
            if *high.entry(lo).or_insert(hi) != hi {
                split.insert(lo);
            }
        }
        let paired_masks = if self.p.wave64 {
            self.masks.clone()
        } else {
            Map::default()
        };
        self.masks.retain(|k, _| !split.contains(&k.0));
        active.retain(|lo| !split.contains(lo));
        Ok(Structured {
            masks: self.masks.iter().map(|(&(lo, _), &m)| (lo, m)).collect(),
            highs: self
                .masks
                .keys()
                .filter(|(lo, hi)| lo != hi)
                .map(|&(lo, hi)| (hi, lo))
                .collect(),
            paired_masks,
            active,
            wide: self.wide,
            helped: self.helped,
            wave_any: self.wave_any,
            scc_some: self
                .scc_lane
                .iter()
                .filter(|(scc, _)| !self.scc_every.contains(scc))
                .map(|(&scc, &m)| (scc, m))
                .collect(),
            div_loops,
            phi_masks,
            bools: self.b,
            exits,
            guards,
            reach: cond.to_vec(),
        })
    }

    fn key(&self, value: impl Fn(Reg) -> Option<Value>, code: u8) -> Option<Key> {
        let lo = value(Reg::S(code))?;
        let hi = if self.p.wave64 {
            value(Reg::S(code + 1))?
        } else {
            lo
        };
        Some((lo, hi))
    }

    fn born(&self, v: Value) -> usize {
        self.def_block(v).map_or(0, |b| self.index[b])
    }

    fn exec(&mut self, inst: &Inst) -> Bool {
        match self.key(|r| inst.read(r), EXEC) {
            Some(k) => self.mask(k).0,
            None => Bool::TRUE,
        }
    }

    /// The mask a value pair holds, and whether it derives from EXEC or a
    /// VALU result.
    fn mask(&mut self, k: Key) -> (Bool, bool) {
        if let Some(&m) = self.masks.get(&k) {
            return (m, true);
        }
        if let Some(&m) = self.other.get(&k) {
            return (m, false);
        }
        // A scalar pair can be parked in two VGPR lanes and restored one
        // dword at a time. The spill pass turns these into scalar moves.
        // Recover the original lane predicate only when the two words
        // still come from the same known mask, in their original order.
        if self.p.wave64 {
            let source = (self.move_source(k.0), self.move_source(k.1));
            if source != k
                && let Some(&m) = self.masks.get(&source)
            {
                self.masks.insert(k, m);
                return (m, true);
            }
        }
        if self.visiting.contains(&k) {
            let born = self.born(k.0).max(self.born(k.1));
            return (self.b.atom(Atom::Opaque(k.0, k.1), born), false);
        }
        self.visiting.push(k);
        let p = self.p;
        let (lo, hi) = (self.def_of(k.0), self.def_of(k.1));
        let def = |d: Option<(usize, usize)>| d.map(|(b, i)| &p.blocks[b].insts[i]);
        let exec_write = |d: Option<(usize, usize)>, v: Value| {
            def(d).is_some_and(|i| {
                i.write(Reg::S(EXEC)) == Some(v) || i.write(Reg::S(EXEC + 1)) == Some(v)
            })
        };
        let writes_exec = exec_write(lo, k.0) || exec_write(hi, k.1);
        let (m, derived) = if let Some(join) = self.join(k) {
            join
        } else if let Some(same) = self.same_inst_mask(k) {
            same
        } else if let Some((m, d)) = self.split_mask(k) {
            (m, d | writes_exec)
        } else {
            // What an EXEC write the pass does not follow leaves there.
            let born = self.born(k.0).max(self.born(k.1));
            (self.b.atom(Atom::Opaque(k.0, k.1), born), writes_exec)
        };
        self.visiting.pop();
        let cache = if derived {
            &mut self.masks
        } else {
            &mut self.other
        };
        cache.insert(k, m);
        (m, derived)
    }

    fn move_source(&self, mut value: Value) -> Value {
        while let Some((b, i)) = self.def_of(value) {
            let inst = &self.p.blocks[b].insts[i];
            let [(Reg::S(_), source)] = inst.reads.as_slice() else {
                break;
            };
            if inst.name() != "s_mov_b32" {
                break;
            }
            value = *source;
        }
        value
    }

    fn same_inst_mask(&mut self, k: Key) -> Option<(Bool, bool)> {
        let (Some(lo), Some(hi)) = (self.def_of(k.0), self.def_of(k.1)) else {
            return None;
        };
        if lo != hi {
            return None;
        }
        let inst = &self.p.blocks[lo.0].insts[lo.1];
        let r = self.sop(inst)?;
        if let Some((dk, m)) = r.dst
            && dk == k
        {
            return Some((m, r.derived));
        }
        if let Some((ek, m)) = r.exec
            && ek == k
        {
            return Some((m, r.derived));
        }
        None
    }

    /// Follows plain scalar copy chains (`s_mov_b32`, `s_mov_b64`) back to the
    /// underlying value of a single dword without cancelling XOR trees.
    fn unmov32_plain(&self, mut v: Value) -> Value {
        for _ in 0..32 {
            let Some((b, i)) = self.def_of(v) else {
                break;
            };
            let inst = &self.p.blocks[b].insts[i];
            let Fields::Sop { dst, src, .. } = &inst.fields else {
                break;
            };
            let Some(Operand::Scalar { code: src_code, .. }) = src.first().copied() else {
                break;
            };
            if src_code == NULL {
                break;
            }
            let next = match inst.name() {
                "s_mov_b32" => inst.read(Reg::S(src_code)),
                "s_mov_b64" => match dst {
                    Some(Operand::Scalar { code: dst_code, .. }) if *dst_code != NULL => {
                        if inst.write(Reg::S(*dst_code)) == Some(v) {
                            inst.read(Reg::S(src_code))
                        } else if inst.write(Reg::S(*dst_code + 1)) == Some(v) {
                            inst.read(Reg::S(src_code + 1))
                        } else {
                            None
                        }
                    }
                    _ => None,
                },
                _ => None,
            };
            match next {
                Some(n) if n != v => v = n,
                _ => break,
            }
        }
        v
    }

    /// Operands of the `s_xor_b32` or `s_xor_b64` half that wrote `v` as its
    /// destination register (never `Reg::Scc`). For `s_xor_b64`, only scalar
    /// registers, `NULL`, integer inline constants `128..=208`, and
    /// non-negative 32-bit literals (`x >> 31 == 0`) are decoded so inline
    /// float constants (whose high dword is non-zero) are never misread.
    fn xor_operands32(&self, v: Value) -> Option<[HalfTerm; 2]> {
        let (b, i) = self.def_of(v)?;
        let inst = &self.p.blocks[b].insts[i];
        let is_64 = match inst.name() {
            "s_xor_b32" => false,
            "s_xor_b64" => true,
            _ => return None,
        };
        let Fields::Sop { dst, src, .. } = &inst.fields else {
            return None;
        };
        let Some(Operand::Scalar { code: dst_code, .. }) = *dst else {
            return None;
        };
        if dst_code == NULL {
            return None;
        }
        let high = if inst.write(Reg::S(dst_code)) == Some(v) {
            false
        } else if is_64 && inst.write(Reg::S(dst_code + 1)) == Some(v) {
            true
        } else {
            return None;
        };
        let term = |op: &Operand| -> Option<HalfTerm> {
            match *op {
                Operand::Scalar { code: NULL, .. } => Some(HalfTerm::Const(0)),
                Operand::Scalar { code, .. } => inst
                    .read(Reg::S(code + u8::from(high)))
                    .map(|u| HalfTerm::Value(self.unmov32_plain(u))),
                Operand::Const(c) if !is_64 => crate::resource::inline(c).map(HalfTerm::Const),
                Operand::Const(c @ 128..=208) => {
                    let lo = if c <= 192 {
                        u32::from(c) - 128
                    } else {
                        (192 - i32::from(c)) as u32
                    };
                    Some(HalfTerm::Const(if high {
                        ((lo as i32) >> 31) as u32
                    } else {
                        lo
                    }))
                }
                Operand::Literal(x) if !is_64 => Some(HalfTerm::Const(x)),
                Operand::Literal(x) if x >> 31 == 0 => {
                    Some(HalfTerm::Const(if high { 0 } else { x }))
                }
                _ => None,
            }
        };
        Some([term(src.first()?)?, term(src.get(1)?)?])
    }

    /// Cancels duplicate terms modulo 2 in an `s_xor_b32`/`s_xor_b64` tree
    /// (such as a 3-XOR register swap `a ^= b; b ^= a; a ^= b`), expanding
    /// the latest-defined XOR node first so cancellation stops as soon as a
    /// single surviving value or constant remains — even if that value was
    /// itself produced by an earlier XOR.
    fn xor_cancelled32(&self, v: Value) -> Option<HalfTerm> {
        let root = self.unmov32_plain(v);
        let init = self.xor_operands32(root)?;
        let mut terms: Vec<Value> = Vec::new();
        let mut const_acc: u32 = 0;
        let add = |t: HalfTerm, terms: &mut Vec<Value>, const_acc: &mut u32| match t {
            HalfTerm::Const(c) => *const_acc ^= c,
            HalfTerm::Value(x) => {
                let x = self.unmov32_plain(x);
                if let Some(pos) = terms.iter().position(|&u| u == x) {
                    terms.swap_remove(pos);
                } else {
                    terms.push(x);
                }
            }
        };
        add(init[0], &mut terms, &mut const_acc);
        add(init[1], &mut terms, &mut const_acc);

        let rank = |u: Value| -> (usize, usize) {
            self.def_of(u)
                .map_or((0, 0), |(b, i)| (self.index[b].saturating_add(1), i))
        };

        for _ in 0..32 {
            if terms.is_empty() {
                return Some(HalfTerm::Const(const_acc));
            }
            if terms.len() == 1 && const_acc == 0 {
                return Some(HalfTerm::Value(terms[0]));
            }
            let best = terms
                .iter()
                .enumerate()
                .filter(|&(_, &u)| self.xor_operands32(u).is_some())
                .max_by_key(|&(_, &u)| rank(u))
                .map(|(idx, _)| idx);
            let Some(idx) = best else {
                break;
            };
            let u = terms.swap_remove(idx);
            let kids = self.xor_operands32(u)?;
            add(kids[0], &mut terms, &mut const_acc);
            add(kids[1], &mut terms, &mut const_acc);
        }
        match terms.as_slice() {
            [] => Some(HalfTerm::Const(const_acc)),
            &[only] if const_acc == 0 => Some(HalfTerm::Value(only)),
            _ => None,
        }
    }

    /// Follows scalar copy chains (`s_mov_b32`, `s_mov_b64`) and cancelling
    /// XOR swaps (`x ^ y ^ y = x`) back to the underlying value of a dword.
    fn unmov32(&self, mut v: Value) -> Value {
        for _ in 0..32 {
            v = self.unmov32_plain(v);
            if let Some(HalfTerm::Value(n)) = self.xor_cancelled32(v)
                && n != v
            {
                v = n;
            } else {
                break;
            }
        }
        v
    }

    /// Constant 32-bit value of a scalar operand if known from immediates or
    /// constant-producing scalar ops.
    fn const_op_u32(&self, inst: &Inst, op: &Operand, depth: usize) -> Option<u32> {
        match *op {
            Operand::Scalar { code: NULL, .. } => Some(0),
            Operand::Scalar { code, .. } => {
                let u = inst.read(Reg::S(code))?;
                self.const_u32_in(u, depth + 1)
            }
            Operand::Literal(x) => Some(x),
            Operand::Const(c) => crate::resource::inline(c),
            _ => None,
        }
    }

    /// Constant 64-bit value of a 64-bit scalar operand if known from
    /// immediates or constant-producing scalar ops.
    fn const_op_u64(&self, inst: &Inst, op: &Operand, depth: usize) -> Option<u64> {
        match *op {
            Operand::Scalar { code: NULL, .. } => Some(0),
            Operand::Scalar { code, .. } => {
                let lo = self.const_u32_in(inst.read(Reg::S(code))?, depth + 1)?;
                let hi = self.const_u32_in(inst.read(Reg::S(code + 1))?, depth + 1)?;
                Some(u64::from(lo) | (u64::from(hi) << 32))
            }
            // Below 2^31 the high dword is 0 under both zero and sign extension.
            Operand::Literal(x) if x >> 31 == 0 => Some(u64::from(x)),
            Operand::Const(c @ 128..=208) => {
                let v = if c <= 192 {
                    i64::from(c) - 128
                } else {
                    192 - i64::from(c)
                };
                Some(v as u64)
            }
            _ => None,
        }
    }

    /// Exact 64-bit constant produced by a constant-mask scalar op
    /// (`s_bfm_b64`, `s_bfm_b32`, `s_brev_b64`, `s_brev_b32`,
    /// `s_bitreplicate_b64_b32`) when its inputs are compile-time constants.
    /// Returns `(value, is_64bit)`.
    fn const_bitmask_op(&self, inst: &Inst, depth: usize) -> Option<(u64, bool)> {
        let Fields::Sop { src, .. } = &inst.fields else {
            return None;
        };
        match inst.name() {
            "s_bfm_b32" => {
                let w = self.const_op_u32(inst, src.first()?, depth)? & 31;
                let o = self.const_op_u32(inst, src.get(1)?, depth)? & 31;
                let mask = if w == 0 { 0 } else { u32::MAX >> (32 - w) };
                Some((u64::from(mask << o), false))
            }
            "s_bfm_b64" => {
                let w = self.const_op_u32(inst, src.first()?, depth)? & 63;
                let o = self.const_op_u32(inst, src.get(1)?, depth)? & 63;
                let mask = if w == 0 { 0 } else { u64::MAX >> (64 - w) };
                Some((mask << o, true))
            }
            "s_brev_b32" => {
                let x = self.const_op_u32(inst, src.first()?, depth)?;
                Some((u64::from(x.reverse_bits()), false))
            }
            "s_brev_b64" => {
                let x = self.const_op_u64(inst, src.first()?, depth)?;
                Some((x.reverse_bits(), true))
            }
            "s_bitreplicate_b64_b32" => {
                let x = self.const_op_u32(inst, src.first()?, depth)?;
                let mut out = 0u64;
                for bit in 0..32u32 {
                    if (x >> bit) & 1 != 0 {
                        out |= 3u64 << (2 * bit);
                    }
                }
                Some((out, true))
            }
            "s_pack_ll_b32_b16" | "s_pack_lh_b32_b16" | "s_pack_hh_b32_b16" => {
                let a = self.const_op_u32(inst, src.first()?, depth)?;
                let b = self.const_op_u32(inst, src.get(1)?, depth)?;
                let lo = if inst.name() == "s_pack_hh_b32_b16" {
                    a >> 16
                } else {
                    a & 0xFFFF
                };
                let hi = if inst.name() == "s_pack_ll_b32_b16" {
                    b << 16
                } else {
                    b & 0xFFFF_0000
                };
                Some((u64::from(lo | hi), false))
            }
            _ => None,
        }
    }

    /// Constant 32-bit value of a scalar dword if built from moves/immediates
    /// or constant-mask scalar ops.
    fn const_u32(&self, v: Value) -> Option<u32> {
        self.const_u32_in(v, 0)
    }

    fn const_u32_in(&self, v: Value, depth: usize) -> Option<u32> {
        if depth > 8 {
            return None;
        }
        let v = self.unmov32(v);
        if let Some(HalfTerm::Const(c)) = self.xor_cancelled32(v) {
            return Some(c);
        }
        let (b, i) = self.def_of(v)?;
        let inst = &self.p.blocks[b].insts[i];
        let Fields::Sop { dst, src, imm, .. } = &inst.fields else {
            return None;
        };
        if let Some((val, is_64)) = self.const_bitmask_op(inst, depth) {
            if !is_64 {
                return Some(val as u32);
            }
            let Some(Operand::Scalar { code, .. }) = dst else {
                return None;
            };
            if *code == NULL {
                return None;
            }
            return if inst.write(Reg::S(*code)) == Some(v) {
                Some(val as u32)
            } else if inst.write(Reg::S(*code + 1)) == Some(v) {
                Some((val >> 32) as u32)
            } else {
                None
            };
        }
        let inline_i = |c: u8| -> Option<u32> {
            match c {
                128..=192 => Some(u32::from(c) - 128),
                193..=208 => Some((192 - i32::from(c)) as u32),
                _ => None,
            }
        };
        match inst.name() {
            "s_movk_i32" => Some(i32::from((*imm)? as i16) as u32),
            "s_mov_b32" => match *src.first()? {
                Operand::Scalar { code: NULL, .. } => Some(0),
                Operand::Literal(x) => Some(x),
                Operand::Const(c) => crate::resource::inline(c),
                _ => None,
            },
            "s_mov_b64" => {
                let high = match dst {
                    Some(Operand::Scalar { code, .. }) if *code != NULL => {
                        if inst.write(Reg::S(*code)) == Some(v) {
                            false
                        } else if inst.write(Reg::S(*code + 1)) == Some(v) {
                            true
                        } else {
                            return None;
                        }
                    }
                    _ => return None,
                };
                match *src.first()? {
                    Operand::Scalar { code: NULL, .. } => Some(0),
                    // Below 2^31 the high dword is 0 under both zero and sign extension.
                    Operand::Literal(x) if x >> 31 == 0 => Some(if high { 0 } else { x }),
                    Operand::Const(c @ 128..=208) => {
                        let lo = inline_i(c)?;
                        Some(if high { ((lo as i32) >> 31) as u32 } else { lo })
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn constant_bool(&mut self, val: u64) -> Bool {
        let v = if self.p.wave64 {
            val
        } else {
            val & 0xFFFF_FFFF
        };
        match v {
            0 => Bool::FALSE,
            _ if v == u64::MAX >> (32 * u8::from(!self.p.wave64)) => Bool::TRUE,
            _ => self.b.atom(Atom::Constant(v), 0),
        }
    }

    /// Look up the full 64-bit mask key that uniquely produced `v` as its
    /// low (`!high`) or high (`high`) dword.
    fn known_half_key(&self, v: Value, high: bool) -> Option<Key> {
        let p = self.p;
        if let Some((b, i)) = self.def_of(v) {
            let inst = &p.blocks[b].insts[i];
            for &(reg, w) in &inst.writes {
                if w != v {
                    continue;
                }
                let Reg::S(code) = reg else {
                    continue;
                };
                let k = if !high {
                    let h = inst.write(Reg::S(code + 1))?;
                    (v, h)
                } else if code > 0 {
                    let l = inst.write(Reg::S(code - 1))?;
                    (l, v)
                } else {
                    continue;
                };
                if self.masks.contains_key(&k) {
                    return Some(k);
                }
            }
            return None;
        }
        // Entry EXEC input (wave64 may omit EXEC+1 from `p.inputs` if overwritten before read).
        if let Some(&(_, lo)) = p.inputs.iter().find(|i| i.0 == Reg::S(EXEC)) {
            let hi = p
                .inputs
                .iter()
                .find(|i| i.0 == Reg::S(EXEC + 1))
                .map_or(lo, |i| i.1);
            if ((!high && v == lo) || (high && v == hi && hi != lo))
                && self.masks.contains_key(&(lo, hi))
            {
                return Some((lo, hi));
            }
        }
        // Unique tracked phi mask sharing this half.
        if self.has_phi(v) {
            let mut found = None;
            for &k in self.masks.keys() {
                if (!high && k.0 == v) || (high && k.1 == v) {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(k);
                }
            }
            return found;
        }
        None
    }

    /// Read-only check for `step()`: whether a wave64 pair's halves trace via
    /// moves/32-bit bitwise ops to a mask already in `self.masks`.
    fn has_split_mask(&self, k: Key) -> bool {
        if !self.p.wave64 {
            return false;
        }
        let (r0, r1) = (self.unmov32(k.0), self.unmov32(k.1));
        if self.masks.contains_key(&(r0, r1)) {
            return true;
        }
        self.half_has_mask(r0, false, 0) || self.half_has_mask(r1, true, 0)
    }

    fn half_has_mask(&self, v: Value, high: bool, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        let v = self.unmov32(v);
        if self.known_half_key(v, high).is_some() {
            return true;
        }
        let Some((b, i)) = self.def_of(v) else {
            return false;
        };
        let inst = &self.p.blocks[b].insts[i];
        let Fields::Sop { dst, src, .. } = &inst.fields else {
            return false;
        };
        let Some(op) = inst
            .name()
            .strip_prefix("s_")
            .and_then(|s| s.strip_suffix("_b32"))
        else {
            return false;
        };
        if !matches!(
            op,
            "not"
                | "and"
                | "or"
                | "xor"
                | "andn2"
                | "orn2"
                | "andn1"
                | "orn1"
                | "nand"
                | "nor"
                | "xnor"
                | "cselect"
                | "cmov"
        ) {
            return false;
        }
        let check_op = |op: &Operand| match *op {
            Operand::Scalar { code, .. } if code != NULL => inst
                .read(Reg::S(code))
                .is_some_and(|u| self.half_has_mask(u, high, depth + 1)),
            _ => false,
        };
        src.iter().any(check_op) || (op == "cmov" && dst.as_ref().is_some_and(check_op))
    }

    /// Resolves one 32-bit half of a wave64 mask (lanes 0..31 when `!high`,
    /// lanes 32..63 when `high`), exact on those 32 lanes.
    fn half_mask(&mut self, v: Value, high: bool, depth: usize) -> Option<(Bool, bool)> {
        if depth > 12 {
            return None;
        }
        let v = self.unmov32(v);
        if let Some(c) = self.const_u32(v) {
            let b = match c {
                0 => Bool::FALSE,
                u32::MAX => Bool::TRUE,
                _ => {
                    let bits = if high {
                        u64::from(c) << 32
                    } else {
                        u64::from(c)
                    };
                    self.b.atom(Atom::Constant(bits), 0)
                }
            };
            return Some((b, false));
        }
        if let Some(k) = self.known_half_key(v, high) {
            return Some((self.masks[&k], true));
        }
        let (b, i) = self.def_of(v)?;
        let inst = &self.p.blocks[b].insts[i];
        let Fields::Sop { dst, src, .. } = &inst.fields else {
            return None;
        };
        let op = inst.name().strip_prefix("s_")?.strip_suffix("_b32")?;
        let half_arg = |op: &Operand, l: &mut Self| -> Option<(Bool, bool)> {
            match *op {
                Operand::Scalar { code: NULL, .. } => Some((Bool::FALSE, false)),
                Operand::Scalar { code, .. } => {
                    let u = inst.read(Reg::S(code))?;
                    l.half_mask(u, high, depth + 1)
                }
                Operand::Const(c @ 128..=208) => {
                    let val = if c <= 192 {
                        u32::from(c) - 128
                    } else {
                        (192 - i32::from(c)) as u32
                    };
                    let b = match val {
                        0 => Bool::FALSE,
                        u32::MAX => Bool::TRUE,
                        _ => {
                            let bits = if high {
                                u64::from(val) << 32
                            } else {
                                u64::from(val)
                            };
                            l.b.atom(Atom::Constant(bits), 0)
                        }
                    };
                    Some((b, false))
                }
                Operand::Literal(val) => {
                    let b = match val {
                        0 => Bool::FALSE,
                        u32::MAX => Bool::TRUE,
                        _ => {
                            let bits = if high {
                                u64::from(val) << 32
                            } else {
                                u64::from(val)
                            };
                            l.b.atom(Atom::Constant(bits), 0)
                        }
                    };
                    Some((b, false))
                }
                _ => None,
            }
        };
        match op {
            "not" => {
                let (a, d) = half_arg(src.first()?, self)?;
                Some((self.b.not(a), d))
            }
            "cselect" => {
                let (a, da) = half_arg(src.first()?, self)?;
                let (c, dc) = half_arg(src.get(1)?, self)?;
                let scc = inst.read(Reg::Scc)?;
                let r = if self.clear_after_loop(scc) {
                    c
                } else {
                    let born = self.born(scc);
                    let u = self.b.atom(Atom::Uniform(scc), born);
                    self.b.ite(u, a, c)
                };
                Some((r, da | dc))
            }
            "cmov" => {
                let (a, da) = half_arg(src.first()?, self)?;
                let (c, dc) = half_arg(dst.as_ref()?, self)?;
                let scc = inst.read(Reg::Scc)?;
                let r = if self.clear_after_loop(scc) {
                    c
                } else {
                    let born = self.born(scc);
                    let u = self.b.atom(Atom::Uniform(scc), born);
                    self.b.ite(u, a, c)
                };
                Some((r, da | dc))
            }
            _ => {
                let (a, da) = half_arg(src.first()?, self)?;
                let (c, dc) = half_arg(src.get(1)?, self)?;
                let r = self.combine(op, a, c)?;
                Some((r, da | dc))
            }
        }
    }

    /// Wave64 pairs whose halves were written by separate 32-bit instructions
    /// (`s_mov_b32` unspills, `s_mov_b32 vcc_hi, 0`, 32-bit bitwise halves).
    fn split_mask(&mut self, k: Key) -> Option<(Bool, bool)> {
        if !self.p.wave64 {
            // Wave32 constant `s_mov_b32` / `s_movk_i32` (not already caught by `same_inst_mask`).
            if let Some(c) = self.const_u32(k.0) {
                return Some((self.constant_bool(u64::from(c)), false));
            }
            let r0 = self.unmov32(k.0);
            if r0 != k.0 {
                return Some(self.mask((r0, r0)));
            }
            return None;
        }
        // Step 1: unwrap `s_mov_b32` / `s_mov_b64` copies on both halves.
        let (r0, r1) = (self.unmov32(k.0), self.unmov32(k.1));
        if (r0, r1) != k {
            return Some(self.mask((r0, r1)));
        }
        // Step 2: both halves are 32-bit constants.
        if let (Some(c0), Some(c1)) = (self.const_u32(k.0), self.const_u32(k.1)) {
            let val = u64::from(c0) | (u64::from(c1) << 32);
            return Some((self.constant_bool(val), false));
        }
        // Step 3: resolve each 32-bit half independently and join at lane 32.
        let (lo_b, d0) = self.half_mask(k.0, false, 0)?;
        let (hi_b, d1) = self.half_mask(k.1, true, 0)?;
        let low32 = self.b.atom(Atom::Constant(0x0000_0000_FFFF_FFFF), 0);
        let m = self.b.ite(low32, lo_b, hi_b);
        Some((m, d0 | d1))
    }

    fn phi_parts(&self, k: Key) -> Option<(usize, Value, Vec<Key>)> {
        let p = self.p;
        let (lo, hi) = (self.phi_of(k.0), self.phi_of(k.1));
        let (block, use_lo, use_hi) = match (lo, hi) {
            (Some((a, _)), Some((b, _))) if a == b => (a, lo, hi),
            (Some((a, _)), Some((b, _))) if self.dominates(a, b) => (b, None, hi),
            (Some((a, _)), Some((b, _))) if self.dominates(b, a) => (a, lo, None),
            (Some(_), Some(_)) => return None,
            (Some((a, _)), None) => {
                if self
                    .def_block(k.1)
                    .is_some_and(|db| db == a || !self.dominates(db, a))
                {
                    return None;
                }
                (a, lo, None)
            }
            (None, Some((b, _))) => {
                if self
                    .def_block(k.0)
                    .is_some_and(|db| db == b || !self.dominates(db, b))
                {
                    return None;
                }
                (b, None, hi)
            }
            (None, None) => return None,
        };
        let target = &p.blocks[block];
        let arg = |phi: Option<(usize, usize)>, own: Value, n: usize| {
            phi.map_or(own, |(_, i)| target.phis[i].args[n])
        };
        let args: Vec<Key> = (0..target.preds.len())
            .map(|n| (arg(use_lo, k.0, n), arg(use_hi, k.1, n)))
            .collect();
        let id = use_lo.map_or(k.1, |_| k.0);
        Some((block, id, args))
    }

    /// A mask joined by phis at a block entry, and whether a mask coming in
    /// on a forward edge derives from EXEC or a VALU result. Where every
    /// lane arriving so far has the incoming mask set (or clear), the join
    /// is that constant, for a lane can only read it after arriving.
    fn join(&mut self, k: Key) -> Option<(Bool, bool)> {
        let (block, id, args) = self.phi_parts(k)?;
        if let Some(&prev) = self.phi_join_keys.get(&id)
            && prev != k
        {
            return None;
        }
        let mut derived = self.derived_phis.contains(&id);
        // (edge condition, mask) per forward edge; back edges come later.
        let mut forward = Vec::new();
        for (n, &a) in args.iter().enumerate() {
            let (q, taken) = self.incoming[block][n];
            if self.index[q] < self.index[block] {
                let (m, d) = self.mask(a);
                derived |= d;
                let e = self.edge(self.first[q], q, taken);
                forward.push((e, m));
            } else {
                self.seen.push(a);
            }
        }
        if forward.len() == args.len()
            && let Some(&(_, m)) = forward.first()
            && forward.iter().all(|f| f.1 == m)
        {
            return Some((m, derived));
        }
        if !self.unresolved.contains(&id) {
            for value in [true, false] {
                let holds = forward.iter().all(|&(e, m)| {
                    if value {
                        self.b.implies(e, m)
                    } else {
                        self.b.disjoint(e, m)
                    }
                });
                if holds {
                    self.phi_join_keys.insert(id, k);
                    self.joins.push(Join {
                        block,
                        id,
                        value,
                        derived,
                        args,
                    });
                    let m = if value { Bool::TRUE } else { Bool::FALSE };
                    return Some((m, derived));
                }
            }
        }
        self.phi_join_keys.insert(id, k);
        if self.phi_join_ids.insert(id) {
            self.phi_joins.push(PhiJoin {
                block,
                id,
                derived,
                args,
            });
        }
        let born = self.index[block];
        Some((self.b.atom(Atom::Phi(id), born), derived))
    }

    fn operand(&mut self, inst: &Inst, op: &Operand) -> Option<(Bool, bool)> {
        let wave64 = self.p.wave64;
        let constant = |b: &mut Bools, v: u64| {
            let v = if wave64 { v } else { v & 0xFFFF_FFFF };
            match v {
                0 => Bool::FALSE,
                _ if v == u64::MAX >> (32 * u8::from(!wave64)) => Bool::TRUE,
                _ => b.atom(Atom::Constant(v), 0),
            }
        };
        Some(match *op {
            Operand::Scalar { code, .. } if code != NULL => {
                let k = self.key(|r| inst.read(r), code)?;
                self.mask(k)
            }
            Operand::Const(c @ 128..=208) => {
                let v = if c <= 192 {
                    i64::from(c) - 128
                } else {
                    192 - i64::from(c)
                };
                (constant(&mut self.b, v as u64), false)
            }
            Operand::Literal(x) => (constant(&mut self.b, u64::from(x)), false),
            _ => return None,
        })
    }

    /// Lane-mask meaning of a lane-width scalar operation.
    fn sop(&mut self, inst: &Inst) -> Option<SopMasks> {
        let Fields::Sop { dst, src, .. } = &inst.fields else {
            return None;
        };
        let dst_op = *dst;
        let dst = match dst_op {
            Some(Operand::Scalar { code, .. }) if code != NULL => self.key(|r| inst.write(r), code),
            _ => None,
        };
        let exec_out = self.key(|r| inst.write(r), EXEC);
        if let Some((val, is_64)) = self.const_bitmask_op(inst, 0)
            && is_64 == self.p.wave64
        {
            let result = self.constant_bool(val);
            return Some(SopMasks {
                dst: dst.map(|d| (d, result)),
                exec: exec_out.map(|e| (e, result)),
                derived: exec_out.is_some(),
                scc: None,
            });
        }
        let width = if self.p.wave64 { "_b64" } else { "_b32" };
        let op = inst.name().strip_prefix("s_")?.strip_suffix(width)?;
        let (save, f) = match (op.strip_suffix("_saveexec"), op.strip_suffix("_wrexec")) {
            (Some(f), _) => (Some(true), f),
            (_, Some(f)) => (Some(false), f),
            _ => (None, op),
        };
        let mut derived = exec_out.is_some() || save.is_some();
        let mut arg = |n: usize, l: &mut Self| {
            let (m, d) = l.operand(inst, src.get(n)?)?;
            derived |= d;
            Some(m)
        };
        if let Some(saveexec) = save {
            let s = arg(0, self)?;
            let exec = self.exec(inst);
            let new = self.combine(f, s, exec)?;
            let saved = if saveexec { exec } else { new };
            return Some(SopMasks {
                dst: dst.map(|d| (d, saved)),
                exec: exec_out.map(|e| (e, new)),
                derived,
                scc: Some(new),
            });
        }
        let (result, scc) = match op {
            "mov" => (arg(0, self)?, None),
            "not" => {
                let a = arg(0, self)?;
                let r = self.b.not(a);
                (r, Some(r))
            }
            "wqm" => {
                let a = arg(0, self)?;
                if self.whole {
                    return Some(SopMasks {
                        dst: dst.map(|d| (d, Bool::TRUE)),
                        exec: exec_out.map(|e| (e, Bool::TRUE)),
                        derived,
                        scc: Some(Bool::TRUE),
                    });
                }
                let lo = dst.or(exec_out)?.0;
                let born = self.born(lo);
                let q = self.b.atom(Atom::Quad(lo), born);
                let r = self.b.or(a, q);
                (r, Some(r))
            }
            "cselect" => {
                let (a, c) = (arg(0, self)?, arg(1, self)?);
                let scc = inst.read(Reg::Scc)?;
                if self.clear_after_loop(scc) {
                    (c, None)
                } else {
                    let born = self.born(scc);
                    let u = self.b.atom(Atom::Uniform(scc), born);
                    (self.b.ite(u, a, c), None)
                }
            }
            "cmov" => {
                let a = arg(0, self)?;
                let Some(Operand::Scalar { code, .. }) = dst_op else {
                    return None;
                };
                if code == NULL {
                    return None;
                }
                let old_k = self.key(|r| inst.read(r), code)?;
                let (c, d) = self.mask(old_k);
                derived |= d;
                let scc = inst.read(Reg::Scc)?;
                if self.clear_after_loop(scc) {
                    (c, None)
                } else {
                    let born = self.born(scc);
                    let u = self.b.atom(Atom::Uniform(scc), born);
                    (self.b.ite(u, a, c), None)
                }
            }
            "xor" => {
                // Cancel 3-XOR register swaps (`x ^ y ^ y = x`) per 32-bit
                // half so swapped data does not inherit `derived = true` into
                // `self.masks` and swapped masks keep their exact formula.
                let target = dst.or(exec_out);
                let cancelled = target.and_then(|k| {
                    if !self.p.wave64 {
                        match self.xor_cancelled32(k.0)? {
                            HalfTerm::Value(r) if r != k.0 => {
                                let (m, d) = self.mask((r, r));
                                Some((m, d | exec_out.is_some()))
                            }
                            HalfTerm::Const(c) => {
                                Some((self.constant_bool(u64::from(c)), exec_out.is_some()))
                            }
                            _ => None,
                        }
                    } else {
                        match (self.xor_cancelled32(k.0), self.xor_cancelled32(k.1)) {
                            (Some(HalfTerm::Value(r0)), Some(HalfTerm::Value(r1)))
                                if (r0, r1) != k =>
                            {
                                let (m, d) = self.mask((r0, r1));
                                Some((m, d | exec_out.is_some()))
                            }
                            (Some(HalfTerm::Const(c0)), Some(HalfTerm::Const(c1))) => {
                                let val = u64::from(c0) | (u64::from(c1) << 32);
                                Some((self.constant_bool(val), exec_out.is_some()))
                            }
                            _ => None,
                        }
                    }
                });
                if let Some((r, d)) = cancelled {
                    derived = d;
                    (r, Some(r))
                } else {
                    let (a, c) = (arg(0, self)?, arg(1, self)?);
                    let r = self.combine(op, a, c)?;
                    (r, Some(r))
                }
            }
            _ => {
                let (a, c) = (arg(0, self)?, arg(1, self)?);
                let r = self.combine(op, a, c)?;
                (r, Some(r))
            }
        };
        Some(SopMasks {
            dst: dst.map(|d| (d, result)),
            exec: exec_out.map(|e| (e, result)),
            derived,
            scc,
        })
    }

    /// Whether SCC value `scc` is clear wherever it is read: the instruction before an
    /// `s_cbranch_execnz` that closes a loop wrote it as "the EXEC it leaves is not
    /// empty" (`s_andn2_wrexec`, say), and the wave leaves `do { .. } while (EXEC)`
    /// with EXEC empty. A read inside the loop or behind another way out of it sees a
    /// join of this value, not the value itself.
    fn clear_after_loop(&self, scc: Value) -> bool {
        let Some((b, i)) = self.def_of(scc) else {
            return false;
        };
        let block = &self.p.blocks[b];
        let (Some(writer), Some(last)) = (block.insts.get(i), block.insts.last()) else {
            return false;
        };
        let exec = writer.write(Reg::S(EXEC));
        let back = match block.exit {
            Exit::Branch { taken, .. } => self.index[taken] <= self.index[b],
            _ => false,
        };
        back && i + 2 == block.insts.len()
            && exec.is_some()
            && last.name() == "s_cbranch_execnz"
            && last.read(Reg::S(EXEC)) == exec
            && (!self.p.wave64 || last.read(Reg::S(EXEC + 1)) == writer.write(Reg::S(EXEC + 1)))
    }

    fn combine(&mut self, f: &str, a: Bool, c: Bool) -> Option<Bool> {
        let b = &mut self.b;
        Some(match f {
            "and" => b.and(a, c),
            "or" => b.or(a, c),
            "xor" => b.xor(a, c),
            "andn2" => b.andn2(a, c),
            "orn2" => b.orn2(a, c),
            "andn1" => b.andn1(a, c),
            "orn1" => b.orn1(a, c),
            "nand" => b.nand(a, c),
            "nor" => b.nor(a, c),
            "xnor" => b.xnor(a, c),
            _ => return None,
        })
    }

    /// Records the masks `inst` defines; `exec` is EXEC there, if known.
    fn step(&mut self, inst: &Inst, exec: Option<Bool>) {
        let name = inst.name();
        match &inst.fields {
            Fields::Sop { dst, src, .. } => {
                let mut takes_mask = false;
                let extra_dst = (matches!(name, "s_cmov_b32" | "s_cmov_b64"))
                    .then_some(dst.as_ref())
                    .flatten();
                for s in src.iter().chain(extra_dst) {
                    if let Operand::Scalar { code, .. } = *s
                        && code != NULL
                        && let Some(k) = self.key(|r| inst.read(r), code)
                    {
                        let phi = self.has_phi(k.0) || self.has_phi(k.1);
                        takes_mask |= self.masks.contains_key(&k)
                            || ((phi || self.has_split_mask(k)) && self.mask(k).1);
                    }
                }
                let touches_exec =
                    inst.write(Reg::S(EXEC)).is_some() || inst.read(Reg::S(EXEC)).is_some();
                if (takes_mask || touches_exec)
                    && let Some(r) = self.sop(inst).filter(|r| r.derived)
                {
                    for (k, m) in r.dst.into_iter().chain(r.exec) {
                        self.masks.insert(k, m);
                        let fills = ["s_not", "s_nand", "s_nor", "s_xnor", "s_orn1", "s_orn2"]
                            .iter()
                            .any(|op| name.starts_with(op));
                        if !fills
                            && m != Bool::TRUE
                            && exec.is_some_and(|e| self.b.implies_capped(m, e, &mut 4096))
                        {
                            self.within.insert(k);
                        } else {
                            self.within.remove(&k);
                        }
                    }
                    if let (Some(scc), Some(m)) = (inst.write(Reg::Scc), r.scc) {
                        self.scc_lane.insert(scc, m);
                    }
                }
                // `s_cmp_eq/lg` of a mask: "no lane differs" per lane.
                let width = if self.p.wave64 { "64" } else { "32" };
                if takes_mask
                    && let (Some(rest), Some(scc)) =
                        (name.strip_prefix("s_cmp_"), inst.write(Reg::Scc))
                    && rest
                        .strip_suffix(width)
                        .is_some_and(|r| r == "eq_u" || r == "lg_u")
                    && let [a, c] = &src[..]
                    && let (Some((a, _)), Some((c, _))) =
                        (self.operand(inst, a), self.operand(inst, c))
                {
                    let ne = self.b.xor(a, c);
                    let m = if rest.starts_with("eq") {
                        self.b.not(ne)
                    } else {
                        ne
                    };
                    self.scc_lane.insert(scc, m);
                    if rest.starts_with("eq") {
                        self.scc_every.insert(scc);
                    }
                }
                // `s_bcnt1` of a mask every running lane sees alike (EXEC under a scalar
                // condition, or EXEC itself): its SCC, "some lane is set", is each lane's own
                // bit. A branch on it then reads no ballot.
                if takes_mask
                    && name.starts_with("s_bcnt1_i32_b")
                    && let Some(scc) = inst.write(Reg::Scc)
                    && let [a] = &src[..]
                    && let Some((m, true)) = self.operand(inst, a)
                {
                    let e = exec.unwrap_or(Bool::TRUE);
                    let own = self.b.given(m, e);
                    if self.b.implies(m, e)
                        && self
                            .b
                            .support(own)
                            .iter()
                            .all(|a| matches!(a, Atom::Uniform(_)))
                    {
                        self.scc_lane.insert(scc, own);
                    }
                }
            }
            Fields::Valu(v) => {
                let exec = self.exec(inst);
                let lane = |l: &mut Self, k: Key| {
                    let born = l.born(k.0);
                    let a = l.b.atom(Atom::Lane(k.0), born);
                    let m = l.b.and(exec, a);
                    l.masks.insert(k, m);
                };
                // A select reads a mask nothing else may: a join of compare
                // results is resolved here, as for EXEC. A carry-in does not
                // resolve phi joins (that would turn a refusal after a
                // divergent branch into a per-lane phi), but non-phi split-half
                // copies/writes (e.g. `s_mov_b32` unspills or `vcc_hi = 0`)
                // are resolved safely.
                if (name == "v_cndmask_b32" || name.contains("_co_ci_"))
                    && let Some(&Operand::Scalar { code, .. }) = v.src.get(2)
                    && code != NULL
                    && let Some(k) = self.key(|r| inst.read(r), code)
                {
                    if name == "v_cndmask_b32" {
                        let (m, derived) = self.mask(k);
                        if !derived
                            && !self
                                .b
                                .support(m)
                                .iter()
                                .any(|a| matches!(a, Atom::Opaque(..)))
                        {
                            self.other.remove(&k);
                            self.masks.insert(k, m);
                        }
                    } else {
                        let (r0, r1) = (self.unmov32(k.0), self.unmov32(k.1));
                        if !self.has_phi(r0) && !self.has_phi(r1) && self.has_split_mask(k) {
                            self.mask(k);
                        } else {
                            self.seen.push(k);
                        }
                    }
                }
                if matches!(name, "v_div_fmas_f32" | "v_div_fmas_f64")
                    && let Some(k) = self.key(|r| inst.read(r), VCC)
                {
                    self.mask(k);
                }
                if name.starts_with("v_cmpx") {
                    if let Some(k) = self.key(|r| inst.write(r), EXEC) {
                        lane(self, k);
                    }
                } else {
                    let compare = v.dst.filter(|_| name.starts_with("v_cmp"));
                    for op in compare.iter().chain(&v.carry) {
                        if let Operand::Scalar { code, .. } = *op
                            && let Some(k) = self.key(|r| inst.write(r), code)
                        {
                            lane(self, k);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// The per-lane condition under which a block's closing branch is taken.
    /// How the console decides the branch `inst` on a lane mask, in terms of the lanes' own
    /// `when` ([`Self::branch`]): taken when some lane's holds (`true`) or when every lane's
    /// does (`false`). `execnz`/`vccnz` ask for some set bit, `execz`/`vccz` for none; SCC
    /// of a mask operation is "some lane's bit is set", SCC of `s_cmp_eq` of two masks is
    /// "every lane's is" ([`Self::scc_every`]), and `scc0` branches on the opposite. None
    /// for a branch on a scalar condition.
    fn wave_kind(&self, inst: &Inst) -> Option<bool> {
        match inst.name() {
            "s_cbranch_execnz" | "s_cbranch_vccnz" => Some(true),
            "s_cbranch_execz" | "s_cbranch_vccz" => Some(false),
            n @ ("s_cbranch_scc0" | "s_cbranch_scc1") => {
                let scc = inst.read(Reg::Scc)?;
                self.scc_lane.get(&scc)?;
                // set: SCC is 1 when some lane's bit is set (every lane's, for a compare)
                let every = self.scc_every.contains(&scc);
                Some((n == "s_cbranch_scc1") != every)
            }
            _ => None,
        }
    }

    fn branch(&mut self, inst: &Inst) -> Bool {
        let exec = self.exec(inst);
        match inst.name() {
            "s_cbranch_execz" => self.b.not(exec),
            "s_cbranch_execnz" => exec,
            n @ ("s_cbranch_vccz" | "s_cbranch_vccnz") => {
                let vcc = match self.key(|r| inst.read(r), VCC) {
                    Some(k) => self.mask(k).0,
                    None => Bool::FALSE,
                };
                let any = self.b.and(vcc, exec);
                if n.ends_with("nz") {
                    any
                } else {
                    self.b.not(any)
                }
            }
            n => {
                let Some(scc) = inst.read(Reg::Scc) else {
                    return Bool::FALSE;
                };
                let set = match self.scc_lane.get(&scc) {
                    Some(&m) => m,
                    None => {
                        let born = self.born(scc);
                        self.b.atom(Atom::Uniform(scc), born)
                    }
                };
                if n == "s_cbranch_scc1" {
                    set
                } else {
                    self.b.not(set)
                }
            }
        }
    }

    /// What a lane knows on entering each block, to a fixpoint. A loop
    /// header forgets what the back edge says about atoms the loop redefines.
    fn paths(&mut self, execs: &mut [Vec<Option<Bool>>]) -> Result<Vec<Bool>, ShaderError> {
        let n = self.p.blocks.len();
        let mut cond = vec![Bool::FALSE; n];
        let mut dirty = vec![false; n];
        if let Some(&entry) = self.order.first() {
            cond[entry] = Bool::TRUE;
            for s in self.p.blocks[entry].exit.successors() {
                dirty[s] = true;
            }
        }
        for _ in 0..MAX_ROUNDS {
            let mut changed = false;
            for i in 1..self.order.len() {
                let s = self.order[i];
                if !dirty[s] {
                    continue;
                }
                dirty[s] = false;
                let mut c = Bool::FALSE;
                for k in 0..self.incoming[s].len() {
                    let (q, taken) = self.incoming[s][k];
                    if cond[q] == Bool::FALSE {
                        continue;
                    }
                    let mut e = self.edge(cond[q], q, taken);
                    if i <= self.index[q] {
                        e = self.b.forget(e, i, &mut Map::default());
                    }
                    c = self.b.or(c, e);
                }
                if c != cond[s] {
                    cond[s] = c;
                    changed = true;
                    for succ in self.p.blocks[s].exit.successors() {
                        dirty[succ] = true;
                    }
                }
                if self.b.should_gc() {
                    self.gc(execs, &mut cond);
                }
            }
            if self.b.overflow {
                return Err(TOO_LARGE);
            }
            if !changed {
                return Ok(cond);
            }
        }
        Err(ShaderError::Isa {
            offset: 0,
            reason: "lane conditions do not settle",
        })
    }

    /// Computes [`Structured::active`] soundly from final structured `exits`:
    /// a mask written in block `b` is active iff every lane whose bit can be 1
    /// is proven to execute block `b` in the same dynamic wave instance.
    /// Also returns the divergent natural loop bodies (`div_loops`).
    fn compute_active(&self, exits: &[LaneExit]) -> (HashSet<Value>, Vec<Vec<bool>>) {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Owner {
            Empty,
            Block(usize),
            Top,
        }

        let n = exits.len();
        let Some(&entry) = self.order.first() else {
            return (HashSet::new(), Vec::new());
        };
        // Build CFG & strict post-dominators on the final structured exits.
        let mut succ: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut has_pdom = true;
        for (b, e) in exits.iter().enumerate() {
            match *e {
                LaneExit::Jump(t) => {
                    succ[b].push(t);
                    preds[t].push(b);
                }
                LaneExit::Branch {
                    taken, not_taken, ..
                } => {
                    succ[b].push(taken);
                    preds[taken].push(b);
                    if not_taken != taken {
                        succ[b].push(not_taken);
                        preds[not_taken].push(b);
                    }
                }
                LaneExit::End => {}
                LaneExit::Indirect => has_pdom = false,
            }
        }
        let words = n.div_ceil(64);
        let mut pdom: Vec<Vec<u64>> = Vec::new();
        let mut divergent = vec![false; n];
        let mut div_loops: Vec<Vec<bool>> = Vec::new();
        if has_pdom {
            let full = vec![u64::MAX; words];
            pdom = (0..n)
                .map(|b| {
                    if succ[b].is_empty() {
                        let mut v = vec![0; words];
                        v[b / 64] |= 1 << (b % 64);
                        v
                    } else {
                        full.clone()
                    }
                })
                .collect();
            let mut changed = true;
            while changed {
                changed = false;
                for b in (0..n).rev() {
                    if succ[b].is_empty() {
                        continue;
                    }
                    let mut v = full.clone();
                    for &t in &succ[b] {
                        for w in 0..words {
                            v[w] &= pdom[t][w];
                        }
                    }
                    v[b / 64] |= 1 << (b % 64);
                    if v != pdom[b] {
                        pdom[b] = v;
                        changed = true;
                    }
                }
            }
            let mut regions: Vec<Option<Vec<bool>>> = vec![None; n];
            for (d, e) in exits.iter().enumerate() {
                let LaneExit::Branch { when, .. } = *e else {
                    continue;
                };
                if self.wide_flags[d]
                    || self
                        .b
                        .support(when)
                        .iter()
                        .all(|a| matches!(a, Atom::Uniform(_)))
                {
                    continue;
                }
                divergent[d] = true;
                // Strict post-dominators: `d` itself does not stop the walk, so
                // divergent loops include their header and latch.
                let mut seen = vec![false; n];
                let mut stack = succ[d].clone();
                while let Some(b) = stack.pop() {
                    if seen[b] || (b != d && (pdom[d][b / 64] >> (b % 64)) & 1 == 1) {
                        continue;
                    }
                    seen[b] = true;
                    stack.extend(succ[b].iter().copied());
                }
                regions[d] = Some(seen);
            }
            // Natural loops containing a divergent branch whose region reaches the header.
            for &h in &self.order {
                let back_sources: Vec<usize> = self.incoming[h]
                    .iter()
                    .map(|&(q, _)| q)
                    .filter(|&q| self.index[q] != usize::MAX && self.index[h] <= self.index[q])
                    .collect();
                if back_sources.is_empty() {
                    continue;
                }
                let mut body = vec![false; n];
                body[h] = true;
                let mut stack = Vec::new();
                for q in back_sources {
                    if !body[q] {
                        body[q] = true;
                        stack.push(q);
                    }
                }
                while let Some(x) = stack.pop() {
                    for &(q, _) in &self.incoming[x] {
                        if self.index[q] != usize::MAX && !body[q] {
                            body[q] = true;
                            stack.push(q);
                        }
                    }
                }
                let has_div = (0..n).any(|d| body[d] && regions[d].as_ref().is_some_and(|r| r[h]));
                if has_div {
                    div_loops.push(body);
                }
            }
        }

        let mut arrive_cache: Map<(usize, usize), bool> = Map::default();
        let mut lanes_arrive = |u: usize, b: usize| -> bool {
            if u == b {
                return true;
            }
            if !has_pdom {
                return false;
            }
            if let Some(&ok) = arrive_cache.get(&(u, b)) {
                return ok;
            }
            let ok = 'check: {
                // 1. `u` and `b` must lie in the exact same set of divergent loops
                //    (preventing both shrunk iterations inside a loop and mixed exit
                //    iterations outside a loop).
                if div_loops.iter().any(|body| body[u] != body[b]) {
                    break 'check false;
                }
                // Dominators of `b` (including `b`) in the same divergent-loop nest as `b`.
                // A divergent branch `d` reconverges before (or at) `b` if one of these
                // dominators `m` strictly post-dominates `d` after `d`.
                let mut b_doms = Vec::new();
                let mut cur = b;
                loop {
                    if div_loops.iter().all(|body| body[cur] == body[b]) {
                        b_doms.push(cur);
                    }
                    let p = self.idom[cur];
                    if p == usize::MAX || p == cur {
                        break;
                    }
                    cur = p;
                }
                // 2. Either `u` dominates `b`, or some dominator `m` of `b` (after `u`)
                //    strictly post-dominates `u`.
                let reaches_dom = self.dominates(u, b)
                    || b_doms.iter().any(|&m| {
                        m != u
                            && self.index[u] < self.index[m]
                            && !self.dominates(m, u)
                            && (pdom[u][m / 64] >> (m % 64)) & 1 == 1
                    });
                if !reaches_dom {
                    break 'check false;
                }
                // 3. Every divergent branch `d` on a path from `u` to `b` (stopping at `b`)
                //    must reconverge at some dominator `m` of `b` strictly post-dominating
                //    `d` after `d`.
                let mut reach_u = vec![false; n];
                reach_u[u] = true;
                let mut stack = vec![u];
                while let Some(x) = stack.pop() {
                    for &t in &succ[x] {
                        if t != b && !reach_u[t] {
                            reach_u[t] = true;
                            stack.push(t);
                        }
                    }
                }
                let mut can_b = vec![false; n];
                let mut rstack = Vec::new();
                for &q in &preds[b] {
                    if reach_u[q] && !can_b[q] {
                        can_b[q] = true;
                        if q != u {
                            rstack.push(q);
                        }
                    }
                }
                while let Some(x) = rstack.pop() {
                    for &q in &preds[x] {
                        if reach_u[q] && !can_b[q] {
                            can_b[q] = true;
                            if q != u {
                                rstack.push(q);
                            }
                        }
                    }
                }
                for d in 0..n {
                    if can_b[d] && divergent[d] {
                        let reconverged = b_doms.iter().any(|&m| {
                            m != d
                                && self.index[d] < self.index[m]
                                && !self.dominates(m, d)
                                && (pdom[d][m / 64] >> (m % 64)) & 1 == 1
                        });
                        if !reconverged {
                            break 'check false;
                        }
                    }
                }
                true
            };
            arrive_cache.insert((u, b), ok);
            ok
        };

        let join_owner = |a: Owner, b: Owner| -> Owner {
            match (a, b) {
                (Owner::Empty, x) | (x, Owner::Empty) => x,
                (Owner::Top, _) | (_, Owner::Top) => Owner::Top,
                (Owner::Block(u), Owner::Block(v)) => Owner::Block(self.lca_idom(u, v)),
            }
        };
        let and_owner = |a: Owner, b: Owner| -> Owner {
            match (a, b) {
                (Owner::Empty, _) | (_, Owner::Empty) => Owner::Empty,
                (Owner::Top, x) | (x, Owner::Top) => x,
                (Owner::Block(u), Owner::Block(v)) => {
                    if self.dominates(u, v) {
                        Owner::Block(v)
                    } else if self.dominates(v, u) {
                        Owner::Block(u)
                    } else {
                        Owner::Block(u)
                    }
                }
            }
        };

        // Exact EXEC-branch narrowing edges: if block `d` (not wave-wide) ends in
        // `s_cbranch_execz` / `s_cbranch_execnz` reading EXEC key `k`, and the
        // live-EXEC successor `t` is dominated by `d` along a forward edge inside
        // the exact same set of divergent loops, then whenever every 1-lane of `k`
        // arrives at `d`, every 1-lane of `k` must take `d -> t` and execute `t`.
        let p = self.p;
        let mut exec_narrow: Map<Key, Vec<(usize, usize)>> = Map::default();
        if has_pdom {
            for &d in &self.order {
                if self.wide_flags[d] {
                    continue;
                }
                let Some(last) = p.blocks[d].insts.last() else {
                    continue;
                };
                let t = match (last.name(), p.blocks[d].exit) {
                    ("s_cbranch_execz", Exit::Branch { not_taken, .. }) => not_taken,
                    ("s_cbranch_execnz", Exit::Branch { taken, .. }) => taken,
                    _ => continue,
                };
                if self.index[t] == usize::MAX
                    || self.index[d] >= self.index[t]
                    || !self.dominates(d, t)
                    || div_loops.iter().any(|body| body[d] != body[t])
                {
                    continue;
                }
                if let Some(k) = self.key(|r| last.read(r), EXEC) {
                    exec_narrow.entry(k).or_default().push((d, t));
                }
            }
            for edges in exec_narrow.values_mut() {
                edges.sort_by_key(|&(_, t)| self.index[t]);
            }
        }

        // Partition keys in `self.masks` into disjoint origins so external inputs
        // and unhandled instructions never default to `Owner::Empty`.
        let mut owner: Map<Key, Owner> = Map::default();
        let entry_exec = p
            .inputs
            .iter()
            .find(|i| i.0 == Reg::S(EXEC))
            .map(|&(_, lo)| {
                let hi = if p.wave64 {
                    p.inputs
                        .iter()
                        .find(|i| i.0 == Reg::S(EXEC + 1))
                        .map_or(lo, |i| i.1)
                } else {
                    lo
                };
                (lo, hi)
            });
        if let Some(ek) = entry_exec {
            owner.insert(ek, Owner::Block(entry));
        }
        for &k in self.other.keys() {
            if self.phi_parts(k).is_none()
                && self.const_u32(k.0) == Some(0)
                && (!p.wave64 || self.const_u32(k.1) == Some(0))
            {
                owner.insert(k, Owner::Empty);
            }
        }
        let mut phi_keys: Vec<(Key, usize, Vec<Key>)> = Vec::new();
        let mut inst_keys: Map<(usize, usize), Vec<Key>> = Map::default();
        let mut split_keys: Vec<(Key, usize)> = Vec::new();
        for &k in self.masks.keys() {
            if Some(k) == entry_exec {
                continue;
            }
            if let Some((block, id, args)) = self.phi_parts(k) {
                let is_exec_phi = self
                    .phi_of(id)
                    .is_some_and(|(b, i)| p.blocks[b].phis[i].reg == Reg::S(EXEC));
                if is_exec_phi {
                    owner.insert(k, Owner::Block(block));
                } else {
                    owner.insert(k, Owner::Empty);
                    phi_keys.push((k, block, args));
                }
                continue;
            }
            match (self.def_of(k.0), self.def_of(k.1)) {
                (Some(a), Some(b)) if a == b => {
                    owner.insert(k, Owner::Empty);
                    inst_keys.entry(a).or_default().push(k);
                }
                (None, None) if !self.has_phi(k.0) && !self.has_phi(k.1) => {
                    // External input other than entry EXEC: arbitrary bits.
                    owner.insert(k, Owner::Top);
                }
                _ if p.wave64 => {
                    let b0 = self.def_block(k.0);
                    let b1 = self.def_block(k.1);
                    let def_b = match (b0, b1) {
                        (Some(a), Some(b)) => self.lca_idom(a, b),
                        (Some(a), None) | (None, Some(a)) => a,
                        (None, None) => entry,
                    };
                    owner.insert(k, Owner::Empty);
                    split_keys.push((k, def_b));
                }
                _ => {
                    owner.insert(k, Owner::Top);
                }
            }
        }

        let effective_owner = |b: usize,
                               k: Key,
                               owner: &Map<Key, Owner>,
                               lanes_arrive: &mut dyn FnMut(usize, usize) -> bool|
         -> Owner {
            let o = owner.get(&k).copied().unwrap_or(Owner::Top);
            let Owner::Block(mut u) = o else {
                return o;
            };
            if let Some(edges) = exec_narrow.get(&k) {
                for &(d, t) in edges {
                    if self.dominates(t, b) && lanes_arrive(u, d) {
                        u = t;
                    }
                }
            }
            Owner::Block(u)
        };
        let op_owner = |b: usize,
                        inst: &Inst,
                        op: &Operand,
                        owner: &Map<Key, Owner>,
                        lanes_arrive: &mut dyn FnMut(usize, usize) -> bool|
         -> Owner {
            match *op {
                Operand::Scalar { code: NULL, .. } | Operand::Const(128) | Operand::Literal(0) => {
                    Owner::Empty
                }
                Operand::Scalar { code, .. } => match self.key(|r| inst.read(r), code) {
                    Some(k) => effective_owner(b, k, owner, lanes_arrive),
                    None => Owner::Top,
                },
                _ => Owner::Top,
            }
        };
        let combine_owner = |f: &str, a: Owner, c: Owner| -> Owner {
            match f {
                "and" => and_owner(a, c),
                "andn2" => a,
                "andn1" => c,
                "or" | "xor" => join_owner(a, c),
                _ => Owner::Top,
            }
        };

        let half_owner = |b: usize,
                          v: Value,
                          high: bool,
                          owner: &Map<Key, Owner>,
                          lanes_arrive: &mut dyn FnMut(usize, usize) -> bool|
         -> Owner {
            let v = self.unmov32(v);
            if let Some(c) = self.const_u32(v) {
                return if c == 0 { Owner::Empty } else { Owner::Top };
            }
            if let Some(k) = self.known_half_key(v, high) {
                return effective_owner(b, k, owner, lanes_arrive);
            }
            Owner::Top
        };

        let max_iters = n + 4;
        for iter in 0..max_iters {
            let mut changed = false;
            // Recompute non-EXEC phis.
            for &(k, block, ref args) in &phi_keys {
                let mut acc = Owner::Empty;
                for (idx, &a) in args.iter().enumerate() {
                    let (q, _) = self.incoming[block][idx];
                    let mut o = effective_owner(q, a, &owner, &mut lanes_arrive);
                    if self.index[q] != usize::MAX && self.index[block] <= self.index[q] {
                        o = match o {
                            Owner::Empty => Owner::Empty,
                            Owner::Top => Owner::Top,
                            Owner::Block(u) => {
                                if block == entry {
                                    Owner::Top
                                } else {
                                    let p = self.idom[block];
                                    debug_assert_ne!(p, usize::MAX);
                                    Owner::Block(self.lca_idom(u, p))
                                }
                            }
                        };
                    }
                    acc = join_owner(acc, o);
                }
                if owner.get(&k).copied() != Some(acc) {
                    owner.insert(k, acc);
                    changed = true;
                }
            }
            // Walk instructions in RPO.
            for &b in &self.order {
                for (i, inst) in p.blocks[b].insts.iter().enumerate() {
                    let Some(tracked) = inst_keys.get(&(b, i)) else {
                        continue;
                    };
                    let name = inst.name();
                    let mut updates: [(Option<Key>, Owner); 4] = [(None, Owner::Top); 4];
                    let mut n_updates = 0usize;
                    let mut push_update = |k: Key, o: Owner| {
                        if n_updates < updates.len() {
                            updates[n_updates] = (Some(k), o);
                            n_updates += 1;
                        }
                    };
                    match &inst.fields {
                        Fields::Valu(v) => {
                            if name.starts_with("v_cmpx") {
                                if let Some(k) = self.key(|r| inst.write(r), EXEC) {
                                    push_update(k, Owner::Block(b));
                                }
                            } else {
                                let compare = v.dst.filter(|_| name.starts_with("v_cmp"));
                                for op in compare.iter().chain(&v.carry) {
                                    if let Operand::Scalar { code, .. } = *op
                                        && let Some(k) = self.key(|r| inst.write(r), code)
                                    {
                                        push_update(k, Owner::Block(b));
                                    }
                                }
                            }
                        }
                        Fields::Sop { dst, src, .. } => {
                            let width = if p.wave64 { "_b64" } else { "_b32" };
                            if let Some(op) =
                                name.strip_prefix("s_").and_then(|s| s.strip_suffix(width))
                            {
                                let dst_k = match dst {
                                    Some(Operand::Scalar { code, .. }) if *code != NULL => {
                                        self.key(|r| inst.write(r), *code)
                                    }
                                    _ => None,
                                };
                                let exec_out = self.key(|r| inst.write(r), EXEC);
                                if let Some(f) = op.strip_suffix("_saveexec") {
                                    let old_exec =
                                        self.key(|r| inst.read(r), EXEC).map_or(Owner::Top, |ek| {
                                            effective_owner(b, ek, &owner, &mut lanes_arrive)
                                        });
                                    let s0 = src.first().map_or(Owner::Top, |s| {
                                        op_owner(b, inst, s, &owner, &mut lanes_arrive)
                                    });
                                    let new_exec = combine_owner(f, s0, old_exec);
                                    if let Some(k) = dst_k {
                                        push_update(k, old_exec);
                                    }
                                    if let Some(k) = exec_out {
                                        push_update(k, new_exec);
                                    }
                                } else if let Some(f) = op.strip_suffix("_wrexec") {
                                    let old_exec =
                                        self.key(|r| inst.read(r), EXEC).map_or(Owner::Top, |ek| {
                                            effective_owner(b, ek, &owner, &mut lanes_arrive)
                                        });
                                    let s0 = src.first().map_or(Owner::Top, |s| {
                                        op_owner(b, inst, s, &owner, &mut lanes_arrive)
                                    });
                                    let new_exec = combine_owner(f, s0, old_exec);
                                    if let Some(k) = dst_k {
                                        push_update(k, new_exec);
                                    }
                                    if let Some(k) = exec_out {
                                        push_update(k, new_exec);
                                    }
                                } else {
                                    let res = match op {
                                        "mov" => src.first().map_or(Owner::Top, |s| {
                                            op_owner(b, inst, s, &owner, &mut lanes_arrive)
                                        }),
                                        // `s_wqm` activates helper lanes of quads already running
                                        // block `b`, which execute block `b` alongside live lanes.
                                        "wqm" => src.first().map_or(Owner::Top, |s| {
                                            op_owner(b, inst, s, &owner, &mut lanes_arrive)
                                        }),
                                        "cselect" => {
                                            let a = src.first().map_or(Owner::Top, |s| {
                                                op_owner(b, inst, s, &owner, &mut lanes_arrive)
                                            });
                                            let c = src.get(1).map_or(Owner::Top, |s| {
                                                op_owner(b, inst, s, &owner, &mut lanes_arrive)
                                            });
                                            join_owner(a, c)
                                        }
                                        "cmov" => {
                                            let a = src.first().map_or(Owner::Top, |s| {
                                                op_owner(b, inst, s, &owner, &mut lanes_arrive)
                                            });
                                            let c = dst.as_ref().map_or(Owner::Top, |s| {
                                                op_owner(b, inst, s, &owner, &mut lanes_arrive)
                                            });
                                            join_owner(a, c)
                                        }
                                        "xor" => {
                                            let target = dst_k.or(exec_out);
                                            let cancelled = target.and_then(|k| {
                                                if !p.wave64 {
                                                    match self.xor_cancelled32(k.0)? {
                                                        HalfTerm::Value(r) if r != k.0 => {
                                                            Some(effective_owner(
                                                                b,
                                                                (r, r),
                                                                &owner,
                                                                &mut lanes_arrive,
                                                            ))
                                                        }
                                                        HalfTerm::Const(0) => Some(Owner::Empty),
                                                        HalfTerm::Const(_) => Some(Owner::Top),
                                                        _ => None,
                                                    }
                                                } else {
                                                    match (
                                                        self.xor_cancelled32(k.0),
                                                        self.xor_cancelled32(k.1),
                                                    ) {
                                                        (
                                                            Some(HalfTerm::Value(r0)),
                                                            Some(HalfTerm::Value(r1)),
                                                        ) if (r0, r1) != k => {
                                                            Some(effective_owner(
                                                                b,
                                                                (r0, r1),
                                                                &owner,
                                                                &mut lanes_arrive,
                                                            ))
                                                        }
                                                        (
                                                            Some(HalfTerm::Const(0)),
                                                            Some(HalfTerm::Const(0)),
                                                        ) => Some(Owner::Empty),
                                                        (
                                                            Some(HalfTerm::Const(_)),
                                                            Some(HalfTerm::Const(_)),
                                                        ) => Some(Owner::Top),
                                                        _ => None,
                                                    }
                                                }
                                            });
                                            cancelled.unwrap_or_else(|| {
                                                let a = src.first().map_or(Owner::Top, |s| {
                                                    op_owner(b, inst, s, &owner, &mut lanes_arrive)
                                                });
                                                let c = src.get(1).map_or(Owner::Top, |s| {
                                                    op_owner(b, inst, s, &owner, &mut lanes_arrive)
                                                });
                                                combine_owner(op, a, c)
                                            })
                                        }
                                        _ => {
                                            let a = src.first().map_or(Owner::Top, |s| {
                                                op_owner(b, inst, s, &owner, &mut lanes_arrive)
                                            });
                                            let c = src.get(1).map_or(Owner::Top, |s| {
                                                op_owner(b, inst, s, &owner, &mut lanes_arrive)
                                            });
                                            combine_owner(op, a, c)
                                        }
                                    };
                                    if let Some(k) = dst_k {
                                        push_update(k, res);
                                    }
                                    if let Some(k) = exec_out {
                                        push_update(k, res);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    for &(k_opt, o) in &updates[..n_updates] {
                        if let Some(k) = k_opt
                            && owner.get(&k).copied() != Some(o)
                        {
                            owner.insert(k, o);
                            changed = true;
                        }
                    }
                    // Any tracked key written by an unhandled instruction (e.g. `s_load`,
                    // `s_movk_i32`, `s_bfm`, `v_readfirstlane`) defaults to Top unless
                    // it is a known constant 0.
                    for &k in tracked {
                        if !updates[..n_updates].iter().any(|&(u, _)| u == Some(k)) {
                            let o = if self.const_u32(k.0) == Some(0)
                                && (!p.wave64 || self.const_u32(k.1) == Some(0))
                            {
                                Owner::Empty
                            } else {
                                Owner::Top
                            };
                            if owner.get(&k).copied() != Some(o) {
                                owner.insert(k, o);
                                changed = true;
                            }
                        }
                    }
                }
            }
            // Split-half keys in `self.masks` (wave64 only).
            for &(k, def_b) in &split_keys {
                let (r0, r1) = (self.unmov32(k.0), self.unmov32(k.1));
                let o = if (r0, r1) != k && owner.contains_key(&(r0, r1)) {
                    effective_owner(def_b, (r0, r1), &owner, &mut lanes_arrive)
                } else {
                    let o0 = half_owner(def_b, k.0, false, &owner, &mut lanes_arrive);
                    let o1 = half_owner(def_b, k.1, true, &owner, &mut lanes_arrive);
                    join_owner(o0, o1)
                };
                if owner.get(&k).copied() != Some(o) {
                    owner.insert(k, o);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
            if iter + 1 == max_iters {
                // Sound fallback if unconverged: mark remaining phis Top.
                for &(k, _, _) in &phi_keys {
                    owner.insert(k, Owner::Top);
                }
            }
        }

        let mut active = HashSet::new();
        for &k in self.masks.keys() {
            let def_b = self.def_block(k.0).unwrap_or(entry);
            let o = effective_owner(def_b, k, &owner, &mut lanes_arrive);
            let ok = match o {
                Owner::Empty => true,
                Owner::Block(u) => lanes_arrive(u, def_b),
                Owner::Top => false,
            };
            if ok {
                active.insert(k.0);
            }
        }
        (active, div_loops)
    }
}

const TOO_LARGE: ShaderError = ShaderError::Isa {
    offset: 0,
    reason: "lane conditions too large",
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir;

    /// A 22-layer parity diamond: 2^22 tree paths (past `MAX_MEET`, where
    /// `meet` answers "maybe") but ~60 diagram nodes, which the exact checks
    /// decide. (5485daf7)
    #[test]
    fn sat_under_atoms_and_implies_atom_handle_deep_diamonds() {
        let mut b = Bools::new();
        let mut parity = Bool::TRUE;
        for i in 0..22u32 {
            let x = b.atom(Atom::Lane(Value(i + 1)), i as usize);
            let y = b.atom(Atom::Lane(Value(i + 100)), i as usize);
            let eq = b.xor(x, y);
            parity = b.and(parity, eq);
        }
        let phi_atom = Atom::Phi(Value(999));
        let phi = b.atom(phi_atom, 50);
        let not_phi = b.not(phi);
        let deep = b.and(parity, not_phi);
        // (5485daf7's tree's `meet` gave up here; this tree's checks late
        // variables first and decides it: both must agree.)
        assert!(!b.meet(&[(deep, true), (phi, true)]));
        let fix_true = HashMap::from([(phi_atom, true)]);
        let fix_false = HashMap::from([(phi_atom, false)]);
        assert!(!b.sat_under_atoms(deep, true, &fix_true));
        assert!(b.sat_under_atoms(deep, true, &fix_false));
        assert!(b.implies_atom(deep, phi_atom, false));
        assert!(!b.implies_atom(deep, phi_atom, true));
        let other = Atom::Lane(Value(777));
        assert!(!b.implies_atom(deep, other, true));
        assert!(b.implies_atom(Bool::FALSE, phi_atom, true));
        assert!(!b.implies_atom(Bool::TRUE, phi_atom, true));
    }


    /// The traversal-loop shape `sat_with` exists for: a loop under an inner
    /// `if` (entry EXEC = J1 ∧ c) inside the then-side of an outer `if` whose
    /// else-side reads (guard = s ∧ ¬J2), with the mask joins J1 and J2 both
    /// equal to the then-mask M = s ∧ t. Free, the joins let the two meet;
    /// standing for M they can't.
    #[test]
    fn sat_with_substituted_joins_separates_then_and_else_lanes() {
        let mut b = Bools::new();
        let s = b.atom(Atom::Lane(Value(1)), 0);
        let t = b.atom(Atom::Lane(Value(2)), 0);
        let c = b.atom(Atom::Lane(Value(3)), 0);
        let d = b.atom(Atom::Lane(Value(4)), 0);
        let (j1_atom, j2_atom) = (Atom::Phi(Value(10)), Atom::Phi(Value(11)));
        let j1 = b.atom(j1_atom, 1);
        let j2 = b.atom(j2_atom, 2);
        let m = b.and(s, t);
        let entry = b.and(j1, c);
        let not_j2 = b.not(j2);
        let read = b.and(s, not_j2);
        let terms = [(read, true), (entry, true)];

        let none = HashMap::new();
        assert_eq!(b.sat_with(&terms, &none, 1 << 16), Some(true), "free joins can meet");
        let collapsed = HashMap::from([(j1_atom, Fact::Equals(m)), (j2_atom, Fact::Equals(m))]);
        assert_eq!(b.sat_with(&terms, &collapsed, 1 << 16), Some(false), "then vs else lanes");

        // If the else-side join only covered part of the then-mask (M ∧ d),
        // then-lanes with !d would also run the else-side: must overlap.
        let partial = b.and(m, d);
        let wrong = HashMap::from([(j1_atom, Fact::Equals(m)), (j2_atom, Fact::Equals(partial))]);
        assert_eq!(b.sat_with(&terms, &wrong, 1 << 16), Some(true));

        // Only "the join lies within M" for the else-side join proves nothing
        // about its complement: the else-side may still hold then-lanes.
        let within = HashMap::from([(j1_atom, Fact::Equals(m)), (j2_atom, Fact::WithinAny(vec![m]))]);
        assert_eq!(b.sat_with(&terms, &within, 1 << 16), Some(true));

        // A fact's atom only below the top of a term still counts.
        let not_s = b.not(s);
        let s_and_j1 = b.and(s, j1);
        let to_not_s = HashMap::from([(j1_atom, Fact::Equals(not_s))]);
        assert_eq!(b.sat_with(&[(s_and_j1, true)], &to_not_s, 1 << 16), Some(false));
        assert_eq!(b.sat_with(&[(s_and_j1, true)], &none, 1 << 16), Some(true));
    }


    /// `WithinAny`: a lane in the atom is in one of the listed conditions, so
    /// a term that needs the atom and excludes all of them can't hold; with
    /// one condition left open it can. Empty: the atom never holds.
    #[test]
    fn sat_with_within_any_rules_out_lanes_outside_every_edge() {
        let mut b = Bools::new();
        let e1 = b.atom(Atom::Lane(Value(1)), 0);
        let e2 = b.atom(Atom::Lane(Value(2)), 0);
        let j_atom = Atom::Phi(Value(10));
        let j = b.atom(j_atom, 1);
        let ne1 = b.not(e1);
        let ne2 = b.not(e2);
        let t = b.and(j, ne1);
        let outside_both = b.and(t, ne2);
        let facts = HashMap::from([(j_atom, Fact::WithinAny(vec![e1, e2]))]);
        assert_eq!(b.sat_with(&[(outside_both, true)], &facts, 1 << 16), Some(false));
        assert_eq!(b.sat_with(&[(t, true)], &facts, 1 << 16), Some(true));
        assert_eq!(b.sat_with(&[(outside_both, true)], &HashMap::new(), 1 << 16), Some(true));
        let never = HashMap::from([(j_atom, Fact::WithinAny(Vec::new()))]);
        assert_eq!(b.sat_with(&[(j, true)], &never, 1 << 16), Some(false));
        // Not holding is unconstrained.
        let nj = b.not(j);
        assert_eq!(b.sat_with(&[(nj, true)], &never, 1 << 16), Some(true));
    }


    /// `sat_with` answers `None`, never a guess, when its case splits run out;
    /// facts may chain (an equality naming another fact's atom).
    #[test]
    fn sat_with_refuses_rather_than_guesses() {
        let mut b = Bools::new();
        let s = b.atom(Atom::Lane(Value(1)), 0);
        let j1_atom = Atom::Phi(Value(10));
        let j2_atom = Atom::Phi(Value(11));
        let j1 = b.atom(j1_atom, 1);
        let j2 = b.atom(j2_atom, 2);
        let both = b.and(s, j1);
        assert_eq!(b.sat_with(&[(both, true)], &HashMap::new(), 0), None);
        assert_eq!(b.sat_with(&[(both, true)], &HashMap::new(), 2), Some(true));
        // j1 = j2 ∧ s and j2 = !s: j1 never holds.
        let not_s = b.not(s);
        let j2_and_s = b.and(j2, s);
        let chain = HashMap::from([
            (j1_atom, Fact::Equals(j2_and_s)),
            (j2_atom, Fact::Equals(not_s)),
        ]);
        assert_eq!(b.sat_with(&[(j1, true)], &chain, 1 << 16), Some(false));
        // Constant terms need no split at all.
        assert_eq!(b.sat_with(&[(Bool::TRUE, true)], &HashMap::new(), 0), Some(true));
        assert_eq!(b.sat_with(&[(Bool::TRUE, false)], &HashMap::new(), 0), Some(false));
    }


    const S_ENDPGM: u32 = 0xBF81_0000;

    fn build(words: &[u32], wave64: bool) -> Program {
        let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        ir::build(&code, wave64, 256).unwrap()
    }

    #[test]
    fn dead_ssa_values_keep_both_definition_namespaces() {
        let mut p = build(&[0xBE82_0380, S_ENDPGM], false);
        let v = Value(123);
        let mut dead = p.blocks[0].clone();
        dead.preds.clear();
        dead.phis.clear();
        dead.exit = Exit::End;
        dead.insts[0].writes = vec![(Reg::S(2), v)];
        p.blocks[0].phis.push(ir::Phi {
            reg: Reg::S(2),
            value: v,
            args: Vec::new(),
        });
        p.blocks.push(dead);
        let l = Lanes::new(&p).unwrap();
        assert_eq!(l.def_of(v), Some((1, 0)));
        assert_eq!(l.phi_of(v), Some((0, 0)));
        assert_eq!(l.def_block(v), Some(1));
        assert!(l.has_phi(v));
    }

    #[test]
    fn none_ssa_value_does_not_size_dense_table() {
        let mut p = build(&[0xBE82_0380, S_ENDPGM], false);
        p.inputs.push((Reg::S(2), Value(u32::MAX)));
        let l = Lanes::new(&p).unwrap();
        assert!(matches!(l.locs, DefTables::Sparse { .. }));
    }

    fn guarded(s: &Structured) -> usize {
        s.guards.iter().flatten().filter(|g| g.is_some()).count()
    }

    /// The search of [`Bools::meet`] with every case split made anew, as it
    /// was before [`Meets`].
    fn meet_anew(b: &Bools, mut all: Vec<(Bool, bool)>, budget: &mut usize) -> bool {
        let fails = |&(b, holds): &(Bool, bool)| b == if holds { Bool::FALSE } else { Bool::TRUE };
        if all.iter().any(fails) {
            return false;
        }
        all.retain(|&(b, _)| b != Bool::FALSE && b != Bool::TRUE);
        if all.is_empty() || *budget == 0 {
            return true;
        }
        *budget -= 1;
        let top = |x: Bool| b.nodes[x.0 as usize].0;
        let v = all.iter().map(|&(x, _)| top(x)).min().expect("not empty");
        [false, true].into_iter().any(|value| {
            let next = all
                .iter()
                .map(|&(x, holds)| {
                    let (lo, hi) = b.split(x, v);
                    (if value { hi } else { lo }, holds)
                })
                .collect();
            meet_anew(b, next, budget)
        })
    }

    #[test]
    fn a_search_that_remembers_answers_as_one_made_anew() {
        // Functions of 12 variables put together at random, and conditions
        // of two to five of them (repeats and constants among them), under
        // budgets that run out early, late and never: the answer, and where
        // no lane is found the budget left, are those of the search that
        // remembers nothing; with what one `Meets` gathered over all of
        // them, and with an empty one.
        let mut b = Bools::new();
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut random = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        let mut f: Vec<Bool> = (0..12).map(|i| b.atom(Atom::Constant(i + 2), 0)).collect();
        f.extend([Bool::FALSE, Bool::TRUE]);
        for _ in 0..120 {
            let (x, y) = (f[random(f.len())], f[random(f.len())]);
            let made = match random(4) {
                0 => b.and(x, y),
                1 => b.or(x, y),
                2 => b.xor(x, y),
                _ => b.not(x),
            };
            f.push(made);
        }
        let mut seen = Meets::default();
        let (mut none, mut some, mut gave_up) = (0, 0, 0);
        for _ in 0..1500 {
            let all: Vec<(Bool, bool)> = (0..2 + random(4))
                .map(|_| (f[random(f.len())], random(2) == 0))
                .collect();
            for budget in [0, 1, 2, 3, 5, 9, 20, 60, 250, 1000, MAX_MEET] {
                let mut left = budget;
                let anew = meet_anew(&b, all.clone(), &mut left);
                for fresh in [false, true] {
                    let mut empty = Meets::default();
                    let seen = if fresh { &mut empty } else { &mut seen };
                    let mut work = all
                        .iter()
                        .map(|&(x, holds)| x.0 << 1 | u32::from(holds))
                        .collect();
                    let mut mine = budget;
                    let found = b.meet_in(0, &mut work, &mut mine, seen);
                    assert_eq!(found, anew, "{all:?} within {budget}");
                    assert!(work.is_empty());
                    if !found {
                        assert_eq!(mine, left, "{all:?} within {budget}");
                    }
                }
                assert_eq!(b.meet_within(&all, budget, &mut seen), anew);
                if !anew {
                    none += 1;
                } else if meet_anew(&b, all.clone(), &mut usize::MAX.clone()) {
                    some += 1;
                } else {
                    gave_up += 1;
                }
            }
        }
        // All three outcomes came up, and searches were remembered.
        assert!(
            none > 100 && some > 100 && gave_up > 100,
            "{none} {some} {gave_up}"
        );
        assert!(seen.none.len() > 100);
    }

    #[test]
    fn divergent_if_becomes_a_lane_branch() {
        let p = build(
            &[
                0x7D84_0080, // v_cmp_eq_u32 vcc, 0, v0
                0xBE80_3C6A, // s_and_saveexec_b32 s0, vcc_lo
                0xBF88_0001, // s_cbranch_execz -> 16
                0x7E02_0280, // v_mov_b32 v1, 0
                0x887E_007E, // 16: s_or_b32 exec_lo, exec_lo, s0
                0x7E04_0280, // v_mov_b32 v2, 0
                S_ENDPGM,
            ],
            false,
        );
        let s = structure(&p).unwrap();
        let LaneExit::Branch {
            when,
            taken: 2,
            not_taken: 1,
        } = s.exits[0]
        else {
            panic!("{:?}", s.exits)
        };
        // Skipped exactly where the compare fails.
        let cmp = p.blocks[0].insts[0].write(Reg::S(VCC)).unwrap();
        assert_eq!(
            s.bools.node(when),
            Some((Atom::Lane(cmp), Bool::TRUE, Bool::FALSE))
        );
        assert_eq!(guarded(&s), 0, "{:?}", s.guards);
    }

    #[test]
    fn exec_narrowed_without_a_branch_leaves_a_guard() {
        let p = build(
            &[
                0x7DA4_0080, // v_cmpx_eq_u32 exec, 0, v0
                0x7E02_0280, // v_mov_b32 v1, 0
                S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        assert_eq!(s.guards[0][0], None, "the compare runs in every lane");
        let g = s.guards[0][1].expect("guard");
        assert!(matches!(s.bools.support(g)[..], [Atom::Lane(_)]));
    }

    #[test]
    fn guards_follow_exec_and_block_reachability() {
        let p = build(
            &[
                0x7DA4_0080, // v_cmpx_eq_u32 exec, 0, v0
                0x7E02_0280, // v_mov_b32 v1, 0
                0x7E04_0280, // v_mov_b32 v2, 0
                0xBF88_0005, // s_cbranch_execz -> end
                0x7E06_0280, // v_mov_b32 v3, 0
                0x7DA4_0880, // v_cmpx_eq_u32 exec, 0, v4
                0x7E06_0280, // v_mov_b32 v3, 0
                0xBE82_0480, // s_mov_b64 s[2:3], 0
                0x7E0A_0280, // v_mov_b32 v5, 0
                S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        let lane = |block: usize, i: usize| {
            Atom::Lane(p.blocks[block].insts[i].write(Reg::S(EXEC)).unwrap())
        };
        let a = s.guards[0][1].unwrap();
        let b = s.guards[1][2].unwrap();
        assert_eq!(s.bools.node(a), Some((lane(0, 0), Bool::FALSE, Bool::TRUE)));
        assert_eq!(s.guards[0], [None, Some(a), Some(a), None]);
        // The fallthrough already implies the first compare. Only the second
        // compare needs testing, and the scalar move never needs a guard.
        assert_eq!(s.bools.node(b), Some((lane(1, 1), Bool::FALSE, Bool::TRUE)));
        assert_eq!(s.guards[1], [None, None, Some(b), None, Some(b)]);
    }

    #[test]
    fn divergent_loop_exits_per_lane() {
        let p = build(
            &[
                0xBE82_0480, // s_mov_b64 s[2:3], 0
                0x4A00_0081, // 4: v_add_nc_u32 v0, 1, v0
                0x7D84_0080, // v_cmp_eq_u32 vcc, 0, v0
                0x8882_026A, // s_or_b64 s[2:3], vcc, s[2:3]
                0x8AFE_027E, // s_andn2_b64 exec, exec, s[2:3]
                0xBF89_FFFB, // s_cbranch_execnz -> 4
                0x88FE_027E, // s_or_b64 exec, exec, s[2:3]
                0x7E02_0280, // v_mov_b32 v1, 0
                S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        assert_eq!(guarded(&s), 0, "{:?}", s.guards);
        let LaneExit::Branch {
            when,
            taken: 1,
            not_taken: 2,
        } = s.exits[1]
        else {
            panic!("{:?}", s.exits)
        };
        // Back while the lane's compare fails.
        assert!(matches!(
            s.bools.node(when),
            Some((Atom::Lane(_), Bool::TRUE, Bool::FALSE))
        ));
    }

    /// `s_cselect` on the SCC a lane loop ended with (the blend-shape skinning
    /// programs): the loop is left when no lane remains, so the select takes
    /// its second operand; it was a uniform atom whose value no lane has.
    #[test]
    fn a_select_on_the_condition_a_lane_loop_ended_with_takes_its_second_operand() {
        let cnd = 256 | (256 << 9) | (3 << 18);
        let p = build(
            &[
                0xBE83_037E, // 0: s_mov_b32 s3, exec_lo
                0xBE9C_037E, // s_mov_b32 s28, exec_lo
                0x7E3A_0507, // 8: v_readfirstlane_b32 s29, v7
                0x7DA4_0E1D, // v_cmpx_eq_u32 exec_lo, s29, v7
                0xBE9C_471C, // s_andn2_wrexec_b32 s28, s28
                0xBF89_FFFC, // s_cbranch_execnz -> 8
                0xBEFE_0303, // s_mov_b32 exec_lo, s3
                0x8503_807E, // s_cselect_b32 s3, exec_lo, 0
                0xD501_0001,
                cnd, // v_cndmask_b32 v1, v0, v0, s3
                S_ENDPGM,
            ],
            false,
        );
        let s = structure(&p).unwrap();
        let select = p
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find(|i| i.name() == "s_cselect_b32")
            .expect("the select");
        let mask = select.write(Reg::S(3)).unwrap();
        assert_eq!(s.masks.get(&mask), Some(&Bool::FALSE));
    }

    #[test]
    fn scalar_branches_stay_uniform() {
        let p = build(
            &[
                0xBF06_0100, // s_cmp_eq_u32 s0, s1
                0xBF85_0001, // s_cbranch_scc1 -> 12
                0x7E02_0280, // v_mov_b32 v1, 0
                S_ENDPGM,    // 12
            ],
            true,
        );
        let s = structure(&p).unwrap();
        let LaneExit::Branch { when, .. } = s.exits[0] else {
            panic!()
        };
        assert!(matches!(s.bools.support(when)[..], [Atom::Uniform(_)]));
        assert_eq!(guarded(&s), 0);
    }

    #[test]
    fn a_mask_whose_high_dword_is_rewritten_is_not_the_compare() {
        for reader in [
            0x0202_0480, // v_cndmask_b32 v1, 0, v2, vcc
            0x5002_0480, // v_add_co_ci_u32 v1, vcc, 0, v2, vcc
        ] {
            let p = build(
                &[
                    0x7D84_0080, // v_cmp_eq_u32 vcc, 0, v0
                    0xBEEB_0380, // s_mov_b32 vcc_hi, 0
                    reader,
                    S_ENDPGM,
                ],
                true,
            );
            let s = structure(&p).unwrap();
            let lo = p.blocks[0].insts[2].read(Reg::S(VCC)).unwrap();
            assert_eq!(p.blocks[0].insts[0].write(Reg::S(VCC)), Some(lo));
            // The reader sees (compare low dword, 0): lanes 32-63 are clear.
            // The mask exported for that low dword must not be the compare.
            assert_ne!(
                s.masks.get(&lo).and_then(|&m| s.bools.node(m)),
                Some((Atom::Lane(lo), Bool::FALSE, Bool::TRUE)),
                "{reader:#x}: vcc_hi was zeroed after the compare"
            );
        }
    }

    #[test]
    fn split_scalar_copies_across_a_branch_preserve_both_words_of_a_wave64_mask() {
        for (high, intact) in [(0xBE83_036B, true), (0xBE83_036A, false)] {
            let p = build(
                &[
                    0x7D84_0080, // v_cmp_eq_u32 vcc, 0, v0
                    0xBE84_046A, // s_mov_b64 s[4:5], vcc
                    0xBF06_0100, // s_cmp_eq_u32 s0, s1
                    0xBF85_0004, // s_cbranch_scc1 -> join at 32
                    0xBE82_036A, // s_mov_b32 s2, vcc_lo
                    high,        // s_mov_b32 s3, vcc_hi (or vcc_lo)
                    0xBE84_0302, // s_mov_b32 s4, s2
                    0xBE85_0303, // s_mov_b32 s5, s3
                    0xBEFE_0404, // s_mov_b64 exec, s[4:5]
                    0x7E02_0280, // v_mov_b32 v1, 0
                    S_ENDPGM,
                ],
                true,
            );
            let s = structure(&p).unwrap();
            let compare = p.blocks[0].insts[0].write(Reg::S(VCC)).unwrap();
            let restored = p.blocks[2].insts[0].write(Reg::S(EXEC)).unwrap();
            assert_eq!(s.masks.get(&restored) == s.masks.get(&compare), intact);
        }
    }

    #[test]
    fn a_mask_joined_over_a_back_edge_with_a_rewritten_high_dword_is_not_the_compare() {
        let p = build(
            &[
                0x7D84_0080, // v_cmp_eq_u32 vcc, 0, v0
                0x0202_0480, // 4: v_cndmask_b32 v1, 0, v2, vcc
                0x7D84_0280, // v_cmp_eq_u32 vcc, 0, v1
                0xBEEB_0380, // s_mov_b32 vcc_hi, 0
                0xBF85_FFFC, // s_cbranch_scc1 -> 4
                S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        // The select reads the loop header's join; over the back edge it
        // takes (compare low dword, 0), which only the join sees.
        let lo = p.blocks[1].insts[1].write(Reg::S(VCC)).unwrap();
        assert_ne!(
            s.masks.get(&lo).and_then(|&m| s.bools.node(m)),
            Some((Atom::Lane(lo), Bool::FALSE, Bool::TRUE))
        );
    }

    #[test]
    fn irreducible_loops_are_split() {
        let p = build(
            &[
                0xBF06_0100, // s_cmp_eq_u32 s0, s1
                0xBF85_0001, // s_cbranch_scc1 -> 12, into the loop's middle
                0x8002_8102, // 8: s_add_u32 s2, s2, 1
                0xBF84_FFFE, // 12: s_cbranch_scc0 -> 8
                S_ENDPGM,
            ],
            false,
        );
        // The loop keeps 12 as its header; the entry into 8 gets a copy of it.
        let copy = &p.blocks[4];
        assert_eq!((copy.offset, copy.exit), (8, ir::Exit::Jump(2)));
        assert_eq!(p.blocks[0].exit.successors(), [2, 4]);
        assert_eq!(p.blocks[1].preds, [2]);
        assert!(structure(&p).is_ok());
    }

    #[test]
    fn mask_phi_joining_constant_and_compare_records_edge_bools() {
        let cnd = 258 | (259 << 9) | (2 << 18);
        let p = build(
            &[
                0xBF06_8000, // 0: s_cmp_eq_u32 s0, 0
                0xBF85_0002, // 4: s_cbranch_scc1 -> 16
                0xBE82_0380, // 8: s_mov_b32 s2, 0
                0xBF82_0002, // 12: s_branch -> 24
                0xD4C2_0002,
                0x0002_0080, // 16: v_cmp_eq_u32 s2, 0, v0
                0xD501_0001,
                cnd, // 24: v_cndmask_b32 v1, v2, v3, s2
                S_ENDPGM,
            ],
            false,
        );
        let s = structure(&p).unwrap();
        let phi = p
            .blocks
            .iter()
            .flat_map(|b| &b.phis)
            .find(|phi| phi.reg == Reg::S(2))
            .expect("mask phi for s2");
        assert_eq!(
            s.masks.get(&phi.value).and_then(|&m| s.bools.node(m)),
            Some((Atom::Phi(phi.value), Bool::FALSE, Bool::TRUE))
        );
        let edges = &s.phi_masks[&phi.value];
        assert_eq!(edges.len(), 2);
        assert!(edges.contains(&Bool::FALSE), "{edges:?}");
        assert!(
            edges
                .iter()
                .any(|&e| matches!(s.bools.support(e)[..], [Atom::Lane(_)])),
            "{edges:?}"
        );
    }

    #[test]
    fn loop_mask_accumulator_from_zero_tracks_phi_and_edges() {
        let cnd = 258 | (259 << 9) | (2 << 18);
        let p = build(
            &[
                0xBE82_0480, // 0: s_mov_b64 s[2:3], 0
                0xBE84_0380, // 4: s_mov_b32 s4, 0
                0xD501_0001,
                cnd,         // 8: v_cndmask_b32 v1, v2, v3, s[2:3]
                0x7D84_0080, // 16: v_cmp_eq_u32 vcc, 0, v0
                0x8882_026A, // 20: s_or_b64 s[2:3], vcc, s[2:3]
                0x8004_8104, // 24: s_add_u32 s4, s4, 1
                0xBF0A_8404, // 28: s_cmp_lt_u32 s4, 4
                0xBF85_FFF9, // 32: s_cbranch_scc1 -> 8
                0xD501_0004,
                cnd, // 36: v_cndmask_b32 v4, v2, v3, s[2:3]
                S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        let phi = p
            .blocks
            .iter()
            .flat_map(|b| &b.phis)
            .find(|phi| phi.reg == Reg::S(2))
            .expect("loop mask phi for s[2:3]");
        assert!(s.masks.contains_key(&phi.value));
        let edges = &s.phi_masks[&phi.value];
        assert_eq!(edges.len(), 2);
        assert!(edges.contains(&Bool::FALSE), "{edges:?}");
        assert!(edges.iter().any(|&e| {
            let sup = s.bools.support(e);
            sup.contains(&Atom::Phi(phi.value)) && sup.iter().any(|a| matches!(a, Atom::Lane(_)))
        }));
    }

    #[test]
    fn loop_mask_phi_reset_to_constant_on_back_edge() {
        let cnd = 258 | (259 << 9) | (2 << 18);
        let p = build(
            &[
                0xD4C2_0002,
                0x0002_0080, // 0: v_cmp_eq_u32 s2, 0, v0
                0xBE84_0380, // 8: s_mov_b32 s4, 0
                0xD501_0001,
                cnd,         // 12: v_cndmask_b32 v1, v2, v3, s2
                0xBE82_0380, // 20: s_mov_b32 s2, 0
                0x8004_8104, // 24: s_add_u32 s4, s4, 1
                0xBF0A_8404, // 28: s_cmp_lt_u32 s4, 4
                0xBF85_FFFA, // 32: s_cbranch_scc1 -> 12
                S_ENDPGM,
            ],
            false,
        );
        let s = structure(&p).unwrap();
        let phi = p
            .blocks
            .iter()
            .flat_map(|b| &b.phis)
            .find(|phi| phi.reg == Reg::S(2))
            .expect("loop mask phi for s2");
        assert!(s.masks.contains_key(&phi.value));
        let edges = &s.phi_masks[&phi.value];
        assert_eq!(edges.len(), 2);
        assert!(edges.contains(&Bool::FALSE), "{edges:?}");
        assert!(
            edges
                .iter()
                .any(|&e| matches!(s.bools.support(e)[..], [Atom::Lane(_)])),
            "{edges:?}"
        );
    }

    #[test]
    fn bools_implies_disjoint_given_and_gc_preserve_truth_tables() {
        let mut b = Bools::new();
        let mut state = 0x243F_6A88_85A3_08D3_u64;
        let mut random = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        let vars: Vec<Bool> = (0..10).map(|i| b.atom(Atom::Constant(i + 2), 0)).collect();
        let mut f = vars.clone();
        f.extend([Bool::FALSE, Bool::TRUE]);
        for _ in 0..80 {
            let (x, y) = (f[random(f.len())], f[random(f.len())]);
            let made = match random(6) {
                0 => b.and(x, y),
                1 => b.or(x, y),
                2 => b.xor(x, y),
                3 => b.andn2(x, y),
                4 => b.orn2(x, y),
                _ => b.not(x),
            };
            f.push(made);
        }
        let eval = |bools: &Bools, mut node: Bool, mask: u32| -> bool {
            loop {
                let (v, lo, hi) = bools.nodes[node.0 as usize];
                if v == TERMINAL {
                    return node == Bool::TRUE;
                }
                node = if (mask >> v) & 1 != 0 { hi } else { lo };
            }
        };
        for _ in 0..400 {
            let (x, y) = (f[random(f.len())], f[random(f.len())]);
            let before = b.nodes.len();
            let imp = b.implies(x, y);
            let disj = b.disjoint(x, y);
            assert_eq!(
                b.nodes.len(),
                before,
                "implies/disjoint must allocate 0 nodes"
            );
            let mut truth_imp = true;
            let mut truth_disj = true;
            for m in 0..(1u32 << 10) {
                let vx = eval(&b, x, m);
                let vy = eval(&b, y, m);
                if vx && !vy {
                    truth_imp = false;
                }
                if vx && vy {
                    truth_disj = false;
                }
            }
            assert_eq!(imp, truth_imp);
            assert_eq!(disj, truth_disj);
            let g = b.given(x, y);
            for m in 0..(1u32 << 10) {
                if eval(&b, y, m) {
                    assert_eq!(eval(&b, g, m), eval(&b, x, m));
                }
            }
        }
        // Dead temporary BDDs are reclaimed by `gc_remap` while preserving live roots.
        let live: Vec<Bool> = f[..20].to_vec();
        let expected: Vec<Vec<bool>> = live
            .iter()
            .map(|&r| (0..(1u32 << 10)).map(|m| eval(&b, r, m)).collect())
            .collect();
        for _ in 0..400 {
            let (x, y) = (f[random(f.len())], f[random(f.len())]);
            let _ = b.xor(x, y);
        }
        let before_gc = b.nodes.len();
        let remap = b.gc_remap(&live);
        assert!(b.nodes.len() < before_gc);
        for (idx, &old) in live.iter().enumerate() {
            let new = remap[old.0 as usize];
            for m in 0..(1u32 << 10) {
                assert_eq!(eval(&b, new, m), expected[idx][m as usize]);
            }
        }
    }

    #[test]
    fn wave64_split_half_masks_and_cmov_and_multiblock_phis_are_tracked() {
        // 1. Two `s_mov_b32` halves copying a wave64 compare (as `ir::unspill` emits).
        let p = build(
            &[
                0xD4C20002, 0x02020080, // v_cmp_eq_u32_e64 s[2:3], 0, v0
                0xBE840302, // s_mov_b32 s4, s2
                0xBE850303, // s_mov_b32 s5, s3
                0xD5010001, 0x00120702, // v_cndmask_b32_e64 v1, v2, v3, s[4:5]
                S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        let cmp = p.blocks[0].insts[0].write(Reg::S(2)).unwrap();
        let lo = p.blocks[0].insts[3].read(Reg::S(4)).unwrap();
        let hi = p.blocks[0].insts[3].read(Reg::S(5)).unwrap();
        let m = s
            .mask_bits(lo, Some(hi))
            .expect("tracked split s_mov_b32 pair");
        assert_eq!(
            s.bools.node(m),
            Some((Atom::Lane(cmp), Bool::FALSE, Bool::TRUE))
        );

        // 2. Two `s_mov_b32` zeroing a 64-bit mask -> Bool::FALSE (no Atom::Opaque).
        let p = build(
            &[0xBE840380, 0xBE850380, 0x87FE047E, 0x7E020287, S_ENDPGM],
            true,
        );
        let s = structure(&p).unwrap();
        assert_eq!(s.guards[0][3], Some(Bool::FALSE));

        // 3. Half-wise `s_and_b32` combining two wave64 compares -> exact AND of both lanes.
        let p = build(
            &[
                0xD4C20002, 0x02020080, // v_cmp_eq_u32_e64 s[2:3], 0, v0
                0xD4C20004, 0x02020281, // v_cmp_eq_u32_e64 s[4:5], 1, v1
                0x87060402, // s_and_b32 s6, s2, s4
                0x87070503, // s_and_b32 s7, s3, s5
                0xD5010002, 0x001A0300, // v_cndmask_b32_e64 v2, v0, v1, s[6:7]
                S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        let lo = p.blocks[0].insts[4].read(Reg::S(6)).unwrap();
        let hi = p.blocks[0].insts[4].read(Reg::S(7)).unwrap();
        let m = s
            .mask_bits(lo, Some(hi))
            .expect("tracked half-wise s_and_b32");
        let sup = s.bools.support(m);
        assert!(sup.iter().all(|a| matches!(a, Atom::Lane(_))), "{sup:?}");
        assert_eq!(sup.len(), 2);

        // 4. `s_cmov_b64` conditionally overwriting a compare mask with 0.
        let p = build(
            &[
                0xD4C20002, 0x02020080, // v_cmp_eq_u32_e64 s[2:3], 0, v0
                0xBF068000, // s_cmp_eq_u32 s0, 0
                0xBE820680, // s_cmov_b64 s[2:3], 0
                0xD5010001, 0x000A0702, // v_cndmask_b32_e64 v1, v2, v3, s[2:3]
                S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        let lo = p.blocks[0].insts[3].read(Reg::S(2)).unwrap();
        let hi = p.blocks[0].insts[3].read(Reg::S(3)).unwrap();
        let m = s.mask_bits(lo, Some(hi)).expect("tracked s_cmov_b64");
        let sup = s.bools.support(m);
        assert!(
            sup.iter().any(|a| matches!(a, Atom::Lane(_)))
                && sup.iter().any(|a| matches!(a, Atom::Uniform(_))),
            "{sup:?}"
        );
        assert!(!sup.iter().any(|a| matches!(a, Atom::Opaque(_, _))));

        // 5. Multi-block phi join: low dword phi in outer merge, high dword phi in inner merge.
        let p = build(
            &[
                0xBF068000, 0xBF850003, 0xD4C20002, 0x02020080, 0xBF820002, 0xD4C20002, 0x02020081,
                0xBF068001, 0xBF850001, 0xBE830380, 0xD5010001, 0x000A0702, S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        let cnd = p
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find(|i| i.name() == "v_cndmask_b32")
            .unwrap();
        let lo = cnd.read(Reg::S(2)).unwrap();
        let hi = cnd.read(Reg::S(3)).unwrap();
        let m = s.mask_bits(lo, Some(hi)).expect("multi-block phi mask");
        let sup = s.bools.support(m);
        assert!(sup.iter().any(|a| matches!(a, Atom::Phi(_))), "{sup:?}");
        assert!(
            !sup.iter().any(|a| matches!(a, Atom::Opaque(_, _))),
            "{sup:?}"
        );
    }

    #[test]
    fn active_soundness_in_divergent_loops_and_completeness_at_block_entries() {
        // 1. Divergent loop with `s_not_b64` and loop-carried accumulator `s[2:3]`:
        // neither `s_not_b64` nor the accumulator inside the loop may be in `active`,
        // while `vcc` inside the loop and restored `exec` after the loop ARE active.
        let p = build(
            &[
                0xBE820480, // s_mov_b64 s[2:3], 0
                0x4A000081, // L_loop: v_add_nc_u32 v0, 1, v0
                0x7D840080, // v_cmp_eq_u32 vcc, 0, v0
                0xBE84086A, // s_not_b64 s[4:5], vcc
                0x88826A02, // s_or_b64 s[2:3], s[2:3], vcc
                0x8AFE6A7E, // s_andn2_b64 exec, exec, vcc
                0xBF89FFFA, // s_cbranch_execnz L_loop
                0x88FE027E, // s_or_b64 exec, exec, s[2:3]
                0x7E020280, // v_mov_b32 v1, 0
                S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        let loop_blk = &p.blocks[1];
        let vcc = loop_blk.insts[1].write(Reg::S(VCC)).unwrap();
        let not_vcc = loop_blk.insts[2].write(Reg::S(4)).unwrap();
        let acc_step = loop_blk.insts[3].write(Reg::S(2)).unwrap();
        let exit_exec = p.blocks[2].insts[0].write(Reg::S(EXEC)).unwrap();
        assert!(s.active.contains(&vcc), "vcc in loop is active");
        assert!(
            !s.active.contains(&not_vcc),
            "s_not_b64 in divergent loop must NOT be active"
        );
        assert!(
            !s.active.contains(&acc_step),
            "loop-carried accumulator inside divergent loop must NOT be active"
        );
        assert!(
            s.active.contains(&exit_exec),
            "restored exec after divergent loop reconvergence IS active"
        );

        // 2. `s_and_b64 s[6:7], s[8:9], exec` at the start of a block before any EXEC read
        // (previously missed because `now` started as `None` at each block).
        let p = build(
            &[0xBF068000, 0xBF850002, 0x87867E08, 0x7E020281, S_ENDPGM],
            true,
        );
        let s = structure(&p).unwrap();
        let and_mask = p.blocks[1].insts[0].write(Reg::S(6)).unwrap();
        assert!(
            s.active.contains(&and_mask),
            "s_and_b64 with exec at block entry is active"
        );

        // 3. Acyclic divergent `if` merge phi joining 0 and a compare in the `then` branch.
        let p = build(
            &[
                0xBE840480, 0x7D840080, 0xBE82246A, 0xBF880002, 0xD4C20004, 0x02020281, 0x88FE027E,
                0xBE861004, S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        let phi = p.blocks[2]
            .phis
            .iter()
            .find(|ph| ph.reg == Reg::S(4))
            .unwrap();
        assert!(
            s.active.contains(&phi.value),
            "reconverged phi(0, vcc_in_then) is active"
        );
    }

    #[test]
    fn constant_bitmask_exec_ops_fold_and_non_constant_stay_opaque() {
        // Accepted: wave64 `s_bfm_b64`, `s_bitreplicate_b64_b32`, `s_brev_b64`,
        // and split `s_brev_b32 exec_lo` + `s_mov_b32 exec_hi`.
        for (words, want) in [
            (
                vec![0x92FE_8090, 0x7E02_0280, S_ENDPGM],
                0x0000_0000_0000_FFFFu64,
            ), // s_bfm_b64 exec, 16, 0
            (
                vec![0x92FE_A0A0, 0x7E02_0280, S_ENDPGM],
                0xFFFF_FFFF_0000_0000u64,
            ), // s_bfm_b64 exec, 32, 32
            (vec![0x92FE_BF81, 0x7E02_0280, S_ENDPGM], 1u64 << 63), // s_bfm_b64 exec, 1, 63
            (
                vec![0xBEFE_3BFF, 0x0F0F_0F0F, 0x7E02_0280, S_ENDPGM],
                0x00FF_00FF_00FF_00FFu64, // s_bitreplicate_b64_b32 exec, 0x0f0f0f0f
            ),
            (vec![0xBEFE_0C81, 0x7E02_0280, S_ENDPGM], 1u64 << 63), // s_brev_b64 exec, 1
            (
                vec![0xBEFE_0BD0, 0xBEFF_0380, 0x7E02_0280, S_ENDPGM],
                0x0000_0000_0FFF_FFFFu64, // s_brev_b32 exec_lo, -16; s_mov_b32 exec_hi, 0
            ),
        ] {
            let p = build(&words, true);
            let s = structure(&p).unwrap();
            let vmov_idx = p.blocks[0].insts.len() - 2;
            let g = s.guards[0][vmov_idx].expect("constant partial EXEC leaves a guard");
            assert_eq!(
                s.bools.node(g),
                Some((Atom::Constant(want), Bool::FALSE, Bool::TRUE)),
                "words={words:#x?}"
            );
            let exec_lo = p.blocks[0].insts[vmov_idx].read(Reg::S(EXEC)).unwrap();
            let exec_hi = p.blocks[0].insts[vmov_idx].read(Reg::S(EXEC + 1)).unwrap();
            assert_eq!(s.mask_bits(exec_lo, Some(exec_hi)), Some(g));
            assert!(
                !s.active.contains(&exec_lo),
                "non-zero constant EXEC mask must not be marked active"
            );
        }

        // Accepted: wave32 `s_bfm_b32` and `s_brev_b32`.
        for (words, want) in [
            (vec![0x927E_8090, 0x7E02_0280, S_ENDPGM], 0x0000_FFFFu64), // s_bfm_b32 exec_lo, 16, 0
            (vec![0xBEFE_0BD0, 0x7E02_0280, S_ENDPGM], 0x0FFF_FFFFu64), // s_brev_b32 exec_lo, -16
        ] {
            let p = build(&words, false);
            let s = structure(&p).unwrap();
            let g = s.guards[0][1].expect("constant partial EXEC leaves a guard");
            assert_eq!(
                s.bools.node(g),
                Some((Atom::Constant(want), Bool::FALSE, Bool::TRUE))
            );
        }

        // Near-refused: non-constant operands must stay Atom::Opaque, never fold to a constant.
        for (words, wave64) in [
            (vec![0x92FE_8000, 0x7E02_0280, S_ENDPGM], true), // s_bfm_b64 exec, s0, 0
            (vec![0xBEFE_3B00, 0x7E02_0280, S_ENDPGM], true), // s_bitreplicate_b64_b32 exec, s0
            (vec![0xBEFE_0C00, 0x7E02_0280, S_ENDPGM], true), // s_brev_b64 exec, s[0:1]
            (vec![0xBEFE_0B00, 0x7E02_0280, S_ENDPGM], false), // s_brev_b32 exec_lo, s0
            (vec![0x997E_8100, 0x7E02_0280, S_ENDPGM], false), // s_pack_ll_b32_b16 exec_lo, s0, 1
        ] {
            let p = build(&words, wave64);
            let s = structure(&p).unwrap();
            let g = s.guards[0][1].expect("opaque EXEC leaves a guard");
            assert!(
                matches!(
                    s.bools.node(g),
                    Some((Atom::Opaque(_, _), Bool::FALSE, Bool::TRUE))
                ),
                "non-constant op must remain Opaque, got {:?}",
                s.bools.node(g)
            );
        }

        // Accepted: constant `s_pack_{ll,lh,hh}_b32_b16` on EXEC (wave64 split and wave32).
        let p = build(&[0x997E_8181, 0x997F_8181, 0x7E02_0280, S_ENDPGM], true);
        let s = structure(&p).unwrap();
        assert_eq!(
            s.bools.node(s.guards[0][2].unwrap()),
            Some((
                Atom::Constant(0x0001_0001_0001_0001),
                Bool::FALSE,
                Bool::TRUE
            ))
        );
        for (words, want) in [
            (
                vec![0x99FE_FF81, 0x0002_0000, 0x7E02_0280, S_ENDPGM],
                0x0002_0001u64,
            ), // s_pack_lh_b32_b16 exec_lo, 1, 0x20000
            (
                vec![0x9A7E_FFFF, 0x0003_0000, 0x7E02_0280, S_ENDPGM],
                0x0003_0003u64,
            ), // s_pack_hh_b32_b16 exec_lo, 0x30000, 0x30000
        ] {
            let p = build(&words, false);
            let s = structure(&p).unwrap();
            assert_eq!(
                s.bools.node(s.guards[0][1].unwrap()),
                Some((Atom::Constant(want), Bool::FALSE, Bool::TRUE))
            );
        }
    }

    #[test]
    fn meet_seen_proves_late_variable_contradiction_under_large_reach() {
        // Build a deep parity-like reachability BDD over 20 early variables so
        // splitting on early variables alone would exhaust MAX_MEET, then add
        // late-born waterfall masks (`remaining`, `selected = remaining & lane`,
        // `retry = remaining & !selected`) whose local relationships are
        // unsatisfiable independently of `reach`.
        let mut b = Bools::new();
        let mut reach = Bool::FALSE;
        for i in 0..20u32 {
            let v = b.atom(Atom::Lane(Value(i + 1)), i as usize);
            reach = b.xor(reach, v);
        }
        let remaining = b.atom(Atom::Phi(Value(100)), 200);
        let cmpx = b.atom(Atom::Lane(Value(101)), 200);
        let selected = b.and(remaining, cmpx);
        let retry = b.andn2(remaining, selected);

        let mut seen = Meets::default();
        // Pairwise: `selected => remaining`, `retry => remaining`, `retry & selected == 0`.
        assert!(!b.meet_seen(
            &[(reach, true), (selected, true), (remaining, false)],
            &mut seen
        ));
        assert!(!b.meet_seen(
            &[(reach, true), (retry, true), (remaining, false)],
            &mut seen
        ));
        assert!(!b.meet_seen(&[(reach, true), (retry, true), (selected, true)], &mut seen));
        // 3-way late subset: `remaining & !selected & !retry == 0`.
        assert!(!b.meet_seen(
            &[
                (reach, true),
                (remaining, true),
                (selected, false),
                (retry, false)
            ],
            &mut seen
        ));
        // Near-refused (satisfiable): `reach & remaining & !selected` CAN hold
        // (lanes still waiting for the next waterfall iteration).
        assert!(b.meet_seen(
            &[(reach, true), (remaining, true), (selected, false)],
            &mut seen
        ));
        // Pairwise `covers`: `!remaining & !(!remaining) == 0`.
        let not_rem = b.not(remaining);
        assert!(!b.meet_seen(
            &[(reach, true), (remaining, false), (not_rem, false)],
            &mut seen
        ));
        // Shared early top variable (exhausts MAX_MEET in `meet_in` over the
        // 20-variable parity prefix, then settled by bounded pairwise fallback):
        // `(reach & selected) => (reach & remaining)`, while `(reach & remaining) & !(reach & selected)` is SAT.
        let r_sel = b.and(reach, selected);
        let r_rem = b.and(reach, remaining);
        assert!(!b.meet_seen(&[(r_sel, true), (r_rem, false)], &mut seen));
        assert!(b.meet_seen(&[(r_rem, true), (r_sel, false)], &mut seen));
    }

    #[test]
    fn three_xor_register_swap_preserves_mask_and_active_without_tainting_data() {
        // Wave32 3-XOR swap between compare mask `s2` and non-mask data `s4`:
        //   v_cmp_eq_u32_e64 s2, 0, v0
        //   s_xor_b32 s4, s4, s2
        //   s_xor_b32 s2, s4, s2   (now holds original s4: must NOT enter `s.masks`)
        //   s_xor_b32 s4, s4, s2   (now holds original s2: exact Lane mask & active)
        //   v_cndmask_b32_e64 v1, v2, v3, s4
        //   s_endpgm
        let w32 = [
            0xD4C2_0002,
            0x0202_0080,
            0x8904_0204,
            0x8902_0204,
            0x8904_0204,
            0xD501_0001,
            0x0012_0702,
            S_ENDPGM,
        ];
        let p = build(&w32, false);
        let s = structure(&p).unwrap();
        let cmp_val = p.blocks[0].insts[0].write(Reg::S(2)).unwrap();
        let data_swapped = p.blocks[0].insts[2].write(Reg::S(2)).unwrap();
        let mask_swapped = p.blocks[0].insts[3].write(Reg::S(4)).unwrap();
        assert!(
            !s.masks.contains_key(&data_swapped),
            "swapped non-mask data must not be tainted into Structured.masks"
        );
        assert!(s.masks.contains_key(&cmp_val));
        assert_eq!(
            s.masks.get(&mask_swapped),
            s.masks.get(&cmp_val),
            "swapped mask must keep exact compare formula"
        );
        assert!(
            s.active.contains(&mask_swapped),
            "swapped mask must stay in Structured.active"
        );

        // Wave64 3-XOR swap of a mask that was itself produced by `s_xor_b64`
        // (`s[2:3] ^= exec`), ensuring latest-first cancellation stops at the
        // pre-swap mask value instead of expanding past it.
        let w64 = [
            0xD4C2_0002,
            0x0202_0080, // v_cmp_eq_u32_e64 s[2:3], 0, v0
            0x8982_7E02, // s_xor_b64 s[2:3], s[2:3], exec
            0x8984_0204, // s_xor_b64 s[4:5], s[4:5], s[2:3]
            0x8982_0204, // s_xor_b64 s[2:3], s[4:5], s[2:3] (data -> not in masks)
            0x8984_0204, // s_xor_b64 s[4:5], s[4:5], s[2:3] (mask -> exact & active)
            S_ENDPGM,
        ];
        let p = build(&w64, true);
        let s = structure(&p).unwrap();
        let pre_lo = p.blocks[0].insts[1].write(Reg::S(2)).unwrap();
        let d_lo = p.blocks[0].insts[3].write(Reg::S(2)).unwrap();
        let m_lo = p.blocks[0].insts[4].write(Reg::S(4)).unwrap();
        assert!(!s.masks.contains_key(&d_lo));
        assert!(s.masks.contains_key(&pre_lo));
        assert_eq!(s.masks.get(&m_lo), s.masks.get(&pre_lo));
        assert!(s.active.contains(&m_lo));

        // Wave64 3-XOR swap between `v_cmp` mask `s[2:3]` and uniform mask
        // `s_cselect_b64 s[4:5], -1, 0`, then `v_cndmask_b32` reading the
        // swapped uniform mask from `s[2:3]` (as in 218_0000000f009a6d00 @ 0x9a0).
        let cselect_swap = [
            0xD4C2_0002,
            0x0202_0080, // v_cmp_eq_u32_e64 s[2:3], 0, v0
            0x8584_80C1, // s_cselect_b64 s[4:5], -1, 0
            0x8982_0402, // s_xor_b64 s[2:3], s[2:3], s[4:5]
            0x8984_0402, // s_xor_b64 s[4:5], s[2:3], s[4:5] (original v_cmp)
            0x8982_0402, // s_xor_b64 s[2:3], s[2:3], s[4:5] (original s_cselect)
            0xD501_0001,
            0x000A_0702, // v_cndmask_b32_e64 v1, v2, v3, s[2:3]
            S_ENDPGM,
        ];
        let p = build(&cselect_swap, true);
        let s = structure(&p).unwrap();
        let swapped_cselect = p.blocks[0].insts[4].write(Reg::S(2)).unwrap();
        let cselect_bool = s
            .masks
            .get(&swapped_cselect)
            .copied()
            .expect("swapped s_cselect -1, 0 read by v_cndmask must be tracked");
        assert!(
            matches!(
                s.bools.node(cselect_bool),
                Some((Atom::Uniform(_), Bool::FALSE, Bool::TRUE))
            ),
            "swapped s_cselect -1, 0 must keep exact Atom::Uniform formula"
        );

        // Near-refused 1: 2-XOR with mismatched partner `s5` does not cancel.
        let bad_swap = [
            0xD4C2_0002,
            0x0202_0080, // v_cmp_eq_u32_e64 s2, 0, v0
            0x8904_0204, // s_xor_b32 s4, s4, s2
            0x8904_0504, // s_xor_b32 s4, s4, s5
            S_ENDPGM,
        ];
        let p = build(&bad_swap, false);
        let s = structure(&p).unwrap();
        let cmp_val = p.blocks[0].insts[0].write(Reg::S(2)).unwrap();
        let bad_val = p.blocks[0].insts[2].write(Reg::S(4)).unwrap();
        assert_ne!(s.masks.get(&bad_val), s.masks.get(&cmp_val));
        assert!(!s.active.contains(&bad_val));

        // Near-refused 2: wave64 `s_xor_b64` with inline float constant `1.0`
        // (high dword 0x3FF00000 on GFX10) must not cancel to `s[2:3]`.
        let float_xor = [
            0xD4C2_0002,
            0x0202_0080, // v_cmp_eq_u32_e64 s[2:3], 0, v0
            0x8984_F202, // s_xor_b64 s[4:5], s[2:3], 1.0
            S_ENDPGM,
        ];
        let p = build(&float_xor, true);
        let s = structure(&p).unwrap();
        let cmp_lo = p.blocks[0].insts[0].write(Reg::S(2)).unwrap();
        let out_lo = p.blocks[0].insts[1].write(Reg::S(4)).unwrap();
        assert_ne!(s.masks.get(&out_lo), s.masks.get(&cmp_lo));
    }

    #[test]
    fn wave64_partial_exec_read_after_non_true_mask_tracks_active() {
        // Wave64: `s_wqm_b32 s2, exec_lo` reads only the low dword of EXEC
        // after `v_cmpx` narrowed EXEC to a non-TRUE mask. Reading partial EXEC
        // has `key(..., EXEC) == None` in wave64 and resets `now` to `Some(TRUE)`
        // so the subsequent independent mask `s[6:7]` enters `Structured::active`.
        let words = [
            0xD4C2_0004,
            0x0202_0180, // v_cmp_eq_u32_e64 s[4:5], 0, v1
            0x7DA4_0080, // v_cmpx_eq_u32 exec, 0, v0
            0xBE82_097E, // s_wqm_b32 s2, exec_lo
            0x8886_8004, // s_or_b64 s[6:7], s[4:5], 0
            S_ENDPGM,
        ];
        let p = build(&words, true);
        let s = structure(&p).unwrap();
        let out_lo = p.blocks[0].insts[3].write(Reg::S(6)).unwrap();
        assert!(
            s.active.contains(&out_lo),
            "wave64 independent mask after partial exec_lo read must stay active: {:?}",
            s.active
        );
    }

    #[test]
    fn wave32_and_full_wave64_exec_reads_track_masks_and_guards() {
        // Wave32: `s_wqm_b32 s2, exec_lo` forms a full key (`exec_lo` == full EXEC),
        // so it preserves the narrowed `v_cmpx` mask in `s32.masks` rather than `TRUE`.
        let w32 = [
            0x7DA4_0080, // v_cmpx_eq_u32 exec, 0, v0
            0xBE82_097E, // s_wqm_b32 s2, exec_lo
            0x7E02_0280, // v_mov_b32 v1, 0
            0x7E04_0280, // v_mov_b32 v2, 0
            S_ENDPGM,
        ];
        let p32 = build(&w32, false);
        let s32 = structure(&p32).unwrap();
        let wqm_s2 = p32.blocks[0].insts[1].write(Reg::S(2)).unwrap();
        assert_ne!(
            s32.masks.get(&wqm_s2).copied(),
            Some(Bool::TRUE),
            "wave32 s_wqm_b32 s2, exec_lo must use full EXEC key, not TRUE"
        );
        assert!(s32.masks.contains_key(&wqm_s2));
        assert!(s32.guards[0][2].is_some() && s32.guards[0][2] == s32.guards[0][3]);

        // Wave64 full EXEC read (`s_and_b64 s[2:3], exec, s[4:5]`): preserves narrowed EXEC.
        let w64_full = [
            0xD4C2_0004,
            0x0202_0180, // v_cmp_eq_u32_e64 s[4:5], 0, v1
            0x7DA4_0080, // v_cmpx_eq_u32 exec, 0, v0
            0x8782_047E, // s_and_b64 s[2:3], exec, s[4:5]
            0x7E02_0280, // v_mov_b32 v1, 0
            0x7E04_0280, // v_mov_b32 v2, 0
            S_ENDPGM,
        ];
        let p64 = build(&w64_full, true);
        let s64 = structure(&p64).unwrap();
        let and_lo = p64.blocks[0].insts[2].write(Reg::S(2)).unwrap();
        assert!(s64.masks.contains_key(&and_lo));
        assert!(s64.guards[0][3].is_some() && s64.guards[0][3] == s64.guards[0][4]);
    }

    #[test]
    fn kept_wqm_with_empty_helped_uses_fresh_bdd_state() {
        // Program contains `s_wqm_b32 s20, s18` (forcing `needs_wqm_check`) and a branch
        // with runs inside `along`, so `helped_now()` builds discovery BDD nodes,
        // yet `helped` remains empty. Structuring must reset to fresh BDD state (`l = Lanes::new`).
        let words = [
            0xBE92_037E, // s_mov_b32 s18, exec_lo
            0x7C28_04F2, // v_cmpx_gt_f32 exec_lo, 1.0, v2
            0x8A12_7E12, // s_andn2_b32 s18, s18, exec_lo
            0xBF84_0004, // s_cbranch_scc0 -> skip
            0xBE94_0912, // s_wqm_b32 s20, s18 (kept, does not alter exec)
            0x7E0E_0280, // v_mov_b32 v7, 0 (triggers runs[along])
            0xBF81_0000, // s_endpgm
            // skip:
            0xBEFE_0312, // s_mov_b32 exec_lo, s18
            S_ENDPGM,
        ];
        let p = build(&words, false);
        let s = structure(&p).unwrap();
        assert!(s.helped.is_empty());
        // Compare against skipping WQM discovery (`wide` non-empty with sentinel 999):
        // exact BDD node table length matches fresh structuring without discovery residue.
        assert_eq!(
            s.bools.nodes.len(),
            structure_wide(&p, &HashSet::from([999]))
                .unwrap()
                .bools
                .nodes
                .len(),
            "empty helped WQM path must match fresh BDD node table length"
        );
    }

    #[test]
    fn kept_wqm_with_nonempty_helped_marks_whole_and_helped() {
        let words = [
            0xBE92_037E, // s_mov_b32 s18, exec_lo
            0xBEFE_097E, // s_wqm_b32 exec_lo, exec_lo
            0xBE96_037E, // s_mov_b32 s22, exec_lo
            0x7C28_04F2, // v_cmpx_gt_f32 exec_lo, 1.0, v2
            0x8A12_7E12, // s_andn2_b32 s18, s18, exec_lo
            0xBF84_0003, // s_cbranch_scc0 -> kill (3 words forward)
            0xBE94_0912, // s_wqm_b32 s20, s18
            0x877E_1416, // s_and_b32 exec_lo, s22, s20
            0x060E_0502, // v_add_f32 v7, v2, v2
            0xBF81_0000, // s_endpgm
            // kill:
            0x877E_127E, // s_and_b32 exec_lo, exec_lo, s18
            0xBEFE_0312, // s_mov_b32 exec_lo, s18
            S_ENDPGM,
        ];
        let p = build(&words, false);
        let s = structure(&p).unwrap();
        assert!(
            s.helped.contains(&0),
            "branch 0 must be in Structured::helped: {:?}",
            s.helped
        );
    }
}
